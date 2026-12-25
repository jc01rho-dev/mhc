use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RpcSessionLaunchProfile {
    pub runtime: maho_core::agent_session_runtime::AgentSessionLaunchProfile,
    pub session_path: Option<String>,
    pub durable_session_id: Option<String>,
    pub session_kind: Option<maho_ext_api::SessionKind>,
    pub session_context: Option<BTreeMap<String, String>>,
    /// `Some(false)` only: an observational open whose attach never releases an existing hold (senpi `attended?: false`).
    pub attended: Option<bool>,
    /// `terminal`, `app` or `chat`: where this session's replies render (senpi `promptSurface`).
    pub prompt_surface: Option<String>,
    /// `connected`, `builtin` or `none`: which browser this session's skills drive (senpi `browserEngine`).
    pub browser_engine: Option<String>,
    /// This session's own `{ modelFallback, fallbackChains }` policy (senpi `retryFallback`).
    pub retry_fallback: Option<serde_json::Value>,
    pub session_env: Option<BTreeMap<String, String>>,
    /// The host endpoint this session's holder record names (senpi `holderEndpoint`).
    pub holder_endpoint: Option<maho_core::session_holders::SessionHolderEndpoint>,
    /// The validated ancestry of a child session, merged into the launch profile (senpi `spawnedBy`) for the
    /// runtime factory to write into the new session's header.
    pub spawned_by: Option<maho_core::session_lifecycle_types::SpawnedBy>,
    /// senpi#7572: the opener asked that only the run's designated answerer resolve its prompts. The flag only,
    /// never the key.
    pub designated_answerer: Option<bool>,
    /// The `session_start` reason the open's runtime starts with (senpi `buildOpeningEntry` `sessionStartEvent`):
    /// `Resume` when the open names an existing file, `Startup` for an unattended create, `None` otherwise.
    pub session_start_reason: Option<maho_ext_api::SessionReason>,
    /// This session's own instructions and tool policy (senpi `persona`, senpi#7570); it narrows the host's flags.
    pub persona: Option<crate::session_persona::SessionPersona>,
    /// `open_session.persistence: "none"` (senpi#7580): the session lives in memory only and never gets a file.
    pub memory_only: bool,
    /// Router-owned park construction; never accepted directly from the wire.
    pub speculative: bool,
    /// The opener's telemetry answer (senpi#7446 `profile.telemetryConsent`); the standing answer a handover
    /// reopens this session with.
    pub telemetry_consent: Option<maho_core::telemetry_consent::TelemetryConsent>,
    /// Host-internal: a successor reopens a session that was live on its predecessor, or a client wakes a park
    /// (senpi#7020 / senpi#8551); never read from the wire.
    pub continued: bool,
}
pub struct SessionIdentity {
    pub kind: maho_ext_api::SessionKind,
    pub context: Arc<BTreeMap<String, String>>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcSessionState {
    Opening,
    Open,
    Closing,
    Quarantined,
    Closed,
}
pub struct SessionCloseState {
    pub state: RpcSessionState,
    pub attachments: i64,
    pub retain_on_disconnect: bool,
    pub reservation_key: Option<String>,
    pub writing: bool,
    /// Set only when host shutdown won the close claim (senpi#6194); carried to the abort so
    /// extensions attribute the interrupt to the system, not a user Stop.
    pub close_cause: Option<maho_ext_api::HostShutdownCause>,
}
pub struct DurableSessionIdentity {
    pub state: RpcSessionState,
    pub durable_session_id: Option<String>,
    pub reservation_key: Option<String>,
}
pub struct RpcSessionEntry {
    pub speculative: bool,
    pub close: SessionCloseState,
    pub profile: RpcSessionLaunchProfile,
    pub identity: SessionIdentity,
    pub scope: maho_ai::node::provider_scope::ProviderScope,
    pub runtime: Option<Arc<maho_core::agent_session_runtime::AgentSessionRuntime>>,
    pub durable_session_id: Option<String>,
    pub session_path: Option<String>,
    /// The canonical key last resolved for the runtime's session file spelling (`follow_running_session`).
    pub session_file_key: Option<crate::session_registry_claims::SessionFileKey>,
    pub last_command_at: f64,
    /// Patches `set_session_context` applied over the frozen open-time context (senpi `contextOverlay`).
    pub context_overlay: Option<crate::session_context_patch::SessionContextOverlay>,
    /// The in-process session's ordered acceptance lane, present only while the compact-updates flag is on.
    pub acceptance: Option<SharedAcceptanceLane>,
}
pub type SharedAcceptanceLane =
    Arc<std::sync::Mutex<crate::session_acceptance_lane::SessionAcceptanceLane>>;
#[derive(Default)]
pub struct RpcSessionRegistry {
    entries: BTreeMap<String, RpcSessionEntry>,
    /// Session paths an entry holds, by canonical key (senpi `reservations`).
    reservations: std::collections::HashSet<String>,
    /// Opens between their reservation and their entry (senpi `pendingClaims`). The native claim store is
    /// synchronous, so an open settles its pending claim before `admit_open` returns.
    pending_claims: crate::session_registry_claims::PendingClaims,
    /// The cross-generation claims this host publishes (senpi `pathReservations`), when it has a daemon directory.
    path_reservations: Option<crate::host_reservations::BoundPathReservations>,
    /// Each still-opening entry's open completion and its settle half (senpi `openCompletion`).
    open_completions: BTreeMap<
        String,
        (
            crate::session_registry_opening::SettleOpen,
            crate::session_registry_opening::OpenCompletion,
        ),
    >,
    /// What each admitted open's runtime is built from (a resume drops the create-only choices).
    runtime_profiles: BTreeMap<String, RpcSessionLaunchProfile>,
    next_handle: u64,
    worker_refusal: Option<(u64, u64)>,
    /// A session worker's own registry: its host owns the acceptance lane, so the isolate opens none.
    pub worker_isolate: bool,
    /// The compact-updates flag as this registry sees it; `None` reads the process environment.
    pub compact_updates: Option<bool>,
    /// senpi `onSizeChange`: told the entry count after every open admits or a teardown removes an entry.
    pub on_size_change: Option<SizeChangeHook>,
    /// The lock this registry is built into, when it follows swaps (senpi#6484): each installed runtime's swap hook
    /// reconciles its entry through it in the step that swaps the session, not at the next sync.
    follow_swaps: Option<std::sync::Weak<tokio::sync::Mutex<RpcSessionRegistry>>>,
}
/// senpi `RpcSessionRegistryOptions.onSizeChange`.
pub type SizeChangeHook = Arc<dyn Fn(usize) + Send + Sync>;
pub enum OpenAdmission {
    Create(String),
    Attached(String),
    /// The path is still opening: wait on the in-flight open
    /// ([`crate::session_registry_attach::wait_open_completion`]) with no registry lock held, then admit again.
    Wait {
        completion: crate::session_registry_attach::OpenCompletionHandle,
        session_path: String,
    },
}
/// senpi `followRunningSession` for one entry: its stored path, path claim and durable id follow the session its
/// runtime runs now. A speculative park and an entry still being built have nothing to follow.
fn follow_entry(
    entry: &mut RpcSessionEntry,
    reservations: &mut std::collections::HashSet<String>,
    path_reservations: Option<&mut crate::host_reservations::BoundPathReservations>,
    resolution: crate::session_registry_claims::SessionFileKeyResolution,
) {
    if entry.speculative {
        return;
    }
    let Some(runtime) = &entry.runtime else {
        return;
    };
    let (current_path, current_id) = (
        runtime.session().session_file(),
        runtime.session().session_id(),
    );
    crate::session_registry_claims::follow_running_session(
        crate::session_registry_claims::RuntimeMetadata {
            reservation_key: &mut entry.close.reservation_key,
            session_path: &mut entry.session_path,
            durable_session_id: &mut entry.durable_session_id,
            session_file_key: &mut entry.session_file_key,
            attachments: entry.close.attachments,
        },
        current_path,
        current_id,
        reservations,
        path_reservations,
        resolution,
    );
}
/// Runs `step` on the registry now when its lock is free, and otherwise as soon as the holder lets go. senpi runs
/// these steps synchronously on the registry it owns; here a caller that cannot await (a swap hook, a drop) still never
/// blocks on the host's async lock.
pub(crate) fn when_unlocked(
    registry: Arc<tokio::sync::Mutex<RpcSessionRegistry>>,
    step: impl FnOnce(&mut RpcSessionRegistry) + Send + 'static,
) {
    if let Ok(mut locked) = registry.try_lock() {
        step(&mut locked);
        return;
    }
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            let mut locked = registry.lock().await;
            step(&mut locked);
        });
    }
}
/// The swap hook's half of senpi `followRunningSession`: when the lock is held, the host's sync after each replacing
/// command covers the moment until the follow runs.
fn follow_after_swap(
    registry: &std::sync::Weak<tokio::sync::Mutex<RpcSessionRegistry>>,
    handle: &str,
) {
    let Some(registry) = registry.upgrade() else {
        return;
    };
    let handle = handle.to_owned();
    when_unlocked(registry, move |registry| {
        registry.follow_running_session(&handle)
    });
}
/// senpi `ClientAdmissions.sealQueuedOnReplace` + `EffectLedger.sealOnReplace` for the ledgers published under
/// `route`: the before-replace listener a host session (and the stdio session) installs.
pub fn seal_ledgers_on_replace(route: String) -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(move || {
        crate::client_admissions::ClientAdmissions::seal_queued_on_replace(&route);
        crate::effect_ledger::EffectLedger::seal_on_replace(&route);
    })
}
impl RpcSessionRegistry {
    pub fn size(&self) -> usize {
        self.entries
            .values()
            .filter(|entry| !entry.speculative)
            .count()
    }
    /// senpi `reserveHandle`: a handle a dormant row is listed under, distinct from every open entry's. The entry
    /// it names later is the one an open of the same path creates, so a client that listed a parked session keeps
    /// the handle it listed.
    pub fn reserve_handle(&mut self) -> String {
        self.next_handle += 1;
        format!("rpc-{}", self.next_handle)
    }
    /// The oldest OPEN, loaded session of this registry (senpi#7107 `registry.list().find(row => row.status ===
    /// "open")`, whose binding must exist to answer): handles are `rpc-<n>` in open order, so the numerically
    /// smallest one is the oldest. Speculative entries, sessions still opening, closing ones and entries with no
    /// runtime never answer.
    pub fn oldest_open_session_id(&self) -> Option<String> {
        self.entries
            .iter()
            .filter(|(_, entry)| {
                !entry.speculative
                    && entry.close.state == RpcSessionState::Open
                    && entry.runtime.is_some()
            })
            .min_by_key(|(handle, _)| Self::handle_ordinal(handle.as_str()))
            .map(|(handle, _)| handle.clone())
    }
    /// A handle's open-order number (`rpc-<n>`); a handle of any other shape sorts last.
    fn handle_ordinal(handle: &str) -> u64 {
        handle
            .strip_prefix("rpc-")
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(u64::MAX)
    }
    fn size_changed(&self) {
        if let Some(hook) = &self.on_size_change {
            hook(self.size());
        }
    }
    pub fn claim_park(
        &mut self,
        handle: &str,
        retain_on_disconnect: bool,
        now: f64,
    ) -> Result<(String, Option<String>), RpcSessionRegistryError> {
        let runtime = {
            let entry = self
                .entries
                .get(handle)
                .filter(|e| e.speculative && e.close.state == RpcSessionState::Open)
                .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?;
            entry
                .runtime
                .clone()
                .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?
        };
        runtime
            .persist_session()
            .map_err(|err| RpcSessionRegistryError::new("open_failed", Some(&err), None))?;
        let durable_id = runtime.session().session_id();
        for other in self.entries.values() {
            if !other.speculative
                && other.durable_session_id.as_deref() == Some(durable_id.as_str())
            {
                return Err(RpcSessionRegistryError::new(
                    "session_id_in_use",
                    None,
                    None,
                ));
            }
        }
        if let Some(entry) = self.entries.get_mut(handle) {
            entry.speculative = false;
            entry.close.attachments = 1;
            entry.close.retain_on_disconnect = retain_on_disconnect;
            entry.last_command_at = now;
        }
        self.sync_runtime_metadata(crate::session_registry_claims::SessionFileKeyResolution::Fresh);
        self.size_changed();
        let session_path = self
            .entries
            .get(handle)
            .and_then(|entry| entry.session_path.clone());
        Ok((durable_id, session_path))
    }
    pub fn get(&self, handle: &str) -> Option<&RpcSessionEntry> {
        self.entries.get(handle)
    }
    /// senpi `holderPids`: the live processes registered to this host's daemon, which a held-session
    /// check counts as this host's own family rather than as foreign holders.
    pub fn holder_pids(&self) -> Vec<u32> {
        self.path_reservations
            .as_ref()
            .map(|reservations| reservations.holder_pids(None))
            .unwrap_or_default()
    }
    pub fn get_mut(&mut self, handle: &str) -> Option<&mut RpcSessionEntry> {
        self.entries.get_mut(handle)
    }
    pub fn get_for_command(
        &mut self,
        handle: &str,
        command: &str,
        now: f64,
    ) -> Result<&mut RpcSessionEntry, RpcSessionRegistryError> {
        let entry = self
            .entries
            .get_mut(handle)
            .filter(|entry| !entry.speculative)
            .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?;
        if entry.close.state == RpcSessionState::Closing
            && !matches!(
                command,
                "abort"
                    | "abort_bash"
                    | "extension_ui_response"
                    | "extension_ui_progress"
                    | "host_response"
            )
        {
            return Err(RpcSessionRegistryError::new("session_closing", None, None));
        }
        if !matches!(
            entry.close.state,
            RpcSessionState::Open | RpcSessionState::Closing
        ) {
            return Err(RpcSessionRegistryError::new("unknown_session", None, None));
        }
        // Polling a session nobody holds is observation, not work that needs its runtime; an attached
        // client's polling keeps its session alive exactly as before.
        if entry.close.attachments > 0
            || crate::session_command_activity::refreshes_session_activity(command)
        {
            entry.last_command_at = now;
        }
        Ok(entry)
    }
    /// senpi `attachSession` (`attachLiveSession`): a synchronous refcount change on an open entry; never opens a
    /// path and never applies a launch profile. Returns the runtime when the attach ended a retained session's
    /// parked window, so the caller emits `session_resumed` through it.
    pub fn attach_session(
        &mut self,
        handle: &str,
        now: f64,
    ) -> Result<
        Option<Arc<maho_core::agent_session_runtime::AgentSessionRuntime>>,
        RpcSessionRegistryError,
    > {
        let entry = self
            .entries
            .get_mut(handle)
            .filter(|entry| entry.close.state == RpcSessionState::Open)
            .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?;
        let was_parked = entry.close.retain_on_disconnect && entry.close.attachments == 0;
        entry.close.attachments += 1;
        entry.last_command_at = now;
        // senpi `markPathAttached`: a path this host serves a client on is never reclaimable from it.
        if let Some(key) = &entry.close.reservation_key
            && let Some(claims) = self.path_reservations.as_mut()
        {
            claims.set_attached(key, true);
        }
        Ok(if was_parked {
            entry.runtime.clone()
        } else {
            None
        })
    }
    pub fn set_worker_admission(&mut self, refusal: Option<(u64, u64)>) {
        self.worker_refusal = refusal;
    }
    pub async fn dispatch_command(
        &mut self,
        handle: &str,
        command: &crate::rpc_types::RpcCommand,
        kind: &str,
        now: f64,
        activity: &crate::session_attribution::SessionActivityRegistry,
    ) -> Result<Option<crate::rpc_types::RpcResponse>, RpcSessionRegistryError> {
        let entry = self.get_for_command(handle, kind, now)?;
        let runtime = entry
            .runtime
            .as_ref()
            .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?;
        crate::session_attribution::run_with_session_attribution(
            activity,
            crate::session_attribution::SessionAttribution {
                session_id: Some(handle.into()),
                tool: None,
                job: None,
            },
            async {
                maho_ai::node::provider_scope::run_with_provider_scope_async(
                    &entry.scope,
                    crate::connection_handler::handle_session_command(runtime.session(), command),
                )
                .await
                .map_err(|error| {
                    RpcSessionRegistryError::new("session_closed", Some(&error.to_string()), None)
                })
                .map(|response| {
                    response.map(|mut response| {
                        response.session_id = Some(handle.into());
                        response
                    })
                })
            },
        )
        .await
    }
    /// The claims this host publishes for its sessions' files (senpi `createEndpointReservations`).
    pub fn set_path_reservations(
        &mut self,
        reservations: Option<crate::host_reservations::BoundPathReservations>,
    ) {
        self.path_reservations = reservations;
    }
    /// What the runtime of the admitted open `handle` is built from (senpi `runtimeProfile`); taken once.
    pub fn take_runtime_profile(&mut self, handle: &str) -> Option<RpcSessionLaunchProfile> {
        self.runtime_profiles.remove(handle)
    }
    /// A registry whose installed runtimes keep their entries in line with every in-place replacement (senpi#6484
    /// `setAfterSessionSwap(followRunningSession)`): `registry` is the lock this registry is built into.
    pub fn following_swaps(registry: &std::sync::Weak<tokio::sync::Mutex<Self>>) -> Self {
        Self {
            follow_swaps: Some(registry.clone()),
            ..Self::default()
        }
    }
    /// senpi `syncRuntimeMetadata`: every entry's reservation and claim follow the file its runtime writes.
    pub fn sync_runtime_metadata(
        &mut self,
        resolution: crate::session_registry_claims::SessionFileKeyResolution,
    ) {
        for entry in self.entries.values_mut() {
            follow_entry(
                entry,
                &mut self.reservations,
                self.path_reservations.as_mut(),
                resolution,
            );
        }
    }
    /// senpi#6495 `reserveSwitchTarget` for the entry `handle` names: reserves the file its `switch_session` names
    /// under `key` (resolved off the host thread by `session_registry_claims::switch_target_key`, senpi#4565), or
    /// refuses it while another handle of this host holds it. `Ok(None)` reserves nothing: the entry's own file, or no
    /// such entry.
    pub fn reserve_switch_target(
        &mut self,
        handle: &str,
        key: &crate::session_registry_claims::SwitchTargetKey,
    ) -> Result<Option<String>, RpcSessionRegistryError> {
        let Some(entry) = self.entries.get(handle) else {
            return Ok(None);
        };
        crate::session_registry_claims::reserve_switch_target(
            entry.close.reservation_key.as_deref(),
            &mut self.reservations,
            key,
        )
    }
    /// Gives back what `reserve_switch_target` reserved for `handle`, unless the switch left the entry on that file.
    pub fn give_back_switch_target(&mut self, handle: &str, key: &str) {
        let entry_key = self
            .entries
            .get(handle)
            .and_then(|entry| entry.close.reservation_key.as_deref());
        crate::session_registry_claims::give_back_switch_target(
            entry_key,
            &mut self.reservations,
            key,
        );
    }
    /// senpi `followRunningSession` for the entry `handle` names.
    /// senpi `assertDurableIdAvailable`: refuses a second live session sharing `id`, skipping `opening_handle`.
    pub fn assert_durable_id_available(
        &self,
        id: &str,
        opening_handle: Option<&str>,
    ) -> Result<(), RpcSessionRegistryError> {
        crate::session_registry_claims::assert_durable_id_available(
            &self.entries,
            id,
            opening_handle,
        )
    }

