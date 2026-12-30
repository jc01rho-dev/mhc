use crate::omo_command::run_omo_status;
use idle_injection::{IdleInjection, IdleInjectionSource};
use maho_ext_api::*;
use maho_omo_start_work_continuation::agent_end_eligibility::read_agent_end_outcome;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use ulw_loop_core::paths::{UlwLoopScope, normalize_ulw_loop_session_id};
use ulw_loop_core::steering_directive::{Report, apply_prompt, scan};

pub const STEERING_REMINDER: &str = "<omo-senpi-ulw-loop>\nAn active ulw-loop run is present in this working directory.\nBefore continuing, inspect `mhc ulw-loop status --json` and use the existing .omo/ulw-loop ledger as the source of truth.\nContinue the current ulw-loop story with evidence-bound execution; do not start unrelated work until the active run is complete or checkpointed.\n</omo-senpi-ulw-loop>";
pub const CONTINUATION_PROMPT: &str = "Continue the active ulw-loop run.\nRun `mhc ulw-loop status --json` in this session cwd, inspect the active incomplete goals, and keep working until the run is complete or safely checkpointed.";
pub const ULW_CONTINUATION_INJECTION_KEY: &str = "omo-senpi-ulw-loop-continuation";
pub const ULW_CONTINUATION_CUSTOM_TYPE: &str = "omo-senpi:ulw-continuation";

#[derive(Default)]
struct SessionState {
    consecutive: usize,
    idle_turns: usize,
    previous_status: Option<String>,
    previous_fingerprint: Option<u64>,
    turn_had_successful_edit: bool,
}

#[derive(Default)]
struct State {
    sessions: HashMap<String, SessionState>,
    /// Bumped whenever the run a continuation would answer is no longer the current one: user
    /// input, an aborted agent_end, a session switch or a shutdown (omo#17512).
    epoch: u64,
}

#[derive(Clone, Default)]
struct MtimeCacheEntry {
    mtimes: (Option<SystemTime>, Option<SystemTime>),
    active: bool,
}

