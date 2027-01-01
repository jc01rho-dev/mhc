use crate::{
    session_continuity::{ContinuityInput, Decision},
    session_observability::StagedDecision,
    session_reattach::BindingStore,
    session_registry::{CreateEntry, SESSION_REGISTRY_MAX_ENTRIES, SessionEntry},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

#[derive(Default)]
pub struct SessionRegistry {
    pub entries: BTreeMap<String, SessionEntry>,
    pub bindings: BindingStore,
    pub last_decisions: BTreeMap<String, crate::session_observability::Observation>,
    pub reapers: BTreeMap<String, tokio::task::JoinHandle<()>>,
    /// senpi `onDispatchShape`: per session, whether the last attempt re-sent the whole history and that re-send's
    /// bytes/4 estimate, so a failed turn can mark a cold-seed overflow.
    pub dispatch_shapes: BTreeMap<String, DispatchShape>,
    /// `claude_sdk_oauth_checkpoint_recovered`: the rejected and the recovered boundary of the last recovery.
    pub checkpoint_recoveries: BTreeMap<String, (usize, usize)>,
    /// The idle-resident cap in place of the process environment's (`SENPI_CLAUDE_SDK_OAUTH_MAX_IDLE_SESSIONS`).
    max_idle_entries: Option<usize>,
    generation: u64,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DispatchShape {
    pub cold_seed: bool,
    pub estimated_tokens: Option<u64>,
}
/// senpi `reseed`: a previous request was rejected before any output, so this attempt re-sends the whole history
/// for `reason`, as native frames unless `flat` (senpi#8628).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reseed {
    /// `frames_seed_rejected` or `cache_breakpoint_rejected`.
    pub reason: &'static str,
    pub flat: bool,
}
pub struct ResidentInput<'a> {
    pub session: &'a str,
    pub account: &'a str,
    pub model: &'a str,
    pub context: &'a Value,
    pub options: &'a Value,
    pub executable: &'a Path,
    pub environment: &'a BTreeMap<String, String>,
    pub auth_lane: &'a str,
    pub custom: &'a BTreeMap<String, String>,
    pub tool_note: Option<&'a str>,
    pub now: u64,
    pub transcript_available: bool,
    pub signal: Option<&'a maho_ai::utils::abort::AbortSignal>,
    /// Digest of the access token this attempt authenticates with: a resident process spawned with another token
    /// must not serve the turn (a refresh revokes the previous token).
    pub credential_digest: Option<&'a str>,
    /// The model's window; a cold-seed re-send that cannot fit it is refused before dispatch. 0 disables the check.
    pub context_window: u64,
    /// The model the seeded session runs on; a native-frame seed (senpi#1977) needs it for same-model thinking
    /// replay. `None` keeps the flat replay.
    pub seed_model: Option<&'a maho_ai::types::Model>,
    /// How a cold seed re-sends the history (`frames` or `flat`); `None` defaults to frames (senpi#1977).
    pub cold_seed_replay: Option<&'a str>,
    /// senpi `reseed`: a previous request was rejected before any output (a refused frames seed, or refused cache
    /// breakpoints, senpi#8628), so this attempt re-sends the whole history for `reason`, as native frames unless
    /// `flat`.
    pub reseed: Option<Reseed>,
    /// Whether the CLI's initialized account is leak-checked (senpi `verifyInitialization`): absent on a linked
    /// slot, whose token this engine chose from the owner's own login.
    pub verify_initialization: bool,
}
impl SessionRegistry {
    pub async fn close(&mut self, session: &str) -> anyhow::Result<()> {
        if let Some(reaper) = self.reapers.remove(session) {
            reaper.abort();
            let _ = reaper.await;
        }
        if let Some(mut entry) = self.entries.remove(session) {
            self.bindings.remember(
                session,
                &crate::session_turn_attempt::binding_from_entry(&entry, &entry.sent_hashes),
            );
            entry.close().await?;
        }
        Ok(())
    }
    /// senpi `forgetEndedSession` and `resetPresetAppendDeprecation` (senpi#9269): an ended session is never read
    /// from these maps again (`session_start` forgets first), so its records go now instead of staying for the
    /// life of the process. Call it after `close`, which records the closed entry's binding. A turn holds the
    /// registry until it settles, so none can record the session again behind this.
    pub fn forget_ended(&mut self, session: &str) {
        self.bindings.forget(session);
        self.bindings.remember_invalidation(session, None);
        self.dispatch_shapes.remove(session);
        self.last_decisions.remove(session);
        self.checkpoint_recoveries.remove(session);
        crate::guidance::PRESET_APPEND_DEPRECATION
            .lock()
            .expect("prompt guidance")
            .reset(Some(session));
    }
    /// Retire the entry's resident process as soon as it is idle: now when it already is, otherwise
    /// through the reaper right after its in-flight turn goes idle. Never cuts a turn (senpi#5689).
    pub async fn release_when_idle(&mut self, session: &str, reason: &str) -> anyhow::Result<()> {
        let Some(entry) = self.entries.get_mut(session) else {
            return Ok(());
        };
        entry.release_on_idle = Some(reason.to_owned());
        if entry.evictable() {
            self.close(session).await?;
        }
        Ok(())
    }
    /// Caps the idle residents at `max` for this registry, in place of the process environment's.
    pub fn set_max_idle_entries(&mut self, max: usize) {
        self.max_idle_entries = Some(max);
    }
    /// The idle-resident cap: this registry's own, else the process environment's.
    fn max_idle(&self) -> usize {
        self.max_idle_entries.unwrap_or_else(|| {
            crate::session_registry::resolve_max_idle_entries(&maho_ext_api::process_env::vars())
        })
    }
    /// Closes least-recently-used idle entries beyond the idle cap; in-use entries are never candidates. `settling` is
    /// the entry whose turn just cleared: it counts as idle here but is never the victim (senpi `trimIdle`).
    pub async fn trim_idle(&mut self, max_idle: usize, settling: Option<&str>) {
        let (idle, settling_counts): (Vec<String>, usize) = {
            let mut entries: Vec<_> = self
                .entries
                .values()
                .filter(|entry| entry.evictable() && Some(entry.session_id.as_str()) != settling)
                .collect();
            entries.sort_by_key(|entry| entry.last_used_at);
            let counted = settling
                .and_then(|session| self.entries.get(session))
                .is_some_and(|entry| entry.evictable());
            (
                entries
                    .iter()
                    .map(|entry| entry.session_id.clone())
                    .collect(),
                usize::from(counted),
            )
        };
        let excess = (idle.len() + settling_counts).saturating_sub(max_idle);
        for session in idle.into_iter().take(excess) {
            let _ = self.close(&session).await;
        }
    }
    /// Closes every idle-expired entry (including zero-TTL releases) (senpi#5689).
    pub async fn evict_expired(&mut self, now: u64) {
        let expired: Vec<String> = self
            .entries
            .values()
            .filter(|entry| entry.evictable() && entry.idle_expired(now))
            .map(|entry| entry.session_id.clone())
            .collect();
        for session in expired {
            let _ = self.close(&session).await;
        }
    }
    pub async fn close_all(&mut self) -> anyhow::Result<()> {
        let sessions: Vec<_> = self.entries.keys().cloned().collect();
        for session in sessions {
            self.close(&session).await?;
        }
        Ok(())
    }
    pub async fn turn(
        &mut self,
        input: ResidentInput<'_>,
        mut deliver: impl FnMut(Value),
    ) -> anyhow::Result<crate::session_registry_pump::TurnResult> {
        // senpi resets the dispatch shape per stream call: a turn that fails before dispatch has none.
        self.dispatch_shapes.remove(input.session);
        // The system prompt and tool schemas alone exceed the window: no history compaction helps, so refuse before any
        // process or transcript state is touched (senpi#8071).
        if let Some(overflow) = crate::cold_seed_budget::fixed_overhead_overflow(
            input.context_window,
            input.context["systemPrompt"].as_str(),
            input.context.get("tools").filter(|tools| !tools.is_null()),
            crate::cold_seed_budget::cold_seed_calibration(Some(input.session)),
        ) {
            return Err(overflow.into());
        }
        if let Some(reaper) = self.reapers.remove(input.session) {
            reaper.abort();
            let _ = reaper.await;
        }
        let messages = crate::session_sync::sent_messages(input.context);
        let hashes = crate::session_sync::sent_message_hashes(&messages);
        let fingerprint = crate::session_sync::config_fingerprint(
            input.options,
            input.context,
            input.auth_lane,
            input.account,
        );
        let snapshot = self.entries.get(input.session).map(|entry| {
            crate::session_turn_attempt::binding_from_entry(entry, &entry.sent_hashes)
        });
        let pending_diverged_path = self
            .entries
            .get(input.session)
            .and_then(|entry| entry.pending_fork_diverged_path.clone());
        let admission = crate::session_restored_admission::admit_restored_binding(
            &mut self.bindings,
            input.session,
            input.options["cwd"].as_str().map(std::path::Path::new),
            input.auth_lane,
            |binding, cwd, lane| {
                let cwd = cwd.to_owned();
                let lane = lane.to_owned();
                async move {
                    if lane == "config-dir" {
                        return Ok(false);
                    }
                    let messages = crate::sdk_boundary::get_session_messages(
                        &binding.sdk_session_id,
                        &cwd,
                        input.environment,
                    )
                    .await?;
                    Ok(crate::session_reattach::verify_transcript(
                        &binding, &messages, &lane,
                    ))
                }
            },
        )
        .await?;
        // senpi `servedLineage`: the binding this process held for the session before this attempt.
        let retained_binding = self.bindings.get(input.session);
        let binding = admission.binding;
        let lineage_seat = snapshot
            .as_ref()
            .or(retained_binding.as_ref())
            .or(binding.as_ref())
            .map(|source| source.account_name.as_str());
        let seat_changed = lineage_seat.map(|previous| previous != input.account);
        let seat = crate::seat_digest::seat_digest(input.account, None);
        let decision = if let Some(reseed) = input.reseed {
            // senpi `input.reseed !== undefined`: the previous request was refused before any output, so the
            // whole history is re-sent for that reason, whatever continuity would decide (senpi#8628).
            Decision::Flatten {
                reason: reseed.reason.to_owned(),
            }
        } else {
            crate::session_continuity::decide(&ContinuityInput {
                entry: snapshot.as_ref(),
                binding: binding.as_ref(),
                current_hashes: &hashes,
                account_name: input.account,
                model_id: input.model,
                system_prompt_hash: &fingerprint.system_prompt_hash,
                toolset_hash: &fingerprint.toolset_hash,
                transcript_available: input.transcript_available && admission.transcript_available,
                cross_account_resume_supported: input.auth_lane != "config-dir",
                idle_expired: self
                    .entries
                    .get(input.session)
                    .is_some_and(|entry| entry.idle_expired(input.now)),
                invalidation_reason: self.bindings.invalidation_reason(input.session),
                credential_digest: input.credential_digest,
            })
        };
        let lineage_source = snapshot.clone().or_else(|| binding.clone());
        let (mut from, resume, sdk_id) = match &decision {
            Decision::Delta { from } => (
                *from,
                None,
                snapshot
                    .as_ref()
                    .expect("live entry")
                    .sdk_session_id
                    .clone(),
            ),
            Decision::Reattach {
                from,
                sdk_session_id,
                ..
            } => (*from, Some(None), sdk_session_id.clone()),
            Decision::Fork {
                from,
                sdk_session_id,
                at_uuid,
                ..
            } => (*from, Some(Some(at_uuid.as_str())), sdk_session_id.clone()),
            _ => (0, None, maho_ai::utils::uuid::uuidv7(None)?),
        };
        // senpi#1977: a cold turn replays the history as native frames of a resumed transcript when frames
        // apply. The seed chooses the entry's sdk id and resume shape before the process spawns (upstream
        // creates the entry with the seed's id), so the child resumes the seeded transcript instead of
        // starting a fresh line under a swapped-in id the query options never carried.
        let cold = matches!(
            decision,
            Decision::Bootstrap { .. } | Decision::Flatten { .. }
        );
        let mut frames_seed: Option<crate::cold_seed_frames::ColdSeedFrames> = None;
        let mut frames_transcript_path: Option<std::path::PathBuf> = None;
        let mut built_frames = None;
        if cold
            && input.reseed.is_none_or(|reseed| !reseed.flat)
            && input.cold_seed_replay != Some("flat")
            && let Some(seed_model) = input.seed_model
            && let Some(cwd) = input.options["cwd"].as_str()
            && let Some(config_dir) = crate::cold_seed_frames::seed_config_dir(input.environment)
            && let Ok(context_messages) = serde_json::from_value::<Vec<maho_ai::types::Message>>(
                input.context["messages"].clone(),
            )
            && crate::cold_seed_frames::frames_apply(&context_messages)
        {
            let frames = crate::cold_seed_frames::build_cold_seed_frames(
                &context_messages,
                &crate::cold_seed_frames::ColdSeedFramesOptions {
                    // `now` is a u64 millisecond count, so the no-argument form cannot be out of range.
                    sdk_session_id: maho_ai::utils::uuid::uuidv7(None)
                        .expect("current-time uuidv7"),
                    cwd: Path::new(cwd),
                    model: seed_model,
                    custom_tool_name_to_sdk: input.custom,
                    tool_watch_note: input.tool_note,
                    // No senpi breakpoint in a resident seed: the transcript persists, and the marker would ride
                    // every later request beside the ones Claude Code places itself (senpi#8628).
                    cache_ttl: None,
                },
            );
            built_frames = Some((frames, config_dir, cwd));
        }
        // Upstream budgets the re-send before anything is written or spawned: a frames seed by its seeded text plus
        // prompt (`framesSeed.estimateBlocks`), a flat replay by its blocks.
        let mut flat_blocks: Option<Vec<Value>> = None;
        let estimated_tokens = if cold {
            let budgeted: &[Value] = match &built_frames {
                Some((frames, ..)) => &frames.estimate_blocks,
                None => flat_blocks.insert(flat_prompt_blocks(&input)),
            };
            Some(crate::cold_seed_budget::estimate_cold_seed_tokens(
                input.context["systemPrompt"].as_str(),
                input.context.get("tools").filter(|tools| !tools.is_null()),
                budgeted,
            ))
        } else {
            None
        };
        if let Some(overflow) = estimated_tokens.and_then(|estimated| {
            crate::cold_seed_budget::cold_seed_overflow(
                input.context_window,
                estimated,
                crate::cold_seed_budget::cold_seed_calibration(Some(input.session)),
            )
        }) {
            // Never dispatch a re-send that cannot fit: the SDK cannot compact a single exchange, so the overflow
            // must reach senpi's own compaction instead. Nothing was spawned or written yet.
            self.dispatch_shapes.insert(
                input.session.into(),
                DispatchShape {
                    cold_seed: cold,
                    estimated_tokens,
                },
            );
            self.close(input.session).await?;
            self.last_decisions.insert(
                input.session.into(),
                crate::session_observability::Observation {
                    kind: "failed".into(),
                    reason: crate::session_continuity::sanitize_reason(&overflow.to_string()),
                    delta_messages: hashes.len(),
                    payload_bytes: None,
                    collapsed_directives: None,
                    session_id: Some(input.session.into()),
                    settings_source: None,
                    seat: Some(seat.clone()),
                    seat_changed,
                    diverged_path: None,
                    replay_mode: None,
                    ..Default::default()
                },
            );
            return Err(overflow.into());
        }
        if let Some((frames, config_dir, cwd)) = built_frames {
            match crate::history_transcript::write_seed_transcript(
                Some(config_dir.as_path()),
                Path::new(cwd),
                &frames.entries,
            ) {
                Ok(path) => {
                    frames_transcript_path = Some(path);
                    frames_seed = Some(frames);
                }
                Err(error) => {
                    maho_ext_api::diagnostic(&format!(
                        "Anthropic Subscription could not write the native-frame seed transcript, replaying flat: {error}"
                    ));
                }
            }
        }
        let sdk_id = match &frames_seed {
            Some(frames) => frames.sdk_session_id.clone(),
            None => sdk_id,
        };
        // A frames seed resumes the transcript it just wrote (at its end), not a checkpoint lineage: it takes the
        // plain create below with `resume_at: Some(None)` and never the checkpoint-recovery reattach.
        let frames_resume = frames_seed.is_some();
        let resume = if frames_resume { None } else { resume };
        if !matches!(decision, Decision::Delta { .. }) {
            self.close(input.session).await?;
            self.evict_expired(input.now).await;
            self.trim_idle(self.max_idle(), None).await;
            if self.entries.len() >= SESSION_REGISTRY_MAX_ENTRIES {
                let oldest = self
                    .entries
                    .iter()
                    .filter(|(_, entry)| entry.evictable())
                    .min_by_key(|(_, entry)| entry.last_used_at)
                    .map(|(session, _)| session.clone())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Anthropic Subscription registry capacity has no idle entry"
                        )
                    })?;
                self.close(&oldest).await?;
            }
            self.generation += 1;
            let generation = self.generation;
            let recovered = std::sync::Mutex::new(None);
            let recovered = &recovered;
            let create = async {
                let Some(resume_at) = resume else {
                    return SessionEntry::create(CreateEntry {
                        session_id: input.session,
                        sdk_session_id: &sdk_id,
                        account_name: input.account,
                        model_id: input.model,
                        system_prompt_hash: &fingerprint.system_prompt_hash,
                        toolset_hash: &fingerprint.toolset_hash,
                        executable: input.executable,
                        options: input.options,
                        environment: input.environment,
                        generation,
                        now: input.now,
                        resume_at: frames_resume.then_some(None),
                        verify_initialization: input.verify_initialization,
                    })
                    .await
                    .map(|entry| (entry, from));
                };
                // senpi `reattachRecoveringCheckpoint`: a fork point Claude Code reports missing from its transcript
                // forks at the next earlier verified boundary instead of re-sending the whole conversation.
                let mut lineage = lineage_source.clone().unwrap_or_default();
                // The marker describes what the source lineage holds, so the lineage this request starts does not
                // inherit it (senpi#9533).
                lineage.sent_prefix_hash = None;
                lineage.unanswered_turn_digest = None;
                lineage.sdk_session_id = sdk_id.clone();
                lineage.sent_count = from;
                lineage.sent_hashes = hashes[..from.min(hashes.len())].to_vec();
                lineage
                    .assistant_uuid_by_index
                    .retain(|index, _| *index <= from);
                if let Some(at) = resume_at {
                    lineage.last_assistant_uuid = Some(at.to_owned());
                }
                let aborted = || {
                    input
                        .signal
                        .is_some_and(maho_ai::utils::abort::AbortSignal::aborted)
                };
                crate::session_checkpoint_recovery::reattach_recovering_checkpoint(
                    crate::session_checkpoint_recovery::RecoveringReattachInput {
                        binding: lineage,
                        at_uuid: resume_at.map(str::to_owned),
                        cwd: input.options["cwd"].as_str(),
                        aborted: &aborted,
                        current_hashes: &hashes,
                        auth_lane: input.auth_lane,
                    },
                    |binding, at_uuid| {
                        let sdk_id = binding.sdk_session_id;
                        let (session, account, model, executable, options, environment) = (
                            input.session,
                            input.account,
                            input.model,
                            input.executable,
                            input.options,
                            input.environment,
                        );
                        let (system_prompt_hash, toolset_hash) =
                            (&fingerprint.system_prompt_hash, &fingerprint.toolset_hash);
                        let now = input.now;
                        let verify_initialization = input.verify_initialization;
                        async move {
                            SessionEntry::create(CreateEntry {
                                session_id: session,
                                sdk_session_id: &sdk_id,
                                account_name: account,
                                model_id: model,
                                system_prompt_hash,
                                toolset_hash,
                                executable,
                                options,
                                environment,
                                generation,
                                now,
                                resume_at: Some(at_uuid.as_deref()),
                                verify_initialization,
                            })
                            .await
                        }
                    },
                    |sdk_session_id, cwd| {
                        let environment = input.environment;
                        async move {
                            crate::sdk_boundary::get_session_messages(
                                &sdk_session_id,
                                Path::new(&cwd),
                                environment,
                            )
                            .await
                        }
                    },
                    |rejected, recovered_at| {
                        *recovered
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some((rejected, recovered_at))
                    },
                )
                .await
            };
            let created = match input.signal {
                Some(signal) => maho_ai::utils::abort::race_with_abort_signal(create, signal)
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result),
                None => create.await,
            };
            if let Some(recovery) = recovered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                self.checkpoint_recoveries
                    .insert(input.session.into(), recovery);
            }
            let mut entry = match created {
                Ok((entry, recovered_from)) => {
                    from = recovered_from;
                    entry
                }
                Err(error) => {
                    self.last_decisions.insert(
                        input.session.into(),
                        crate::session_observability::Observation {
                            kind: "bootstrap".into(),
                            reason: if input
                                .signal
                                .is_some_and(maho_ai::utils::abort::AbortSignal::aborted)
                            {
                                "resume_initialization_aborted"
                            } else {
                                "resume_initialization_failed"
                            }
                            .into(),
                            delta_messages: hashes.len() - from,
                            payload_bytes: None,
                            collapsed_directives: None,
                            session_id: Some(input.session.into()),
                            settings_source: None,
                            seat: Some(seat.clone()),
                            seat_changed,
                            diverged_path: None,
                            replay_mode: None,
                            ..Default::default()
                        },
                    );
                    // The seed never served a turn and no binding names it, so it does not outlive the failure.
                    if let Some(path) = frames_transcript_path.take() {
                        let _ = std::fs::remove_file(path);
                    }
                    return Err(error);
                }
            };
            if let Some(source) = lineage_source.as_ref() {
                entry.assistant_uuid_by_index = source
                    .assistant_uuid_by_index
                    .iter()
                    .filter(|(index, _)| **index <= from)
                    .map(|(index, uuid)| (*index, uuid.clone()))
                    .collect();
                entry.sent_hashes = hashes[..from].to_vec();
            }
            self.entries.insert(input.session.into(), entry);
        }
        // Every branch above either reuses a process whose token matched (delta) or spawned one with this attempt's
        // options, so the entry now runs on this token.
        if let Some(entry) = self.entries.get_mut(input.session) {
            entry.credential_digest = input.credential_digest.map(str::to_owned);
        }
        // The seeded lineage is resumable at every replayed assistant, so a later divergence can fork instead
        // of re-seeding; the entry was created resuming the seed, so its pump already carries the seed's id.
        if let Some(frames) = &frames_seed
            && let Some(entry) = self.entries.get_mut(input.session)
        {
            entry.assistant_uuid_by_index = frames.assistant_uuid_by_sent_count.clone();
        }
        let blocks = if let Some(frames) = &frames_seed {
            frames.prompt.clone()
        } else if cold {
            // A frames seed whose transcript could not be written replays flat; its blocks were not built yet.
            flat_blocks
                .take()
                .unwrap_or_else(|| flat_prompt_blocks(&input))
        } else {
            crate::session_sync::build_delta_prompt_blocks(&messages[from..], input.custom)
        };
        self.dispatch_shapes.insert(
            input.session.into(),
            DispatchShape {
                cold_seed: cold,
                estimated_tokens,
            },
        );
        let frames_attempt = frames_seed.is_some();
        let mut visible = false;
        let mut withheld_rejection: Option<String> = None;
        let entry = self.entries.get_mut(input.session).expect("admitted entry");
        let result = crate::session_turn_attempt::run(
            entry,
            maho_ai::utils::uuid::uuidv7(None)?,
            json!({"role":"user","content":blocks}),
            &hashes,
            (input.now, input.signal),
            &mut self.bindings,
            |message: Value| {
                // senpi#1977/#8628 `withRejectionFallbackOnce`: before anything visible, a failure that rejects
                // the request's cache breakpoints or a frames seed ends the attempt without reaching the turn,
                // and nothing after it does either.
                if withheld_rejection.is_some() {
                    return;
                }
                if input.reseed.is_none()
                    && !visible
                    && let Some(failure) = crate::long_context_retry::sdk_failure(&message)
                        .as_ref()
                        .and_then(Value::as_str)
                        .filter(|failure| {
                            crate::cold_seed_frames::seed_rejection(failure, frames_attempt)
                                .is_some()
                        })
                {
                    withheld_rejection = Some(failure.to_owned());
                    return;
                }
                visible |= crate::long_context_retry::visible_sdk_message(&message);
                deliver(message);
            },
        )
        .await;
        // senpi#1977/#8628: a request rejected before anything visible is re-run once: a refused frames seed
        // goes flat, and a refused cache breakpoint re-seeds as native frames (flat when the refused request was
        // itself a seed), after the resident process is closed, the binding forgotten, the transcript deleted.
        // The rejected attempt records no observation of its own; the re-run's is the turn's. No second fallback.
        let seed_rejection = if visible || input.reseed.is_some() {
            // At most one re-send per turn: a re-seed the API refuses too ends the turn.
            None
        } else {
            withheld_rejection
                .or_else(|| result.as_ref().err().map(ToString::to_string))
                .and_then(|error| crate::cold_seed_frames::seed_rejection(&error, frames_attempt))
        };
        if let Some(rejection) = seed_rejection {
            let reason = rejection.kind.reason();
            maho_ext_api::diagnostic(&format!("claude_sdk_oauth_{reason} {}", rejection.error));
            let seed_path = frames_transcript_path.take();
            let reseed = Reseed {
                reason,
                flat: rejection.kind == crate::cold_seed_frames::SeedRejectionKind::Frames
                    || seed_path.is_some(),
            };
            if let Some(mut entry) = self.entries.remove(input.session) {
                let _ = entry.close().await;
            }
            self.bindings.forget(input.session);
            if let Some(path) = seed_path {
                let _ = std::fs::remove_file(path);
            }
            // Boxed: an async fn that calls itself needs the recursive future behind a pointer.
            return Box::pin(self.turn(
                ResidentInput {
                    session: input.session,
                    account: input.account,
                    model: input.model,
                    context: input.context,
                    options: input.options,
                    executable: input.executable,
                    environment: input.environment,
                    auth_lane: input.auth_lane,
                    custom: input.custom,
                    tool_note: input.tool_note,
                    now: input.now,
                    transcript_available: input.transcript_available,
                    signal: input.signal,
                    credential_digest: input.credential_digest,
                    context_window: input.context_window,
                    seed_model: input.seed_model,
                    cold_seed_replay: input.cold_seed_replay,
                    reseed: Some(reseed),
                    verify_initialization: input.verify_initialization,
                },
                deliver,
            ))
            .await;
        }
        let (kind, reason, delta) = match &decision {
            Decision::Delta { from } => ("delta", "prefix_matched", hashes.len() - from),
            Decision::Reattach { from, reason, .. } | Decision::Fork { from, reason, .. } => {
                ("fork", reason.as_str(), hashes.len() - from)
            }
            Decision::Bootstrap { reason } => (
                "bootstrap",
                reason.as_deref().unwrap_or("registry_miss"),
                hashes.len(),
            ),
            Decision::Flatten { reason } => ("flatten", reason.as_str(), hashes.len()),
        };
        // senpi#1975: an assistant_rewritten fork/flatten names the path the commit boundary recorded.
        let diverged_path = (result.is_ok() && kind != "delta" && reason == "assistant_rewritten")
            .then_some(pending_diverged_path)
            .flatten();
        // senpi#1976: a flatten the session asked for is labelled.
        let expected_rebuild = (result.is_ok()
            && kind == "flatten"
            && crate::session_observability::is_expected_rebuild(reason))
        .then_some(true);
        let observation = crate::session_observability::Observation {
            // Every attempt failed: the terminal observation is `failed`, not `flatten`; nothing was re-sent and the
            // retry checkpoint still resumes the lineage.
            kind: if result.is_err() { "failed" } else { kind }.into(),
            reason: result.as_ref().err().map_or_else(
                || reason.into(),
                |error| crate::session_continuity::sanitize_reason(&error.to_string()),
            ),
            delta_messages: delta,
            payload_bytes: cold.then(|| {
                frames_seed.as_ref().map_or_else(
                    || crate::prompt_directive_dedupe::serialized_payload_bytes(&blocks),
                    |frames| frames.payload_bytes,
                )
            }),
            collapsed_directives: None,
            session_id: Some(input.session.into()),
            settings_source: None,
            seat: Some(seat.clone()),
            seat_changed,
            diverged_path,
            replay_mode: cold
                .then(|| {
                    if frames_seed.is_some() {
                        "frames"
                    } else {
                        "flat"
                    }
                })
                .map(str::to_owned),
            expected_rebuild,
            ..Default::default()
        };
        match &result {
            // A completed attempt emits its staged decision once, carrying the turn's cache bill (senpi#1976); an attempt
            // that failed staged nothing, so its terminal observation carries no bill.
            Ok(turn) => StagedDecision::new(observation).emit(
                crate::continuity_turn_cost::continuity_turn_cost(&turn.messages),
                || {},
                |decided| {
                    self.last_decisions
                        .insert(input.session.into(), decided.clone());
                },
                |_| {},
            ),
            Err(_) => {
                self.last_decisions
                    .insert(input.session.into(), observation);
            }
        }
        if result.is_err()
            || self.entries.get(input.session).is_some_and(|entry| {
                entry.pump.state == crate::session_registry_state::SessionState::Closed
            })
        {
            let checkpoint = self.entries.get(input.session).map(|entry| {
                let mut binding =
                    crate::session_turn_attempt::binding_from_entry(entry, &entry.sent_hashes);
                binding.unanswered_turn_digest = Some(
                    crate::session_sync::sent_hash_prefix_digest(&hashes, hashes.len()),
                );
                binding
            });
            if let Some(mut entry) = self.entries.remove(input.session) {
                entry.close().await?;
            }
            let failure = result.as_ref().err().map(ToString::to_string);
            if failure.as_ref().is_some_and(|error| {
                error
                    .to_lowercase()
                    .contains("no conversation found with session id")
            }) {
                self.bindings.forget(input.session);
            } else if let Some(checkpoint) = checkpoint {
                // The attempt's process is gone. An unanswered attempt keeps the served lineage when that names another
                // account (senpi#4304), with a resume uuid Claude Code reported missing dropped from both (senpi#1958).
                let answered = result
                    .as_ref()
                    .is_ok_and(crate::session_turn_attempt::successful_turn);
                let binding = if answered {
                    checkpoint
                } else {
                    let drop_missing = |binding| match &failure {
                        Some(error) => crate::session_turn_attempt::without_missing_assistant_uuid(
                            binding, error,
                        ),
                        None => binding,
                    };
                    crate::session_turn_attempt::unanswered_attempt_binding(
                        drop_missing(checkpoint),
                        retained_binding.clone().map(drop_missing),
                    )
                };
                self.bindings.remember(input.session, &binding);
            }
        }
        // The turn has settled: the idle cap holds here too, not only when the next entry is admitted, so a burst of
        // sessions that each finish a turn cannot leave more than the cap resident until another one starts.
        if result.is_ok() {
            // A release asked for while this turn was in flight (zero idle TTL) is carried out now that it is idle.
            self.evict_expired(input.now).await;
            self.trim_idle(self.max_idle(), Some(input.session)).await;
        }
        result
    }
}
/// The flat replay of a cold turn: the whole history as prompt blocks, registered directives deduplicated.
fn flat_prompt_blocks(input: &ResidentInput<'_>) -> Vec<Value> {
    let blocks = crate::prompt_bridge::build_prompt_blocks_with(
        input.context["messages"].as_array().expect("messages"),
        input.custom,
        input.tool_note,
        None,
        input.seed_model,
    );
    crate::prompt_directive_dedupe::dedupe_registered_directive_blocks(&blocks).blocks
}
impl Drop for SessionRegistry {
    fn drop(&mut self) {
        for reaper in self.reapers.values() {
            reaper.abort();
        }
    }
}