    pub fn follow_running_session(&mut self, handle: &str) {
        if let Some(entry) = self.entries.get_mut(handle) {
            follow_entry(
                entry,
                &mut self.reservations,
                self.path_reservations.as_mut(),
                crate::session_registry_claims::SessionFileKeyResolution::Fresh,
            );
        }
    }
    /// senpi `openRegistrySession`'s synchronous decision: attach to the entry holding the path
    /// (`attachToOpenSession`), hand back the in-flight open to wait on, or reserve and claim the path and record
    /// the opening entry (`takeCrossGenerationClaim` + `buildOpeningEntry`).
    pub fn admit_open(
        &mut self,
        profile: RpcSessionLaunchProfile,
        retain: bool,
        now: f64,
    ) -> Result<OpenAdmission, RpcSessionRegistryError> {
        self.admit_open_with_policy(profile, retain, now, false)
    }
    pub fn admit_open_with_policy(
        &mut self,
        profile: RpcSessionLaunchProfile,
        retain: bool,
        now: f64,
        attach_only: bool,
    ) -> Result<OpenAdmission, RpcSessionRegistryError> {
        self.admit_open_under_handle(profile, retain, now, attach_only, None, None)
    }
    /// [`Self::admit_open_with_policy`] with the handle the new entry takes chosen by the caller: a wake of a dormant
    /// row opens under the handle that row was listed with, so the session a client listed keeps its handle
    /// (senpi `openUnderDormantHandle`). `None` allocates one, as every other open does. `admitted_session_id`
    /// carries the transcript header id locked by retirement admission on a path-only resume (senpi#3107).
    pub fn admit_open_under_handle(
        &mut self,
        mut profile: RpcSessionLaunchProfile,
        retain: bool,
        now: f64,
        attach_only: bool,
        reserved_handle: Option<String>,
        admitted_session_id: Option<String>,
    ) -> Result<OpenAdmission, RpcSessionRegistryError> {
        validate_profile_paths(&profile)?;
        if let Some(path) = &profile.session_path {
            profile.session_path = Some(
                canonical_path(Path::new(path))
                    .map_err(|error| {
                        RpcSessionRegistryError::new("invalid_path", Some(&error.to_string()), None)
                    })?
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        self.sync_runtime_metadata(crate::session_registry_claims::SessionFileKeyResolution::Fresh);
        let entries = self
            .entries
            .values()
            .filter(|entry| !entry.speculative)
            .map(|entry| DurableSessionIdentity {
                state: entry.close.state,
                durable_session_id: entry.durable_session_id.clone(),
                reservation_key: entry.close.reservation_key.clone(),
            })
            .collect::<Vec<_>>();
        check_durable_session_collision(
            profile.durable_session_id.as_deref(),
            profile.session_path.as_deref(),
            &entries,
        )?;
        if let Some(path) = profile.session_path.clone()
            && (self.reservations.contains(&path)
                || self
                    .entries
                    .values()
                    .any(|entry| entry.close.reservation_key.as_ref() == Some(&path)))
        {
            let completions = &self.open_completions;
            let candidates = self
                .entries
                .iter_mut()
                .map(
                    |(handle, entry)| crate::session_registry_attach::AttachCandidate {
                        handle,
                        entry,
                        open_completion: completions
                            .get(handle)
                            .map(|(_, completion)| completion.clone()),
                    },
                )
                .collect();
            return match crate::session_registry_attach::attach_to_open_session(
                candidates,
                &path,
                &profile,
                retain,
                self.path_reservations.as_mut(),
                now,
            )? {
                crate::session_registry_attach::AttachDecision::Attached { session_id, .. } => {
                    Ok(OpenAdmission::Attached(session_id))
                }
                crate::session_registry_attach::AttachDecision::Wait(completion) => {
                    Ok(OpenAdmission::Wait {
                        completion,
                        session_path: path,
                    })
                }
            };
        }
        if attach_only {
            return Err(RpcSessionRegistryError::new(
                crate::rpc_types::RPC_ERROR_SESSION_NOT_HELD,
                None,
                Some(
                    serde_json::json!({"reason": "session_not_held", "action": "rediscover_holder"}),
                ),
            ));
        }
        if profile.session_kind == Some(maho_ext_api::SessionKind::Worker)
            && let Some((rss, retry)) = self.worker_refusal
        {
            return Err(RpcSessionRegistryError::new(
                "host_memory_pressure",
                None,
                Some(serde_json::json!({"rssMb":rss,"retry_after_ms":retry})),
            ));
        }
        // All same-path attaches have already returned. Reject a conflicting durable id (explicit or
        // header-admitted) before reserving the path or inserting the opening entry (senpi#3107).
        let opening_durable_id = profile.durable_session_id.clone().or(admitted_session_id);
        if let Some(id) = opening_durable_id.as_deref() {
            self.assert_durable_id_available(id, None)?;
        }
        // Taken before the entry exists, with no await between: a concurrent open for the same path finds the
        // reservation held. A live claim another generation holds gives the reservation back and refuses.
        let mut settle_claim = None;
        if let Some(path) = &profile.session_path {
            self.reservations.insert(path.clone());
            if let Some(claims) = self.path_reservations.as_mut() {
                settle_claim = Some(crate::session_registry_claims::take_cross_generation_claim(
                    &mut self.reservations,
                    &self.pending_claims,
                    claims,
                    path,
                )?);
            }
        }
        self.next_handle += 1;
        let handle = reserved_handle.unwrap_or_else(|| format!("rpc-{}", self.next_handle));
        let opening = crate::session_registry_opening::build_opening_entry(
            crate::session_registry_opening::OpeningInput {
                profile: &profile,
                session_path: profile.session_path.clone(),
                requested_durable_id: opening_durable_id,
                retain_on_disconnect: retain,
                now,
            },
        );
        let mut runtime_profile = opening.runtime_profile;
        runtime_profile.session_start_reason = opening
            .session_start_event
            .as_ref()
            .map(|event| event.reason);
        let is_speculative = opening.entry.speculative;
        self.entries.insert(handle.clone(), opening.entry);
        if !is_speculative {
            self.size_changed();
        }
        self.open_completions.insert(
            handle.clone(),
            (opening.settle_open, opening.open_completion),
        );
        self.runtime_profiles
            .insert(handle.clone(), runtime_profile);
        if let Some(settle) = settle_claim {
            settle();
        }
        Ok(OpenAdmission::Create(handle))
    }
    /// Settles an opening entry's open completion: waiters attach (`true`) or retry (`false`).
    fn settle_open(&mut self, handle: &str, opened: bool) {
        if let Some((settle, _)) = self.open_completions.remove(handle) {
            settle.send_replace(Some(opened));
        }
        self.runtime_profiles.remove(handle);
    }
    /// Gives an entry's path reservation and cross-generation claim back.
    fn release_reservation(&mut self, key: Option<&str>) {
        let Some(key) = key else {
            return;
        };
        self.reservations.remove(key);
        if let Some(claims) = self.path_reservations.as_mut() {
            claims.release(key);
        }
    }
    pub fn install_runtime(
        &mut self,
        handle: &str,
        runtime: Arc<maho_core::agent_session_runtime::AgentSessionRuntime>,
    ) -> Result<(), RpcSessionRegistryError> {
        let transcript_id = runtime.session().session_id();
        let speculative = self
            .entries
            .get(handle)
            .filter(|entry| entry.close.state == RpcSessionState::Opening)
            .map(|entry| entry.speculative)
            .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?;
        if !speculative {
            self.assert_durable_id_available(&transcript_id, Some(handle))?;
        }
        let entry = self
            .entries
            .get_mut(handle)
            .filter(|entry| entry.close.state == RpcSessionState::Opening)
            .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?;
        if !entry.speculative {
            entry.durable_session_id = Some(transcript_id);
        }
        entry.session_path = runtime.session().session_file();
        // senpi#7979 `adoptRuntimePersona`: an open that named no persona of a file that records one runs under the
        // recorded one, and the attach check and a park record read it off the entry's profile.
        if entry.profile.persona.is_none()
            && let Some(Ok((persona, _))) = runtime.session().with_session_manager(|manager| {
                crate::session_persona::recorded_session_persona(&manager.entries())
            })
        {
            entry.profile.persona = Some(persona);
        }
        // senpi `openSession`: the lane bootstraps from the manager's journal before admission.
        let compact_updates = self
            .compact_updates
            .unwrap_or_else(maho_core::engine_socket_flag::compact_updates_enabled);
        if compact_updates && !self.worker_isolate {
            let mut lane = crate::session_acceptance_lane::SessionAcceptanceLane::default();
            let transcript = runtime
                .session()
                .with_session_manager_mut(|manager| manager.begin_transcript_journal());
            lane.bootstrap(
                crate::session_acceptance_lane::SessionBootstrap { transcript },
                None,
            );
            runtime
                .session()
                .set_session_recovery_epoch(lane.recovery_epoch());
            entry.acceptance = Some(Arc::new(std::sync::Mutex::new(lane)));
        }
        // senpi `openRegistrySession`/`createEntrySwitchSession`: a replacement in place seals the outgoing
        // session's queued client input and held model switches while its transcript can still be written. The
        // ledgers are keyed by the host handle, which survives the replacement.
        runtime
            .session()
            .on_before_session_replace(seal_ledgers_on_replace(handle.to_owned()));
        if let Some(registry) = &self.follow_swaps {
            let (registry, handle) = (registry.clone(), handle.to_owned());
            runtime
                .session()
                .set_after_session_swap(Some(Arc::new(move || {
                    follow_after_swap(&registry, &handle)
                })));
        }
        if let Some(session_env) = &entry.profile.session_env {
            runtime.session().set_session_env(session_env.clone());
        }
        // senpi#7944: a session opened under a grant policy runs under it from its first turn: withholding
        // is applied last over the host's own resource inputs, and the extensions read it verbatim.
        if let Some(grants) = entry
            .profile
            .persona
            .as_ref()
            .and_then(|persona| persona.grants.clone())
        {
            runtime.session().set_session_grants(Some(grants));
        }
        entry.close.writing = true;
        entry.close.state = RpcSessionState::Open;
        entry.runtime = Some(runtime);
        self.settle_open(handle, true);
        Ok(())
    }
    pub async fn create_admitted_runtime(
        &mut self,
        handle: &str,
        create: impl std::future::Future<
            Output = Result<maho_core::agent_session_runtime::AgentSessionRuntime, String>,
        >,
    ) -> Result<(), RpcSessionRegistryError> {
        let scope = self
            .entries
            .get(handle)
            .filter(|entry| entry.close.state == RpcSessionState::Opening)
            .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?
            .scope
            .clone();
        let created =
            maho_ai::node::provider_scope::run_with_provider_scope_async(&scope, create).await;
        match created {
            Ok(Ok(runtime)) => {
                let runtime = Arc::new(runtime);
                match self.install_runtime(handle, Arc::clone(&runtime)) {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        runtime.dispose().await;
                        self.rollback_open(handle).await;
                        Err(error)
                    }
                }
            }
            result => {
                self.rollback_open(handle).await;
                let reason = match result {
                    Ok(Err(reason)) => reason,
                    Err(reason) => reason.to_string(),
                    Ok(Ok(_)) => unreachable!(),
                };
                Err(RpcSessionRegistryError::new(
                    "open_failed",
                    Some(&reason),
                    None,
                ))
            }
        }
    }
    pub async fn rollback_open(&mut self, handle: &str) {
        if let Some(entry) = self.entries.get(handle) {
            if let Some(runtime) = &entry.runtime {
                runtime.dispose().await;
            }
            entry.scope.close();
        }
        if let Some(entry) = self.entries.remove(handle) {
            self.release_reservation(entry.close.reservation_key.as_deref());
            if !entry.speculative {
                self.size_changed();
            }
        }
        self.settle_open(handle, false);
    }
    /// The sessions senpi `releaseSettledMemory` sheds (senpi#7966): open, not speculative, with a runtime.
    pub fn open_sessions(&self) -> Vec<maho_core::agent_session::AgentSession> {
        self.entries
            .values()
            .filter(|entry| !entry.speculative && entry.close.state == RpcSessionState::Open)
            .filter_map(|entry| entry.runtime.as_ref())
            .map(|runtime| runtime.session().clone())
            .collect()
    }
    pub fn list_sessions(&mut self, include_workers: bool) -> Vec<serde_json::Value> {
        self.sync_runtime_metadata(crate::session_registry_claims::SessionFileKeyResolution::Known);
        let now = crate::connection_handler::now_ms();
        self.entries.iter().filter(|(_,entry)|!entry.speculative&&entry.close.state!=RpcSessionState::Quarantined&&(include_workers||entry.identity.kind!=maho_ext_api::SessionKind::Worker)).map(|(handle,entry)|{
            let status=match entry.close.state{RpcSessionState::Opening=>"opening",RpcSessionState::Open=>"open",RpcSessionState::Closing=>"closing",RpcSessionState::Quarantined=>"quarantined",RpcSessionState::Closed=>"closed"};
            let mut row=serde_json::json!({"sessionId":handle,"cwd":entry.runtime.as_ref().map_or_else(||entry.profile.runtime.cwd.clone(),|runtime|runtime.session().cwd()),"status":status,"attachments":entry.close.attachments,"kind":if entry.identity.kind==maho_ext_api::SessionKind::Worker{"worker"}else{"interactive"},"tool_child":entry.runtime.as_ref().and_then(|runtime|serde_json::to_value(runtime.session().tool_child_row()).ok()).unwrap_or_else(||serde_json::json!({"state":"none"}))});
            row["idleMs"]=(now-entry.last_command_at).max(0.0).into();
            row["retain_on_disconnect"]=entry.close.retain_on_disconnect.into();
            // senpi#7580: a memory-only session's row says so; it still counts as a live session.
            if entry.profile.memory_only{row["persistence"]="none".into();}
            if let Some(id)=&entry.durable_session_id{row["durableSessionId"]=id.clone().into();}
            if let Some(path)=&entry.session_path{row["sessionPath"]=path.clone().into();}
            if let Some(name)=entry.runtime.as_ref().and_then(|runtime|runtime.session().session_name()){row["name"]=name.into();}
            if let Some(runtime)=&entry.runtime && runtime.session().is_streaming() && let Some(wait)=runtime.session().retry_wait() && let Ok(redacted)=serde_json::to_value(maho_core::retry_wait::redacted_retry_wait(&wait)){row["waiting"]=redacted;}
            // senpi#7583/#8017: a paused session reports why, since when, and how many peer deliveries wait behind the hold.
            if let Some(runtime)=&entry.runtime && let Some(hold)=crate::session_row_hold::live_row_hold(runtime.session()){row["hold"]=hold;}
            if include_workers{row["context"]=serde_json::Value::Object(crate::session_context_patch::published_session_context(&entry.identity.context,entry.context_overlay.as_ref()));}
            row
        }).collect()
    }
    pub fn mark_close(
        &mut self,
        handle: &str,
        detach: bool,
    ) -> Result<crate::session_teardown::CloseClaim, RpcSessionRegistryError> {
        let entry = self
            .entries
            .get_mut(handle)
            .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?;
        // A session mid-turn keeps its claim until it parks: reclaiming it would put two writers on one transcript.
        entry.close.writing =
            crate::session_teardown::session_is_writing(None, entry.runtime.as_deref());
        let claim = crate::session_teardown::begin_session_close(&mut entry.close, detach)?;
        // A retained session parked at zero attachments is reclaimable by another generation again.
        if let Some(key) = &claim.mark_detached
            && let Some(claims) = self.path_reservations.as_mut()
        {
            claims.set_attached(key, false);
        }
        Ok(claim)
    }
    pub async fn close_marked(
        &mut self,
        handle: &str,
        grace_ms: u64,
    ) -> Result<Option<crate::session_teardown::RuntimeCloseCompletion>, RpcSessionRegistryError>
    {
        let entry = self
            .entries
            .get(handle)
            .filter(|entry| entry.close.state == RpcSessionState::Closing)
            .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?;
        let close_cause = entry.close.close_cause;
        let completion = if let Some(runtime) = &entry.runtime {
            Some(
                crate::session_teardown::close_runtime_with_grace(
                    Arc::clone(runtime),
                    entry.scope.clone(),
                    grace_ms,
                    close_cause,
                )
                .await,
            )
        } else {
            entry.scope.close();
            None
        };
        if let Some(entry) = self.entries.remove(handle) {
            self.release_reservation(entry.close.reservation_key.as_deref());
            if !entry.speculative {
                self.size_changed();
            }
        }
        Ok(completion)
    }
}
/// senpi `assertValidSessionId` as a check: non-empty, alphanumerics plus `.`, `_` and `-`, starting and ending with
/// an alphanumeric.
pub fn is_valid_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}
pub fn validate_profile_paths(
    profile: &RpcSessionLaunchProfile,
) -> Result<(), RpcSessionRegistryError> {
    // senpi `validateProfile` uses node `path.isAbsolute`, which on win32 also accepts a rooted path without a
    // drive ("/tmp"); `Path::has_root` is that check on every platform, `Path::is_absolute` is not.
    if !Path::new(&profile.runtime.cwd).has_root()
        || profile
            .session_path
            .as_ref()
            .is_some_and(|path| !Path::new(path).has_root())
    {
        return Err(RpcSessionRegistryError::new("invalid_path", None, None));
    }
    // senpi `validateProfile`: a durable id must be one the session manager accepts (`assertValidSessionId`, checked
    // here instead of asserted: the native assertion panics).
    if let Some(id) = &profile.durable_session_id
        && !is_valid_session_id(id)
    {
        return Err(RpcSessionRegistryError::new(
            "invalid_session_id",
            Some(
                "Session id must be non-empty, contain only alphanumeric characters, '-', '_', and '.', and start and end with an alphanumeric character",
            ),
            None,
        ));
    }
    Ok(())
}
pub fn check_durable_session_collision(
    requested_id: Option<&str>,
    session_path: Option<&str>,
    entries: &[DurableSessionIdentity],
) -> Result<(), RpcSessionRegistryError> {
    if let Some(requested_id) = requested_id {
        for entry in entries {
            if entry.state == RpcSessionState::Closed
                || entry.durable_session_id.as_deref() != Some(requested_id)
            {
                continue;
            }
            if session_path.is_some() && entry.reservation_key.as_deref() == session_path {
                continue;
            }
            return Err(RpcSessionRegistryError::new(
                "session_id_in_use",
                None,
                None,
            ));
        }
    }
    Ok(())
}
pub fn session_identity(profile: &RpcSessionLaunchProfile) -> SessionIdentity {
    SessionIdentity {
        kind: profile.session_kind.unwrap_or_default(),
        context: Arc::new(profile.session_context.clone().unwrap_or_default()),
    }
}
/// The launch inputs an open froze (senpi `frozenProfile`). Rust's ownership already replaces
/// `Object.freeze`; the value is cloned so the entry and the runtime share no aliasing.
pub fn frozen_profile(profile: &RpcSessionLaunchProfile) -> RpcSessionLaunchProfile {
    profile.clone()
}
/// senpi `canonicalSessionPath` (`session-path-key.ts`, senpi#2206): one key for every spelling of one file. A path
/// whose directories do not exist yet keeps its missing tail verbatim under the deepest ancestor that exists, so a
/// task child's session path under a not-yet-created `sessions/<task>/` directory opens instead of failing as
/// `invalid_path`. The real ancestor is spelled like node `realpathSync` (no Windows `\\?\` verbatim prefix).
pub fn canonical_path(path: &Path) -> std::io::Result<PathBuf> {
    use maho_core::paths::strip_verbatim_prefix;
    // node `path.resolve` is lexical: `.` and `..` fold before any lookup, so a `..` inside a missing tail never
    // survives as a name (`std::path::absolute` keeps `..` on Unix).
    let mut absolute = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                absolute.pop();
            }
            other => absolute.push(other),
        }
    }
    // Only a component that does not exist is kept verbatim; any other failure (a file used as a directory, a
    // symlink loop, no permission) is the caller's `invalid_path`, not a key spelled past it.
    let mut missing = Vec::new();
    let mut existing = absolute.as_path();
    let real = loop {
        match existing.canonicalize() {
            Ok(real) => break real,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = existing.parent() else {
                    return Ok(absolute);
                };
                missing.push(existing.file_name().unwrap_or_default().to_owned());
                existing = parent;
            }
            Err(error) => return Err(error),
        }
    };
    Ok(missing
        .into_iter()
        .rev()
        .fold(strip_verbatim_prefix(real), |key, part| key.join(part)))
}
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("{code}{suffix}")]
pub struct RpcSessionRegistryError {
    pub code: String,
    pub detail: Option<serde_json::Value>,
    suffix: String,
}
impl RpcSessionRegistryError {
    pub fn new(code: &str, reason: Option<&str>, detail: Option<serde_json::Value>) -> Self {
        Self {
            code: code.into(),
            detail,
            suffix: if code == "open_failed" {
                reason
                    .filter(|reason| !reason.is_empty())
                    .map_or(String::new(), |reason| format!(": {reason}"))
            } else {
                String::new()
            },
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn attach_only_refuses_without_allocating_entries_or_reservations() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = RpcSessionLaunchProfile::default();
        profile.runtime.cwd = root.path().to_string_lossy().into_owned();
        profile.session_path = Some(
            root.path()
                .join("unheld.jsonl")
                .to_string_lossy()
                .into_owned(),
        );
        let mut registry = RpcSessionRegistry::default();
        let error = registry
            .admit_open_with_policy(profile, false, 0., true)
            .err()
            .unwrap();
        assert_eq!(error.code, "session_not_held");
        assert!(registry.entries.is_empty());
        assert!(registry.reservations.is_empty());
        assert!(registry.open_completions.is_empty());
        assert_eq!(registry.next_handle, 0);
    }
    #[test]
    fn frozen_profile_isolates_the_caller_copy() {
        let mut profile = RpcSessionLaunchProfile {
            runtime: Default::default(),
            session_path: None,
            durable_session_id: None,
            session_kind: None,
            session_context: Some(BTreeMap::from([("owner".into(), "a".into())])),
            ..Default::default()
        };
        let frozen = frozen_profile(&profile);
        profile
            .session_context
            .as_mut()
            .unwrap()
            .insert("owner".into(), "b".into());
        assert_eq!(frozen.session_context.unwrap()["owner"], "a");
    }
    /// senpi#8557: `frozenProfile` keeps `retryFallback.modelConfigFallback` as it was (omitted, `false` or `true`),
    /// so an explicit `false` still overrides an enabled host setting after the open's copy.
    #[test]
    fn frozen_profile_keeps_the_retry_fallback_model_config_fallback() {
        for model_config_fallback in [None, Some(false), Some(true)] {
            let mut retry_fallback = serde_json::json!({
                "modelFallback": true,
                "fallbackChains": {"faux/faux-1": ["faux/faux-2"]},
            });
            if let Some(value) = model_config_fallback {
                retry_fallback["modelConfigFallback"] = serde_json::json!(value);
            }
            let profile = RpcSessionLaunchProfile {
                retry_fallback: Some(retry_fallback.clone()),
                ..Default::default()
            };
            assert_eq!(
                frozen_profile(&profile).retry_fallback,
                Some(retry_fallback),
                "{model_config_fallback:?}"
            );
        }
    }
    #[test]
    fn launch_paths_must_be_absolute_before_creation() {
        let mut profile = RpcSessionLaunchProfile {
            runtime: Default::default(),
            session_path: None,
            durable_session_id: None,
            session_kind: None,
            session_context: None,
            ..Default::default()
        };
        profile.runtime.cwd = "relative".into();
        assert_eq!(
            validate_profile_paths(&profile).unwrap_err().code,
            "invalid_path"
        );
        let abs_cwd = if cfg!(windows) {
            "C:\\absolute"
        } else {
            "/absolute"
        };
        let abs_session = if cfg!(windows) {
            "C:\\session"
        } else {
            "/session"
        };
        profile.runtime.cwd = abs_cwd.into();
        assert!(validate_profile_paths(&profile).is_ok());
        profile.session_path = Some("relative".into());
        assert!(validate_profile_paths(&profile).is_err());
        profile.session_path = Some(abs_session.into());
        assert!(validate_profile_paths(&profile).is_ok());
    }
    fn registry_with(state: RpcSessionState, attachments: i64) -> RpcSessionRegistry {
        let mut registry = RpcSessionRegistry::default();
        let mut profile = RpcSessionLaunchProfile::default();
        profile.runtime.cwd = if cfg!(windows) { "C:\\cwd" } else { "/cwd" }.into();
        let crate::session_registry::OpenAdmission::Create(handle) =
            registry.admit_open(profile, true, 0.).unwrap()
        else {
            panic!("a fresh open creates");
        };
        let entry = registry.get_mut(&handle).unwrap();
        entry.close.state = state;
        entry.close.attachments = attachments;
        registry
    }
    // senpi#7107: a session-less extension read goes to the oldest session that is open AND loaded. The entries
    // here have no runtime, so each is skipped (open but unloaded, still opening, closing, speculative); the
    // loaded pick is covered through a real host in `tests/read_extension_state.rs`.
    #[test]
    fn an_entry_that_is_not_open_and_loaded_is_never_the_oldest_open_session() {
        let mut registry = RpcSessionRegistry::default();
        for (state, speculative) in [
            (RpcSessionState::Opening, false),
            (RpcSessionState::Closing, false),
            (RpcSessionState::Open, true),
            (RpcSessionState::Open, false),
        ] {
            let mut profile = RpcSessionLaunchProfile::default();
            profile.runtime.cwd = if cfg!(windows) { "C:\\cwd" } else { "/cwd" }.into();
            let OpenAdmission::Create(handle) = registry.admit_open(profile, true, 0.).unwrap()
            else {
                panic!("a fresh open creates");
            };
            let entry = registry.get_mut(&handle).unwrap();
            entry.close.state = state;
            entry.speculative = speculative;
        }
        assert_eq!(registry.oldest_open_session_id(), None);
    }
    // senpi#7107: the oldest session is the numerically smallest `rpc-<n>`, not the first in text order.
    #[test]
    fn handles_order_by_open_number_not_by_text() {
        assert!(
            RpcSessionRegistry::handle_ordinal("rpc-2")
                < RpcSessionRegistry::handle_ordinal("rpc-10")
        );
        assert_eq!(RpcSessionRegistry::handle_ordinal("elsewhere-1"), u64::MAX);
        assert_eq!(RpcSessionRegistry::handle_ordinal("rpc-x"), u64::MAX);
    }
    /// senpi `onSizeChange`: an admitted open and a rolled-back one each tell the hook the entry count.
    #[tokio::test]
    async fn every_admit_and_removal_reports_the_entry_count() {
        let sizes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut registry = RpcSessionRegistry::default();
        let seen = Arc::clone(&sizes);
        registry.on_size_change = Some(Arc::new(move |size| seen.lock().unwrap().push(size)));
        let mut profile = RpcSessionLaunchProfile::default();
        profile.runtime.cwd = if cfg!(windows) { "C:\\cwd" } else { "/cwd" }.into();
        let OpenAdmission::Create(handle) = registry.admit_open(profile, true, 0.).unwrap() else {
            panic!("a fresh open creates");
        };
        registry.rollback_open(&handle).await;
        assert_eq!(*sizes.lock().unwrap(), vec![1, 0]);
    }
    // senpi `getForCommand`: a closing session still takes control commands, `host_response` included.
    #[test]
    fn a_closing_session_accepts_only_control_commands() {
        let mut registry = registry_with(RpcSessionState::Closing, 0);
        for command in [
            "abort",
            "abort_bash",
            "extension_ui_response",
            "extension_ui_progress",
            "host_response",
        ] {
            assert!(
                registry.get_for_command("rpc-1", command, 1.).is_ok(),
                "{command}"
            );
        }
        assert_eq!(
            registry
                .get_for_command("rpc-1", "prompt", 1.)
                .err()
                .unwrap()
                .code,
            "session_closing"
        );
        let mut opening = registry_with(RpcSessionState::Opening, 1);
        assert_eq!(
            opening
                .get_for_command("rpc-1", "abort", 1.)
                .err()
                .unwrap()
                .code,
            "unknown_session"
        );
    }
    // senpi `getForCommand`: polling a session nobody holds is observation and leaves its idle clock alone.
    #[test]
    fn polling_an_unattached_session_does_not_refresh_its_activity() {
        let mut registry = registry_with(RpcSessionState::Open, 0);
        registry.get_for_command("rpc-1", "get_state", 5.).unwrap();
        assert_eq!(registry.get("rpc-1").unwrap().last_command_at, 0.);
        registry.get_for_command("rpc-1", "prompt", 6.).unwrap();
        assert_eq!(registry.get("rpc-1").unwrap().last_command_at, 6.);
        let mut attached = registry_with(RpcSessionState::Open, 1);
        attached.get_for_command("rpc-1", "get_state", 7.).unwrap();
        assert_eq!(attached.get("rpc-1").unwrap().last_command_at, 7.);
    }
    #[test]
    fn session_listing_clamps_future_activity_to_zero_idle_time() {
        let mut registry = registry_with(RpcSessionState::Open, 0);
        registry
            .get_for_command("rpc-1", "prompt", f64::MAX)
            .unwrap();
        assert_eq!(registry.list_sessions(false)[0]["idleMs"], 0.0);
    }
    // senpi `attachSession`: only an open entry is joined; a parked one reports its runtime for the resume.
    #[test]
    fn attach_session_counts_only_open_entries() {
        let mut registry = registry_with(RpcSessionState::Open, 0);
        assert!(registry.attach_session("rpc-1", 3.).unwrap().is_none());
        assert_eq!(registry.get("rpc-1").unwrap().close.attachments, 1);
        assert_eq!(registry.get("rpc-1").unwrap().last_command_at, 3.);
        let mut closing = registry_with(RpcSessionState::Closing, 1);
        assert_eq!(
            closing
                .attach_session("rpc-1", 3.)
                .err()
                .map(|error| error.code),
            Some("unknown_session".to_owned())
        );
    }
    #[test]
    fn an_invalid_durable_id_is_refused_with_its_own_code() {
        let mut profile = RpcSessionLaunchProfile::default();
        profile.runtime.cwd = if cfg!(windows) { "C:\\cwd" } else { "/cwd" }.into();
        profile.durable_session_id = Some("../escape".into());
        assert_eq!(
            validate_profile_paths(&profile).unwrap_err().code,
            "invalid_session_id"
        );
        profile.durable_session_id = Some("good-id".into());
        assert!(validate_profile_paths(&profile).is_ok());
    }
    #[test]
    fn durable_collision_is_live_only_and_same_reserved_path_may_attach() {
        let entries = [DurableSessionIdentity {
            state: RpcSessionState::Opening,
            durable_session_id: Some("durable".into()),
            reservation_key: Some("/same".into()),
        }];
        assert!(check_durable_session_collision(Some("durable"), Some("/same"), &entries).is_ok());
        assert_eq!(
            check_durable_session_collision(Some("durable"), Some("/other"), &entries)
                .unwrap_err()
                .code,
            "session_id_in_use"
        );
        assert!(check_durable_session_collision(None, None, &entries).is_ok());
        let entries = [DurableSessionIdentity {
            state: RpcSessionState::Closed,
            durable_session_id: Some("durable".into()),
            reservation_key: None,
        }];
        assert!(check_durable_session_collision(Some("durable"), None, &entries).is_ok());
    }
    #[test]
    fn identity_defaults_and_context_do_not_alias_client_inputs() {
        let mut profile = RpcSessionLaunchProfile {
            runtime: Default::default(),
            session_path: None,
            durable_session_id: None,
            session_kind: None,
            session_context: Some(BTreeMap::from([("owner".into(), "a".into())])),
            ..Default::default()
        };
        let identity = session_identity(&profile);
        profile
            .session_context
            .as_mut()
            .unwrap()
            .insert("owner".into(), "b".into());
        assert_eq!(identity.kind, maho_ext_api::SessionKind::Interactive);
        assert_eq!(identity.context["owner"], "a");
    }
    #[test]
    fn canonical_missing_leaf_uses_real_parent() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let parent = root.join("real");
        std::fs::create_dir(&parent).unwrap();
        #[cfg(unix)]
        {
            let alias = root.join("alias");
            std::os::unix::fs::symlink(&parent, &alias).unwrap();
            assert_eq!(
                canonical_path(&alias.join("missing.jsonl")).unwrap(),
                parent.join("missing.jsonl")
            );
            assert_eq!(
                canonical_path(&alias.join("sessions/st_1/child.jsonl")).unwrap(),
                parent.join("sessions/st_1/child.jsonl")
            );
        }
    }
    #[test]
    fn canonical_path_keeps_a_missing_directory_tail_under_the_real_ancestor() {
        let temp = tempfile::tempdir().unwrap();
        let root = maho_core::paths::strip_verbatim_prefix(temp.path().canonicalize().unwrap());
        let path = root.join("sessions").join("st_1").join("child.jsonl");
        assert_eq!(canonical_path(&path).unwrap(), path);
        assert!(!root.join("sessions").exists());
    }
    // Windows reports a path through a file as not found, so only POSIX names this `ENOTDIR`.
    #[cfg(unix)]
    #[test]
    fn canonical_path_refuses_a_path_through_a_regular_file() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert!(canonical_path(&file.join("a").join("child.jsonl")).is_err());
    }
    #[test]
    fn canonical_path_folds_parent_steps_before_resolving_like_node_resolve() {
        let temp = tempfile::tempdir().unwrap();
        let root = maho_core::paths::strip_verbatim_prefix(temp.path().canonicalize().unwrap());
        let parent_step = root.join("missing").join("..").join("child.jsonl");
        assert_eq!(
            canonical_path(&parent_step).unwrap(),
            root.join("child.jsonl")
        );
        let mixed = root
            .join("a")
            .join(".")
            .join("b")
            .join("..")
            .join("c.jsonl");
        assert_eq!(
            canonical_path(&mixed).unwrap(),
            root.join("a").join("c.jsonl")
        );
    }
    fn opening_profile(dir: &Path, name: &str) -> RpcSessionLaunchProfile {
        let mut profile = RpcSessionLaunchProfile::default();
        profile.runtime.cwd = dir.to_string_lossy().into_owned();
        profile.session_path = Some(dir.join(name).to_string_lossy().into_owned());
        profile.runtime.creation_model = Some(("p".into(), "m".into()));
        profile
    }

    fn created(admission: Result<OpenAdmission, RpcSessionRegistryError>) -> String {
        match admission {
            Ok(OpenAdmission::Create(handle)) => handle,
            _ => panic!("expected a create admission"),
        }
    }

    // senpi `openRegistrySession`: an open reserves and claims its path before the entry exists, and a rollback gives
    // both back and tells the waiters the open failed (session-registry-open.ts).
    #[tokio::test]
    async fn an_open_claims_its_path_and_a_rollback_releases_it_and_fails_its_waiters() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let daemon = root.join("daemon");
        let mut registry = RpcSessionRegistry::default();
        registry.set_path_reservations(Some(
            crate::host_reservations::create_session_path_reservations(
                &daemon,
                "this-host".into(),
                None,
                |_| {},
            ),
        ));
        let profile = opening_profile(&root, "s.jsonl");
        let handle = created(registry.admit_open(profile.clone(), false, 0.));
        let key = registry.get(&handle).unwrap().close.reservation_key.clone();
        let claims = || {
            crate::host_reservations::read_session_path_claims(
                &crate::host_daemon_paths::host_daemon_directory_paths(&daemon).reservations_dir,
            )
        };
        assert_eq!(claims().len(), 1);
        assert_eq!(claims()[0].owner.session_path, key.clone().unwrap());
        let Ok(OpenAdmission::Wait {
            completion,
            session_path,
        }) = registry.admit_open(profile.clone(), false, 0.)
        else {
            panic!("a reopen of an opening path waits");
        };
        registry.rollback_open(&handle).await;
        assert!(claims().is_empty());
        let refused =
            crate::session_registry_attach::wait_open_completion(completion, &session_path)
                .await
                .unwrap_err();
        assert_eq!(refused.code, "session_path_in_use");
        assert_eq!(refused.detail.unwrap()["reason"], "open_failed");
        // The path is free again: the retry creates.
        created(registry.admit_open(profile, false, 0.));
    }

    // senpi `buildOpeningEntry`: re-opening an existing file is a resume that drops the create-only choices.
    #[test]
    fn an_open_of_an_existing_file_builds_its_runtime_as_a_resume() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("old.jsonl"), "").unwrap();
        let mut registry = RpcSessionRegistry::default();
        let resumed = created(registry.admit_open(opening_profile(&root, "old.jsonl"), false, 0.));
        let runtime = registry.take_runtime_profile(&resumed).unwrap();
        assert_eq!(
            runtime.session_start_reason,
            Some(maho_ext_api::SessionReason::Resume)
        );
        assert_eq!(runtime.runtime.creation_model, None);
        assert_eq!(
            registry
                .get(&resumed)
                .unwrap()
                .profile
                .runtime
                .creation_model,
            Some(("p".into(), "m".into()))
        );
        let fresh = created(registry.admit_open(opening_profile(&root, "new.jsonl"), false, 0.));
        let runtime = registry.take_runtime_profile(&fresh).unwrap();
        assert_eq!(runtime.session_start_reason, None);
        assert_eq!(
            runtime.runtime.creation_model,
            Some(("p".into(), "m".into()))
        );
    }

    // senpi `takeCrossGenerationClaim`: a live claim another generation holds refuses with its owner and leaves no
    // reservation behind.
    #[cfg(unix)]
    #[test]
    fn a_path_another_generation_holds_is_refused_with_its_owner() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let daemon = root.join("daemon");
        let parent = std::os::unix::process::parent_id();
        let profile = opening_profile(&root, "s.jsonl");
        let mut foreign = crate::host_reservations::create_session_path_reservations(
            &daemon,
            "other-host".into(),
            Some(parent),
            |_| {},
        );
        let key = canonical_path(Path::new(profile.session_path.as_deref().unwrap()))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(foreign.claim(&key, true).is_none());
        let mut registry = RpcSessionRegistry::default();
        registry.set_path_reservations(Some(
            crate::host_reservations::create_session_path_reservations(
                &daemon,
                "this-host".into(),
                None,
                |_| {},
            ),
        ));
        let refused = registry
            .admit_open(profile.clone(), false, 0.)
            .err()
            .expect("a live foreign claim refuses");
        assert_eq!(refused.code, "session_path_in_use");
        assert_eq!(refused.detail.unwrap()["owner"]["pid"], parent);
        assert_eq!(registry.size(), 0);
        foreign.release(&key);
        created(registry.admit_open(profile, false, 0.));
    }

    #[test]
    fn only_open_failed_appends_reason() {
        assert_eq!(
            RpcSessionRegistryError::new("open_failed", Some("bad"), None).to_string(),
            "open_failed: bad"
        );
        assert_eq!(
            RpcSessionRegistryError::new("session_closing", Some("bad"), None).to_string(),
            "session_closing"
        );
    }

    /// senpi#3107 (`8b3fe7f506`): a second live open sharing a durable id across a different file —
    /// whether named explicitly or discovered via `admitted_session_id` on a path-only resume — is
    /// refused with `session_id_in_use`, while re-opening the same path still attaches.
    #[test]
    fn a_second_live_open_with_the_same_durable_id_or_admitted_id_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut registry = RpcSessionRegistry::default();
        let mut first = opening_profile(temp.path(), "first.jsonl");
        first.durable_session_id = Some("shared-durable-1".into());
        let handle =
            created(registry.admit_open_under_handle(first.clone(), false, 0., false, None, None));
        assert_eq!(
            registry
                .get(&handle)
                .and_then(|entry| entry.durable_session_id.as_deref()),
            Some("shared-durable-1")
        );

        // Explicit duplicate durable id on a different file is refused before reserving.
        let mut second_explicit = opening_profile(temp.path(), "second.jsonl");
        second_explicit.durable_session_id = Some("shared-durable-1".into());
        let err = registry
            .admit_open_under_handle(second_explicit, false, 0., false, None, None)
            .err()
            .expect("duplicate explicit durable id refused");
        assert_eq!(err.code, "session_id_in_use");
        assert_eq!(registry.size(), 1);

        // Path-only resume of a copied file whose header id collides is refused via admitted_session_id.
        let second_path_only = opening_profile(temp.path(), "copy.jsonl");
        let err = registry
            .admit_open_under_handle(
                second_path_only,
                false,
                0.,
                false,
                None,
                Some("shared-durable-1".into()),
            )
            .err()
            .expect("duplicate admitted durable id refused");
        assert_eq!(err.code, "session_id_in_use");
        assert_eq!(registry.size(), 1);

        // Same-path open with the same admitted_session_id still takes the attach/wait path.
        let mut same_path = opening_profile(temp.path(), "first.jsonl");
        same_path.durable_session_id = None;
        let admission = registry
            .admit_open_under_handle(
                same_path,
                false,
                0.,
                false,
                None,
                Some("shared-durable-1".into()),
            )
            .expect("same path waits/attaches");
        assert!(matches!(admission, OpenAdmission::Wait { .. }));
    }
}