async fn compute_worktree_fingerprint(cwd: &std::path::Path) -> Option<u64> {
    use std::hash::Hasher;
    let status_out = tokio::process::Command::new("git")
        .args(["status", "--porcelain=v1", "-z"])
        .current_dir(cwd)
        .output()
        .await
        .ok()?;
    if !status_out.status.success() {
        return None;
    }
    let diff_out = tokio::process::Command::new("git")
        .args(["diff", "--stat"])
        .current_dir(cwd)
        .output()
        .await
        .ok()?;
    if !diff_out.status.success() {
        return None;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(&status_out.stdout);
    hasher.write(&diff_out.stdout);
    Some(hasher.finish())
}

pub type StatusResult = crate::omo_command::CommandResult;
pub type StatusFuture = std::pin::Pin<Box<dyn std::future::Future<Output = StatusResult> + Send>>;
pub type StatusReader = Arc<dyn Fn(std::path::PathBuf) -> StatusFuture + Send + Sync>;
struct PendingRun {
    payload: serde_json::Value,
    status: (String, bool),
    epoch: u64,
}

#[derive(Default)]
pub struct UlwLoopComponent {
    pub read_status: Option<StatusReader>,
    pub logger: Option<Arc<dyn ComponentLogger>>,
    /// The environment the session-start evidence retention reads its config and home directory
    /// from; `None` reads the process environment (upstream `loadSenpiOmoConfig({ cwd }).config`).
    pub evidence_env: Option<omo_config_core::OmoConfigEnv>,
}

fn log_info(logger: &Option<Arc<dyn ComponentLogger>>, message: &str, details: Option<JsonValue>) {
    if let Some(logger) = logger {
        logger.info(message, details.as_ref());
    }
}

fn log_warn(logger: &Option<Arc<dyn ComponentLogger>>, message: &str, details: Option<JsonValue>) {
    if let Some(logger) = logger {
        logger.warn(message, details.as_ref());
    }
}

const DIRECTIVE_LINE_LIMIT: usize = 120;

fn shorten_directive(text: &str) -> String {
    if text.chars().count() <= DIRECTIVE_LINE_LIMIT {
        return text.to_owned();
    }
    let head: String = text.chars().take(DIRECTIVE_LINE_LIMIT).collect();
    format!("{head}…")
}

fn directive_block(lines: &[String]) -> String {
    format!(
        "<omo-senpi-ulw-loop>\nSteering directives in this message, as applied to this session's ulw-loop plan (`mhc ulw-loop status --json` shows the plan now):\n{}\n</omo-senpi-ulw-loop>",
        lines.join("\n")
    )
}

fn directive_note(reports: &[Report]) -> String {
    let lines: Vec<String> = reports
        .iter()
        .map(|report| {
            let text = shorten_directive(&report.directive_text);
            match (report.accepted, report.deduped) {
                (true, true) => format!("- {text}: already applied earlier; nothing changed."),
                (true, false) => format!("- {text}: applied."),
                (false, _) => format!(
                    "- {text}: not applied ({}).",
                    report.rejected_reasons.join("; ")
                ),
            }
        })
        .collect();
    directive_block(&lines)
}

fn directive_failure_note(reason: &str) -> String {
    directive_block(&[format!(
        "- none of them were applied: {reason}. The plan is unchanged."
    )])
}

fn apply_directives(
    cwd: &std::path::Path,
    session: &str,
    text: &str,
) -> (Option<String>, Option<String>) {
    let Some(sid) = normalize_ulw_loop_session_id(Some(session)) else {
        let found = scan(text);
        if found.directives.is_empty() && found.malformed.is_empty() {
            return (None, None);
        }
        let reason = "this session has no id a ulw-loop plan can belong to";
        return (
            Some(directive_failure_note(reason)),
            Some(format!(
                "ulw-loop: steering directives were not applied: {reason}"
            )),
        );
    };
    match apply_prompt(cwd, Some(&UlwLoopScope::new(sid)), text) {
        Ok(reports) if reports.is_empty() => (None, None),
        Ok(reports) => (Some(directive_note(&reports)), None),
        Err(error) => (
            Some(directive_failure_note(&format!(
                "{} ({})",
                error.message, error.code
            ))),
            Some(format!(
                "ulw-loop: steering directives for session {session} were not applied: {error}"
            )),
        ),
    }
}

fn plan_continuation_disabled(runtime: &ExtensionRuntime) -> bool {
    [
        "ulw-execute-continuation-disabled",
        "omo-senpi-ulw-execute-continuation-disabled",
        "omo-senpi-start-work-continuation-disabled",
    ]
    .iter()
    .any(|flag| runtime.get_flag(flag) == Some(FlagValue::Boolean(true)))
}

async fn status(
    cwd: &std::path::Path,
    session_id: &str,
    reader: Option<&StatusReader>,
    logger: &Option<Arc<dyn ComponentLogger>>,
    tracker: &Mutex<crate::run_completion::RunCompletionTracker>,
    lifecycle: &LazyLifecycleApi,
) -> Option<(String, bool)> {
    if session_id.is_empty() {
        return Some((String::new(), false));
    }
    let result = if let Some(read) = reader {
        read(cwd.into()).await
    } else {
        run_omo_status(cwd, Some(session_id)).await
    };
    if result.code != 0 {
        if serde_json::from_str::<JsonValue>(&result.stdout)
            .ok()
            .is_some_and(|value| value["error"]["code"] == "ULW_LOOP_PLAN_MISSING")
        {
            tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .observe(None);
        }
        log_warn(
            logger,
            "omo-senpi ulw-loop status ignored",
            Some(serde_json::json!({"reason":"non-zero-exit","code":result.code})),
        );
        // Pin `index.ts:174-177`: a non-zero exit is an inactive status, not an absent one; only a
        // spawn failure yields `null`, and the in-process native reader has no spawn step.
        return Some((result.stdout, false));
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&result.stdout) else {
        log_warn(
            logger,
            "omo-senpi ulw-loop status ignored",
            Some(serde_json::json!({"reason":"malformed-json"})),
        );
        return Some((result.stdout, false));
    };
    if let Some(plan) = crate::run_completion::plan_snapshot(&value) {
        let run = tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .observe(Some(plan));
        if let Some(run) = run
            && let Err(error) = lifecycle.mark_run_completed(&run)
        {
            log_warn(
                logger,
                "omo-senpi ulw-loop run completion failed",
                Some(serde_json::json!({"runId":run,"error":error.message})),
            );
        }
    }
    Some((result.stdout, status_has_active_incomplete_run(&value)))
}

impl Extension for UlwLoopComponent {
    fn register(&self, api: &mut ExtensionApi) {
        let completion = Arc::new(Mutex::new(
            crate::run_completion::RunCompletionTracker::default(),
        ));
        let lifecycle = Arc::new(api.lifecycle());
        let state = Arc::new(Mutex::new(State::default()));
        let mtime_cache = Arc::new(Mutex::new(HashMap::<String, MtimeCacheEntry>::new()));
        let footer = Arc::new(Mutex::new(crate::footer_status::FooterStatus::default()));
        let reader = self.read_status.clone();
        let logger = self.logger.clone();
        let pending_run = Arc::new(Mutex::new(None::<PendingRun>));

        let start_footer = Arc::clone(&footer);
        let start_reader = reader.clone();
        let start_logger = logger.clone();
        let start_completion = Arc::clone(&completion);
        let start_lifecycle = lifecycle.clone();
        let start_mtime_cache = Arc::clone(&mtime_cache);
        let start_evidence_env = self.evidence_env.clone();

        api.on(
            EventKind::SessionStart,
            Arc::new(move |event, ctx| {
                let sizes_only = matches!(
                    event,
                    ExtensionEvent::SessionStart(SessionStartEvent {
                        sizes_only: true,
                        ..
                    })
                );
                let footer = Arc::clone(&start_footer);
                let reader = start_reader.clone();
                let logger = start_logger.clone();
                let completion = Arc::clone(&start_completion);
                let lifecycle = start_lifecycle.clone();
                let mtime_cache = Arc::clone(&start_mtime_cache);
                let evidence_env = start_evidence_env.clone();
                Box::pin(async move {
                    let resolved_logger = ctx.logger.clone().or(logger);
                    if !sizes_only {
                        let retention_cwd = ctx.cwd.clone();
                        let retention_logger = resolved_logger.clone();
                        let retention_env = evidence_env;
                        // Upstream `deferUntilAfterFirstPaint`: once the host's deferred tick fires, offload the
                        // synchronous walk/delete to Tokio's blocking pool so it never stalls the UI or async workers.
                        let run_retention = move || {
                            let env = retention_env.unwrap_or_else(omo_config_core::process_env);
                            crate::evidence_retention::sweep_session_evidence(
                                &retention_cwd,
                                &env,
                                SystemTime::now(),
                                retention_logger.as_deref(),
                            );
                        };
                        let runtime = tokio::runtime::Handle::try_current().ok();
                        match ctx.defer_macrotask.clone() {
                            Some(defer) => defer(Box::new(move || {
                                if let Some(handle) =
                                    runtime.or_else(|| tokio::runtime::Handle::try_current().ok())
                                {
                                    drop(handle.spawn_blocking(run_retention));
                                } else {
                                    run_retention();
                                }
                            })),
                            None => {
                                if let Some(handle) = runtime {
                                    let _ = handle.spawn_blocking(run_retention).await;
                                } else {
                                    run_retention();
                                }
                            }
                        }
                    }
                    let active = status(
                        &ctx.cwd,
                        ctx.session_manager.session_id(),
                        reader.as_ref(),
                        &resolved_logger,
                        &completion,
                        lifecycle.as_ref(),
                    )
                    .await
                    .is_some_and(|(_, active)| active);

                    let session_id = ctx.session_manager.session_id();
                    let loop_dir = ctx.cwd.join(".omo/ulw-loop").join(session_id);
                    let goals_mtime = std::fs::metadata(loop_dir.join("goals.json"))
                        .and_then(|m| m.modified())
                        .ok();
                    let revisions_mtime = std::fs::metadata(loop_dir.join("revisions"))
                        .and_then(|m| m.modified())
                        .ok();
                    {
                        let mut cache = mtime_cache
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        cache.insert(
                            session_id.to_string(),
                            MtimeCacheEntry {
                                mtimes: (goals_mtime, revisions_mtime),
                                active,
                            },
                        );
                    }

                    crate::footer_status::sync_shared(&footer, ctx, active);
                    Ok(EventResult::None)
                })
            }),
        );

        let tool_footer = Arc::clone(&footer);
        let tool_reader = reader.clone();
        let tool_logger = logger.clone();
        let tool_completion = Arc::clone(&completion);
        let tool_lifecycle = lifecycle.clone();
        let tool_mtime_cache = Arc::clone(&mtime_cache);
        let tool_state = Arc::clone(&state);

        api.on(
            EventKind::ToolResult,
            Arc::new(move |event, ctx| {
                let footer = Arc::clone(&tool_footer);
                let reader = tool_reader.clone();
                let logger = tool_logger.clone();
                let completion = Arc::clone(&tool_completion);
                let lifecycle = tool_lifecycle.clone();
                let mtime_cache = Arc::clone(&tool_mtime_cache);
                let state = Arc::clone(&tool_state);
                Box::pin(async move {
                    let ExtensionEvent::ToolResult(e) = event else {
                        return Ok(EventResult::None);
                    };

                    // Track successful edit|write|apply_patch result for progress
                    if matches!(e.tool_name.as_str(), "edit" | "write" | "apply_patch")
                        && !e.is_error
                    {
                        let mut guard = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard
                            .sessions
                            .entry(ctx.session_manager.session_id().to_string())
                            .or_default()
                            .turn_had_successful_edit = true;
                    }

                    if !matches!(
                        e.tool_name.as_str(),
                        "create_goal" | "update_goal" | "bash" | "interactive_bash" | "eval"
                    ) {
                        return Ok(EventResult::None);
                    }

                    // (b) stat .omo/ulw-loop/<session>/goals.json and revisions/ dir mtime;
                    // if neither exists return early;
                    // if both mtimes equal the last observed pair reuse the cached status.
                    let session_id = ctx.session_manager.session_id();
                    let loop_dir = ctx.cwd.join(".omo/ulw-loop").join(session_id);
                    let goals_mtime = std::fs::metadata(loop_dir.join("goals.json"))
                        .and_then(|m| m.modified())
                        .ok();
                    let revisions_mtime = std::fs::metadata(loop_dir.join("revisions"))
                        .and_then(|m| m.modified())
                        .ok();

                    if goals_mtime.is_none() && revisions_mtime.is_none() {
                        return Ok(EventResult::None);
                    }

                    let current_pair = (goals_mtime, revisions_mtime);
                    {
                        let cache = mtime_cache
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(entry) = cache.get(session_id)
                            && entry.mtimes == current_pair
                        {
                            crate::footer_status::sync_shared(&footer, ctx, entry.active);
                            return Ok(EventResult::None);
                        }
                    }

                    let active = status(
                        &ctx.cwd,
                        session_id,
                        reader.as_ref(),
                        &ctx.logger.clone().or(logger),
                        &completion,
                        lifecycle.as_ref(),
                    )
                    .await
                    .is_some_and(|(_, active)| active);

                    {
                        let mut cache = mtime_cache
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        cache.insert(
                            session_id.to_string(),
                            MtimeCacheEntry {
                                mtimes: current_pair,
                                active,
                            },
                        );
                    }

                    crate::footer_status::sync_shared(&footer, ctx, active);
                    Ok(EventResult::None)
                })
            }),
        );

        for kind in [EventKind::SessionBeforeSwitch, EventKind::SessionShutdown] {
            let footer = Arc::clone(&footer);
            let shutdown_state = Arc::clone(&state);
            let shutdown_mtime_cache = Arc::clone(&mtime_cache);
            let shutdown_pending = Arc::clone(&pending_run);
            api.on(
                kind,
                Arc::new(move |_, ctx| {
                    let footer = Arc::clone(&footer);
                    let state = Arc::clone(&shutdown_state);
                    let mtime_cache = Arc::clone(&shutdown_mtime_cache);
                    let pending_run = Arc::clone(&shutdown_pending);
                    Box::pin(async move {
                        let session_id = ctx.session_manager.session_id().to_owned();
                        {
                            let mut guard = state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.sessions.remove(&session_id);
                            guard.epoch = guard.epoch.wrapping_add(1);
                        }
                        mtime_cache
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&session_id);
                        *pending_run
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                        footer
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .dispose();
                        Ok(EventResult::None)
                    })
                }),
            );
        }

        let input_state = Arc::clone(&state);
        let input_footer = Arc::clone(&footer);
        let input_reader = reader.clone();
        let input_logger = logger.clone();
        let input_mtime_cache = Arc::clone(&mtime_cache);

        let input_completion = Arc::clone(&completion);
        let input_lifecycle = lifecycle.clone();
        api.on(
            EventKind::Input,
            Arc::new(move |event, ctx| {
                let state = Arc::clone(&input_state);
                let footer = Arc::clone(&input_footer);
                let reader = input_reader.clone();
                let logger = input_logger.clone();
                let completion = Arc::clone(&input_completion);
                let lifecycle = input_lifecycle.clone();
                let mtime_cache = Arc::clone(&input_mtime_cache);
                Box::pin(async move {
                    let ExtensionEvent::Input(input) = event else {
                        return Ok(EventResult::None);
                    };
                    if input.source == InputSource::Extension {
                        return Ok(EventResult::Input(InputEventResult::Continue));
                    }
                    let directive_session = ctx.session_manager.session_id().to_owned();
                    let directive_cwd = ctx.cwd.clone();
                    let directive_text = input.text.clone();
                    let directive_session_for_log = directive_session.clone();
                    let applied = tokio::task::spawn_blocking(move || {
                        apply_directives(&directive_cwd, &directive_session, &directive_text)
                    })
                    .await;
                    let (steering_note, warning) = match applied {
                        Ok(result) => result,
                        Err(error) => (
                            None,
                            Some(format!(
                                "ulw-loop: reading the prompt of session {directive_session_for_log} failed: {error}"
                            )),
                        ),
                    };
                    if let Some(warning) = warning {
                        let warning_logger = ctx.logger.clone().or(logger.clone());
                        log_warn(&warning_logger, &warning, None);
                    }
                    {
                        let mut guard = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let epoch = guard.epoch.wrapping_add(1);
                        *guard = State::default();
                        guard.epoch = epoch;
                    }
                    mtime_cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                    if input.streaming_behavior.is_some() {
                        let active = status(
                            &ctx.cwd,
                            ctx.session_manager.session_id(),
                            reader.as_ref(),
                            &ctx.logger.clone().or(logger),
                            &completion,
                            lifecycle.as_ref(),
                        )
                        .await
                        .is_some_and(|(_, active)| active);
                        crate::footer_status::sync_shared(&footer, ctx, active);
                        if active {
                            return Ok(EventResult::Input(InputEventResult::Transform {
                                text: format!("{}{}\n\n{STEERING_REMINDER}", input.text, steering_note.as_ref().map(|note| format!("\n\n{note}")).unwrap_or_default()),
                                images: input.images.clone(),
                            }));
                        }
                    }
                    if let Some(note) = steering_note {
                        return Ok(EventResult::Input(InputEventResult::Transform {
                            text: format!("{}\n\n{note}", input.text),
                            images: input.images.clone(),
                        }));
                    }
                    Ok(EventResult::Input(InputEventResult::Continue))
                })
            }),
        );

        let settled_state = Arc::clone(&state);
        let settled_pending = Arc::clone(&pending_run);
        let settled_runtime = api.runtime.clone();
        let settled_logger = logger.clone();

        let agent_end_completion = Arc::clone(&completion);
        let agent_end_lifecycle = lifecycle.clone();
        let agent_end_state = Arc::clone(&state);
        let agent_end_footer = Arc::clone(&footer);
        let agent_end_reader = reader.clone();
        let agent_end_logger = logger.clone();
        let agent_end_pending = Arc::clone(&pending_run);
        let agent_end_mtime_cache = Arc::clone(&mtime_cache);
        let agent_end_runtime = api.runtime.clone();

        api.on(EventKind::AgentEnd, Arc::new(move |event, ctx| {
            let completion = Arc::clone(&agent_end_completion);
            let lifecycle = agent_end_lifecycle.clone();
            let state = Arc::clone(&agent_end_state);
            let footer = Arc::clone(&agent_end_footer);
            let reader = agent_end_reader.clone();
            let logger = ctx.logger.clone().or(agent_end_logger.clone());
            let pending_run = Arc::clone(&agent_end_pending);
            let mtime_cache = Arc::clone(&agent_end_mtime_cache);
            let runtime = agent_end_runtime.clone();
            Box::pin(async move {
                let aborted = matches!(
                    event,
                    ExtensionEvent::AgentEnd {
                        aborted: Some(true),
                        ..
                    }
                );
                *pending_run.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                // An aborted run ends the turn it belongs to: the epoch it was started under is
                // bumped here, so this run reads as stale below and no continuation is decided.
                let epoch = {
                    let mut guard = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let captured = guard.epoch;
                    if aborted {
                        guard.epoch = captured.wrapping_add(1);
                    }
                    captured
                };
                {
                    let guard = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let session_id = ctx.session_manager.session_id();
                    if let Some(session) = guard.sessions.get(session_id)
                        && session.consecutive >= 8
                    {
                        let count = session.consecutive;
                        drop(guard);
                        log_info(&ctx.logger, "omo-senpi ulw-loop continuation skipped", Some(serde_json::json!({"reason":"continuation-cap-reached","count":count})));
                        return Ok(EventResult::None);
                    }
                }
                if !plan_continuation_disabled(&runtime)
                    && !ctx.session_manager.session_id().is_empty()
                    && maho_omo_start_work_continuation::boulder_eligibility::find_continuable_boulder_work(&ctx.cwd, ctx.session_manager.session_id())
                        .map_err(|e| ExtensionFailure::new(e.to_string()))?
                        .is_some()
                {
                    log_info(&ctx.logger, "omo-senpi ulw-loop continuation skipped", Some(serde_json::json!({"reason":"boulder-continuation-active"})));
                    return Ok(EventResult::None);
                }
                let result = status(&ctx.cwd, ctx.session_manager.session_id(), reader.as_ref(), &logger, &completion, lifecycle.as_ref()).await;
                let Some((raw, active)) = result else {
                    crate::footer_status::sync_shared(&footer, ctx, false);
                    return Ok(EventResult::None);
                };
                crate::footer_status::sync_shared(&footer, ctx, active);

                let session_id = ctx.session_manager.session_id();
                let loop_dir = ctx.cwd.join(".omo/ulw-loop").join(session_id);
                let goals_mtime = std::fs::metadata(loop_dir.join("goals.json")).and_then(|m| m.modified()).ok();
                let revisions_mtime = std::fs::metadata(loop_dir.join("revisions")).and_then(|m| m.modified()).ok();
                {
                    let mut cache = mtime_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    cache.insert(session_id.to_string(), MtimeCacheEntry {
                        mtimes: (goals_mtime, revisions_mtime),
                        active,
                    });
                }

                let payload = if let ExtensionEvent::AgentEnd { messages, aborted, will_retry, .. } = event {
                    // `read_agent_end_outcome` only reads the last assistant message and what follows it.
                    let tail = messages.iter().rposition(|message| message.role() == "assistant").map_or(&[][..], |index| &messages[index..]);
                    serde_json::json!({"messages":tail,"aborted":aborted,"willRetry":will_retry})
                } else { serde_json::Value::Null };
                // The status is read without holding the state lock. An input, an abort or a
                // session switch landing in that window makes this run stale: its continuation is
                // discarded instead of being injected over the newer turn.
                if state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .epoch
                    != epoch
                {
                    log_info(
                        &logger,
                        "omo-senpi ulw-loop continuation skipped",
                        Some(serde_json::json!({
                            "reason": if aborted { "aborted" } else { "stale-epoch" }
                        })),
                    );
                    return Ok(EventResult::None);
                }
                *pending_run.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PendingRun { payload, status: (raw, active), epoch });
                Ok(EventResult::None)
            })
        }));

        api.on(
            EventKind::AgentSettled,
            Arc::new(move |_, ctx| {
                let state = Arc::clone(&settled_state);
                let pending_run = Arc::clone(&settled_pending);
                let runtime = settled_runtime.clone();
                let logger = ctx.logger.clone().or(settled_logger.clone());
                Box::pin(async move {
                    let Some(run) = pending_run
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    else {
                        return Ok(EventResult::None);
                    };
                    if state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .epoch
                        != run.epoch
                    {
                        log_info(
                            &logger,
                            "omo-senpi ulw-loop continuation skipped",
                            Some(serde_json::json!({"reason":"stale-epoch"})),
                        );
                        return Ok(EventResult::None);
                    }
                    let outcome = read_agent_end_outcome(&run.payload);
                    if outcome.blocked_by.is_some() {
                        log_info(
                            &ctx.logger,
                            "omo-senpi ulw-loop continuation skipped",
                            Some(serde_json::json!({"reason":"terminal-outcome"})),
                        );
                        return Ok(EventResult::None);
                    }
                    // Taken before the state lock so no guard is held across the await.
                    let current_fingerprint = if run.status.1 {
                        compute_worktree_fingerprint(&ctx.cwd).await
                    } else {
                        None
                    };
                    let session_id = ctx.session_manager.session_id().to_string();
                    // Kept outside the guard binding below, which shadows the shared state.
                    let epoch_state = Arc::clone(&state);
                    let mut state = state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let session = state.sessions.entry(session_id).or_default();
                    if !run.status.1 {
                        session.previous_status = None;
                        session.idle_turns = 0;
                        drop(state);
                        log_info(
                            &ctx.logger,
                            "omo-senpi ulw-loop continuation skipped",
                            Some(serde_json::json!({"reason":"inactive"})),
                        );
                        return Ok(EventResult::None);
                    }

                    // SAFETY-DIVERGENCE(packages/omo-senpi/components/ulw-loop/index.ts): upstream stops after 1 turn with unchanged status; mhc allows progress via file edits or worktree fingerprint changes and requires 2 idle turns before stopping.
                    let status_changed = session.previous_status.as_ref() != Some(&run.status.0);
                    let edit_succeeded = session.turn_had_successful_edit;
                    let fingerprint_changed = current_fingerprint.is_some()
                        && session.previous_fingerprint.is_some()
                        && current_fingerprint != session.previous_fingerprint;

                    let progress = status_changed || edit_succeeded || fingerprint_changed;

                    session.turn_had_successful_edit = false;
                    session.previous_status = Some(run.status.0);
                    if current_fingerprint.is_some() {
                        session.previous_fingerprint = current_fingerprint;
                    }

                    if progress {
                        session.idle_turns = 0;
                    } else {
                        session.idle_turns += 1;
                    }

                    if session.idle_turns >= 2 {
                        drop(state);
                        log_info(
                            &ctx.logger,
                            "omo-senpi ulw-loop continuation skipped",
                            Some(serde_json::json!({"reason":"stale-status"})),
                        );
                        return Ok(EventResult::None);
                    }

                    session.consecutive += 1;
                    drop(state);

                    // The decision is made, but an input that arrives before the continuation leaves
                    // still makes it stale, so the epoch is checked once more right before sending.
                    if epoch_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .epoch
                        != run.epoch
                    {
                        log_info(
                            &logger,
                            "omo-senpi ulw-loop continuation skipped",
                            Some(serde_json::json!({"reason":"stale-epoch"})),
                        );
                        return Ok(EventResult::None);
                    }

                    if let Some(coordinator) = idle_injection::from_slot(&ctx.idle_coordinator) {
                        // A retired coordinator refuses the injection and the caller still owns it:
                        // dropping that answer would end the loop's turn with no continuation queued
                        // and nothing recorded. Fall back to the direct send below and say so.
                        // An ACCEPTED continuation that fails later (the coordinator retires while it
                        // is still queued) is recorded through `on_delivery_failed`: a log line is
                        // unobservable here because every ulw-loop test builds this component with
                        // `logger: None`, while `maho_ext_api::diagnostic` writes to stderr always.
                        let failed_session = ctx.session_manager.session_id().to_owned();
                        let injection = IdleInjection {
                            key: ULW_CONTINUATION_INJECTION_KEY.into(),
                            source: IdleInjectionSource::UlwContinuation,
                            custom_type: Some(ULW_CONTINUATION_CUSTOM_TYPE.into()),
                            content: CONTINUATION_PROMPT.into(),
                            display: Some(false),
                            details: None,
                            passive: Some(false),
                            on_flushed: None,
                            on_delivery_failed: Some(Arc::new(move |error| {
                                diagnostic(&format!(
                                    "omo-senpi ulw-loop continuation lost after enqueue: session={failed_session} error={error}"
                                ));
                            })),
                        };
                        let accepted = coordinator.enqueue(injection);
                        if accepted {
                            coordinator.schedule_flush();
                            return Ok(EventResult::None);
                        }
                        log_warn(
                            &ctx.logger,
                            "omo-senpi ulw-loop continuation injection refused; sending directly",
                            Some(serde_json::json!({"reason":"coordinator-retired"})),
                        );
                    }

                    let api = ExtensionApi::new(
                        LoadedExtension::new("ulw-loop", ctx.cwd.clone(), SourceInfo::default()),
                        ExtensionSessionProfile::default(),
                        EventBus::default(),
                        runtime,
                    );
                    api.send_message(
                        CustomMessage {
                            custom_type: ULW_CONTINUATION_CUSTOM_TYPE.into(),
                            content: vec![ToolContent::text(CONTINUATION_PROMPT)],
                            display: false,
                            details: None,
                        },
                        SendMessageOptions {
                            trigger_turn: true,
                            deliver_as: Some(DeliverAs::FollowUp),
                        },
                    )?;
                    Ok(EventResult::None)
                })
            }),
        );
    }
}

pub fn status_has_active_incomplete_run(value: &serde_json::Value) -> bool {
    if value["ok"] != true
        || !value["plan"].is_object()
        || value["plan"]["aggregateCompletion"]["status"] == "complete"
    {
        return false;
    }
    value["plan"]["goals"].as_array().is_some_and(|goals| {
        goals.iter().any(|goal| {
            if !goal.is_object()
                || matches!(
                    goal["steeringStatus"].as_str(),
                    Some("superseded" | "blocked")
                )
                || !matches!(goal["status"].as_str(), Some("pending" | "in_progress"))
            {
                return false;
            }
            goal["successCriteria"].as_array().is_none_or(|criteria| {
                criteria.is_empty() || criteria.iter().any(|c| c["status"] != "pass")
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEER: &str = "Please adjust.\nOMO_ULW_LOOP_STEER: {\"kind\":\"add_subgoal\",\"title\":\"Docs\",\"objective\":\"Do Docs\",\"evidence\":\"the user asked\",\"rationale\":\"more scope\",\"source\":\"agent\"}";

    #[test]
    fn directives_of_a_session_without_a_usable_id_are_reported_as_not_applied() {
        let dir = std::path::Path::new("/nonexistent/ulw-loop");
        assert_eq!(apply_directives(dir, "  ", "Please adjust."), (None, None));
        let (note, warning) = apply_directives(dir, "  ", STEER);
        assert!(note.is_some_and(|note| note.contains("The plan is unchanged.")));
        assert!(warning.is_some_and(|warning| warning.contains("were not applied")));
    }

    #[test]
    fn directives_that_cannot_reach_a_plan_are_reported_as_not_applied() {
        let dir = tempfile::tempdir().expect("dir");
        let (note, warning) = apply_directives(dir.path(), "session", STEER);
        assert!(note.is_some_and(|note| note.contains("The plan is unchanged.")));
        assert!(warning.is_some_and(|warning| warning.contains("for session session")));
    }

    #[test]
    fn each_continuation_flag_alone_turns_plan_continuation_off() {
        assert!(!plan_continuation_disabled(&ExtensionRuntime::default()));
        for flag in [
            "ulw-execute-continuation-disabled",
            "omo-senpi-ulw-execute-continuation-disabled",
            "omo-senpi-start-work-continuation-disabled",
        ] {
            let runtime = ExtensionRuntime::default();
            runtime.set_flag(flag, FlagValue::Boolean(false));
            assert!(!plan_continuation_disabled(&runtime), "{flag}");
            runtime.set_flag(flag, FlagValue::Boolean(true));
            assert!(plan_continuation_disabled(&runtime), "{flag}");
        }
    }
}
