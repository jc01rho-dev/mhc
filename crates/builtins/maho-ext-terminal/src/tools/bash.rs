use super::context::{
    TerminalToolResult, empty_output_placeholder, error_result, noticed_result, text_result,
};
use super::kill_bash::{pid_text, programs_may_remain_text};
use super::spawn::describe_exit;
use crate::manager::{ProgramsMayRemain, TerminalManager};
use crate::output_format::format_terminal_tool_output;
use crate::runtime_session::TerminalRuntimeSession;
use crate::settings::ShellPolicy;
use crate::shared::FOREGROUND_ENV_OVERRIDES;
use maho_pty::PtyExit;
use maho_tools::definition::ToolCall;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
pub fn pty_bash_schema() -> Value {
    json!({"type":"object","properties":{"command":{"type":"string","description":"Shell command to execute in a PTY-backed session."},"timeout":{"type":"number","description":"Process kill deadline in seconds (default 1800). Foreground blocking stops at the ~60s window: a command still running then auto-detaches to a live background session instead of being killed. Ignored for run_in_background sessions (they live until exit or kill_bash)."},"description":{"type":"string","description":"Short human-readable label for this command."},"run_in_background":{"type":"boolean","description":"Run as a persistent background session: returns a bash_id immediately (read with bash_output, steer with bash_input, stop with kill_bash). A plain & job dies with the call's PTY hangup (native backend), and nohup at best leaves an untracked orphan (no bash_id, no log) that the call's timeout still group-kills. This flag is the only reliable way a job outlives the call."},"cols":{"type":"number","description":"PTY width in columns (default 120)."},"rows":{"type":"number","description":"PTY height in rows (default 40)."}},"required":["command"]})
}
struct ForegroundSessionGuard {
    manager: Arc<Mutex<TerminalManager>>,
    id: String,
    armed: bool,
}
impl Drop for ForegroundSessionGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(runtime) = self
            .manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&self.id)
        {
            if let Err(error) = runtime.kill() {
                maho_ext_api::diagnostic(&format!("terminal foreground cleanup failed: {error}"));
            } else {
                runtime.settle_cancelled();
            }
        }
    }
}
async fn wait_exit(
    mut receiver: tokio::sync::watch::Receiver<Option<Result<PtyExit, String>>>,
) -> Result<PtyExit, String> {
    loop {
        if let Some(exit) = receiver.borrow_and_update().clone() {
            return exit;
        }
        receiver
            .changed()
            .await
            .map_err(|error| error.to_string())?;
    }
}
pub async fn execute_bash(
    manager: Arc<Mutex<TerminalManager>>,
    call: ToolCall<'_>,
) -> Result<TerminalToolResult, String> {
    execute_bash_with_window(
        manager,
        call,
        std::env::var("PI_BASH_FOREGROUND_SECONDS").ok().as_deref(),
    )
    .await
}
pub async fn execute_bash_with_window(
    manager: Arc<Mutex<TerminalManager>>,
    call: ToolCall<'_>,
    foreground_window: Option<&str>,
) -> Result<TerminalToolResult, String> {
    execute_configured_bash(
        manager,
        call,
        foreground_window,
        &crate::settings::TERMINAL_SETTINGS_DEFAULTS,
        &ShellPolicy::default(),
    )
    .await
}
pub async fn execute_configured_bash(
    manager: Arc<Mutex<TerminalManager>>,
    call: ToolCall<'_>,
    foreground_window: Option<&str>,
    settings: &crate::settings::ResolvedTerminalSettings,
    policy: &ShellPolicy,
) -> Result<TerminalToolResult, String> {
    execute_configured_bash_with_launch(manager, call, foreground_window, settings, policy, None)
        .await
}
/// bash.ts `sessionSpawnContext`: inherited session values a command must not see unless its own call's
/// context sets them.
pub const SESSION_SPAWN_DELETIONS: &[&str] =
    &["PI_SESSION_CWD", "PI_GOAL_STORE_FILE", "OMO_BROWSER_ENGINE"];
/// bash.ts `sessionSpawnContext` (senpi#8946): neither launch mode has a reader for an implicit pager, so an unset
/// `PAGER`/`GIT_PAGER` defaults to `cat` in the base environment. An explicit value, empty included, is kept, and the
/// session overrides still apply on top.
pub const UNSET_PAGER_DEFAULTS: &[(&str, &str)] = &[("PAGER", "cat"), ("GIT_PAGER", "cat")];
/// The `PI_*` variables a spawned command sees about its session (upstream `sessionEnvOverrides`): the session id,
/// cwd, goal store, session file, model, reasoning level and browser engine of the call's context.
pub fn session_env_overrides(
    context: Option<&dyn maho_tools::definition::ToolContext>,
) -> std::collections::BTreeMap<String, String> {
    let Some(context) = context else {
        return std::collections::BTreeMap::new();
    };
    let mut env = context.session_env().unwrap_or_default();
    env.insert(
        "PI_SESSION_ID".to_owned(),
        context.session_manager().session_id().to_owned(),
    );
    env.insert(
        "PI_SESSION_CWD".to_owned(),
        context.cwd().to_string_lossy().into_owned(),
    );
    if let Some(path) = context.goal_store_file() {
        env.insert(
            "PI_GOAL_STORE_FILE".to_owned(),
            path.to_string_lossy().into_owned(),
        );
    }
    if let Some(path) = context.session_manager().session_file() {
        env.insert(
            "PI_SESSION_FILE".to_owned(),
            path.to_string_lossy().into_owned(),
        );
    }
    if let Some(model) = context.model() {
        env.insert("PI_PROVIDER".to_owned(), model.provider.clone());
        env.insert("PI_MODEL".to_owned(), model.id.clone());
    }
    if let Some(level) = context.thinking_level()
        && let Ok(serde_json::Value::String(level)) = serde_json::to_value(level)
    {
        env.insert("PI_REASONING_LEVEL".to_owned(), level);
    }
    if let Some(engine) = context.browser_engine().filter(|engine| !engine.is_empty()) {
        env.insert("OMO_BROWSER_ENGINE".to_owned(), engine.to_owned());
    }
    env
}
/// setTimeout's 32-bit delay range (bash.ts `MAX_TIMEOUT_MS`).
const MAX_TIMEOUT_MS: f64 = 2_147_483_647.0;
/// bash.ts `scheduleDetachedSweep` deadline: the process deadline plus the kill grace, measured from
/// the spawn; none without a timeout or beyond the setTimeout range.
fn detached_sweep_delay(timeout_seconds: Option<f64>) -> Option<Duration> {
    let deadline_ms =
        (timeout_seconds? * 1000.0).trunc() + crate::shared::KILLED_SESSION_EXIT_GRACE_MS as f64;
    if !deadline_ms.is_finite() || deadline_ms > MAX_TIMEOUT_MS {
        return None;
    }
    Some(Duration::from_millis(deadline_ms.max(0.0) as u64))
}
/// bash.ts `scheduleDetachedSweep`: an auto-detached session keeps its process deadline; at
/// `deadline` a session that never settled is stopped so a later teardown cannot hang on it. The
/// sweep ends early when the session exits.
fn spawn_detached_sweep(
    manager: Arc<Mutex<TerminalManager>>,
    id: &str,
    runtime: &crate::runtime_session::TerminalRuntimeSession,
    deadline: tokio::time::Instant,
) {
    if runtime.exited().unwrap_or(true) {
        return;
    }
    let exit = runtime.subscribe_exit();
    let id = id.to_owned();
    tokio::spawn(async move {
        tokio::select! {
            _ = wait_exit(exit) => {}
            () = tokio::time::sleep_until(deadline) => {
                if let Err(error) = crate::manager::stop_shared(&manager, &id).await {
                    maho_ext_api::diagnostic(&format!("terminal detached sweep failed: {error}"));
                }
            }
        }
    });
}
/// `execute_configured_bash` with the tool child's launch (senpi#3566 todo 9): the command starts behind the
/// execution barrier, the cwd and environment are the ones the server built for the call, and the session is
/// registered under the id prefix of `ShellLaunch::shell` (`bash_c<generation>_N`, or `bwrap_c<generation>_N`
/// when sandboxed on Linux) whatever shim process the PTY starts.
pub async fn execute_configured_bash_with_launch(
    manager: Arc<Mutex<TerminalManager>>,
    call: ToolCall<'_>,
    foreground_window: Option<&str>,
    settings: &crate::settings::ResolvedTerminalSettings,
    policy: &ShellPolicy,
    launch: Option<&super::context::TerminalChildLaunch>,
) -> Result<TerminalToolResult, String> {
    let command = call
        .params
        .get("command")
        .and_then(Value::as_str)
        .ok_or("command must be a string")?;
    let background = call
        .params
        .get("run_in_background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !background && call.signal.is_aborted() {
        return Ok(error_result("Command aborted"));
    }
    let dimension = |key: &str, fallback: u16| {
        call.params
            .get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 1.0)
            .map_or(fallback, |value| value.trunc() as u16)
    };
    let super::spawn::ShellLaunch {
        mut options,
        shell: id_command,
        stdin,
    } = match launch {
        // spawn.ts: `env: { ...ctx.getEnv(), ...envOverrides }`.
        Some(launch) => super::spawn::command_options_with_env(
            command,
            Some(&launch.cwd),
            policy,
            launch.env.clone(),
            launch.non_utf8_env.clone(),
        ),
        None => super::spawn::command_options(
            command,
            call.context.map(maho_tools::definition::ToolContext::cwd),
            policy,
        ),
    }
    .map_err(|error| error.to_string())?;
    // spawn.ts (senpi#7120): a command attested to a session, or launched behind the tool child's barrier, starts
    // gated: the PTY runs the go-line shim until the session-spawn record is written and the barrier admits the launch.
    let gated = launch.is_some() || (call.context.is_some() && super::spawn::attesting_platform());
    let go_line = gated.then(|| super::spawn::gate_options(&mut options));
    let mut options = options.size(
        dimension("cols", settings.default_cols as u16),
        dimension("rows", settings.default_rows as u16),
    );
    // Both PTY launch paths: `options.env` holds the whole base environment (`get_shell_env()` or the launch's map),
    // so a pager absent from it is unset for the command.
    for (key, value) in UNSET_PAGER_DEFAULTS {
        // Windows environment names are case-insensitive, so a lower-case pager name is the same variable.
        let present = options.env.iter().any(|(name, _)| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case(key)
            } else {
                name.as_str() == *key
            }
        });
        if !present {
            options = options.env(*key, *value);
        }
    }
    if launch.is_none() {
        // bash.ts `sessionSpawnContext`: explicit deletions of the inherited session paths survive
        // backends that merge overrides with the host environment; the session overrides set them again.
        for key in SESSION_SPAWN_DELETIONS {
            options = options.env_remove(*key);
        }
    }
    if let Some(context) = call.context {
        options = options.cwd(context.cwd());
        for (key, value) in session_env_overrides(Some(context)) {
            options = options.env(key, value);
        }
    }
    if !background {
        for (key, value) in FOREGROUND_ENV_OVERRIDES {
            options = options.env(*key, *value);
        }
        if let Some(timeout) = call.params.get("timeout").and_then(Value::as_f64) {
            options = options
                .timeout(Duration::try_from_secs_f64(timeout).map_err(|error| error.to_string())?);
        }
    }
    let (id, exit, pid) = {
        let mut manager = manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = manager
            .create_gated(
                command,
                &id_command,
                options,
                settings.redact_secrets_in_output,
                go_line.as_deref(),
            )
            .map_err(|error| error.to_string())?;
        let runtime = manager.get(&id).ok_or("created terminal session missing")?;
        if go_line.is_none()
            && let Some(stdin) = &stdin
        {
            runtime
                .write(stdin.as_bytes())
                .map_err(|error| error.to_string())?;
        }
        (id, runtime.subscribe_exit(), runtime.pid())
    };
    // spawn.ts (senpi#6978): the command's pid is attested to the session it runs for, released on exit.
    let attestation = match (pid, call.context) {
        (Some(pid), Some(context)) => {
            maho_tools::session_spawn_attestation::attest_session_spawn_in_store(
                context.session_manager().session_id(),
                pid,
            )
        }
        _ => None,
    };
    if let Some(attestation) = attestation {
        let exited = exit.clone();
        tokio::spawn(async move {
            let _ = wait_exit(exited).await;
            attestation.release();
        });
    }
    let spawned_at = tokio::time::Instant::now();
    let mut cleanup = ForegroundSessionGuard {
        manager: manager.clone(),
        id: id.clone(),
        armed: !background,
    };
    if let Some(go_line) = &go_line {
        if let Some(launch) = launch {
            let admitted = launch
                .barrier
                .admit(super::context::TerminalLaunchSession {
                    pid,
                    exit: exit.clone(),
                })
                .await;
            if let Err(error) = admitted {
                // The command never ran: its gated shell and its registration go with the refusal.
                cleanup.armed = false;
                if let Err(stop) = crate::manager::stop_shared(&manager, &id).await {
                    maho_ext_api::diagnostic(&format!("terminal launch cleanup failed: {stop}"));
                }
                return Err(error);
            }
        }
        {
            let mut manager = manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let runtime = manager.get(&id).ok_or("terminal session missing")?;
            runtime
                .write(format!("{go_line}\n").as_bytes())
                .map_err(|error| error.to_string())?;
            if let Some(stdin) = &stdin {
                runtime
                    .write(stdin.as_bytes())
                    .map_err(|error| error.to_string())?;
            }
        }
    }
    if background {
        tokio::select! {_=wait_exit(exit)=>{},_=tokio::time::sleep(Duration::from_millis(250))=>{}}
        let mut manager = manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let early = format_terminal_tool_output(
            &manager
                .get(&id)
                .ok_or("terminal session missing")?
                .read_delta()
                .map_err(|error| error.to_string())?
                .text,
        )
        .text;
        let backend_note = if manager
            .get(&id)
            .ok_or("terminal session missing")?
            .backend()
            == "pipe-fallback"
        {
            "\n(native PTY unavailable \u{2014} running via pipe fallback; bash_input/bash_resize are limited.)"
        } else {
            ""
        };
        let mut result = text_result(format!(
            "Command running in background with ID: {id}{backend_note}{}",
            if early.is_empty() {
                String::new()
            } else {
                format!("\n\n{early}")
            }
        ));
        result.details = Some(
            json!({"bash_id":id,"background":true,"auto_detached":false})
                .as_object()
                .ok_or("background details missing")?
                .clone(),
        );
        return Ok(result);
    }
    let sleep_wait =
        super::sleep_wait::classify_sleep_wait(command).map_err(|error| error.to_string())?;
    let window = super::foreground_window::resolve_foreground_window_seconds(foreground_window);
    let window = if sleep_wait.is_some() {
        window.min(super::foreground_window::SLEEP_WAIT_WINDOW_SECONDS)
    } else {
        window
    };
    let detach_delay = if settings.timeout_action == crate::settings::TimeoutAction::Kill
        || call
            .params
            .get("timeout")
            .and_then(Value::as_f64)
            .is_some_and(|timeout| timeout <= window)
    {
        Duration::MAX
    } else {
        Duration::from_secs_f64(window)
    };
    let timeout_grace = call
        .params
        .get("timeout")
        .and_then(Value::as_f64)
        .filter(|timeout| timeout.is_finite() && *timeout >= 0.0)
        .map(|timeout| {
            Duration::from_secs_f64(timeout)
                + Duration::from_millis(crate::shared::KILLED_SESSION_EXIT_GRACE_MS)
        });
    // The stop is issued at the moment the abort or the timeout lands, while the command is still running
    // (senpi#7863): the process-table snapshot runs on a blocking thread off the manager lock so an async
    // worker and other terminal sessions never stall on `/proc` or `ps`.
    let stop_manager = manager.clone();
    let stop_id = id.clone();
    let kill_refused = Arc::new(AtomicBool::new(false));
    let refused = Arc::clone(&kill_refused);
    let tree_kill = move || {
        let stop_manager = stop_manager.clone();
        let stop_id = stop_id.clone();
        let refused = Arc::clone(&refused);
        async move {
            let probe = {
                let mut manager = stop_manager
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                manager
                    .get(&stop_id)
                    .map(|runtime| runtime.tree_kill_probe())
            };
            let Some((root_live, pid, has_earlier)) = probe else {
                return;
            };
            let (snapshot, table) = tokio::task::spawn_blocking(move || {
                crate::runtime_session::TerminalRuntimeSession::collect_tree_kill_snapshot(
                    root_live,
                    pid,
                    has_earlier,
                )
            })
            .await
            .unwrap_or((None, None));
            let mut manager = stop_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(runtime) = manager.get(&stop_id)
                && let Err(error) = runtime.kill_with_snapshot(root_live, snapshot, table)
            {
                refused.store(true, Ordering::SeqCst);
                maho_ext_api::diagnostic(&format!("terminal tree kill failed: {error}"));
            }
        }
    };
    let outcome = super::foreground_detach::foreground_outcome(
        exit,
        &call.signal,
        detach_delay,
        timeout_grace,
        tree_kill,
    );
    tokio::pin!(outcome);
    let mut updates = if call.on_update.is_some() {
        Some(
            manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&id)
                .ok_or("terminal session missing")?
                .subscribe_output()
                .map_err(|error| error.to_string())?
                .1,
        )
    } else {
        None
    };
    let started_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_secs_f64()
        * 1000.0;
    let activity = format!(
        "running {}",
        String::from_utf16_lossy(&command.encode_utf16().take(80).collect::<Vec<_>>())
    );
    let emit = || -> Result<(), String> {
        // Format only a line-aligned raw tail (doubling until it yields 2000 units or covers the whole
        // buffer): the last 2000 body units equal those of formatting the full retained output.
        let mut window = 64 * 1024usize;
        let body = loop {
            let (raw, whole) = manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&id)
                .ok_or("terminal session missing")?
                .tail_output(window)
                .map_err(|error| error.to_string())?;
            let body = format_terminal_tool_output(&raw).body;
            if whole || body.encode_utf16().count() >= 2000 {
                break body;
            }
            window = window.saturating_mul(2);
        };
        // Last 2000 UTF-16 units without materializing the whole body as UTF-16; a split surrogate pair
        // decodes to U+FFFD exactly as the lossy slice did.
        let (mut start, mut taken, mut split) = (body.len(), 0usize, false);
        for (index, character) in body.char_indices().rev() {
            let units = character.len_utf16();
            if taken + units > 2000 {
                split = taken < 2000;
                break;
            }
            taken += units;
            start = index;
        }
        let text = if split {
            format!("\u{fffd}{}", &body[start..])
        } else {
            body[start..].to_owned()
        };
        if let Some(update) = &call.on_update {
            update(maho_tools::definition::ToolResult {
                content: vec![maho_tools::definition::ToolContent::text(text)],
                details: Some(json!({"progress":{"activity":activity,"startedAt":started_at}})),
                structured_content: None,
                is_error: None,
            })
            .map_err(|error| error.to_string())?;
        }
        Ok(())
    };
    if let Some(update) = &call.on_update {
        update(maho_tools::definition::ToolResult {
            content: vec![],
            details: None,
            structured_content: None,
            is_error: None,
        })
        .map_err(|error| error.to_string())?;
    }
    let mut last_emission = None;
    let mut trailing = None;
    let settled = loop {
        tokio::select! {
            settled=&mut outcome=>break settled?,
            chunk=async {updates.as_mut().expect("enabled updates").recv().await},if updates.is_some()=>{
                if chunk.is_none() {updates=None;continue;}
                let now=tokio::time::Instant::now();
                if last_emission.is_none_or(|last|now-last>=Duration::from_millis(100)) {emit()?;last_emission=Some(now);trailing=None;}else {trailing=last_emission.map(|last|last+Duration::from_millis(100));}
            }
            _=async {tokio::time::sleep_until(trailing.expect("pending progress")).await},if trailing.is_some()=>{emit()?;last_emission=Some(tokio::time::Instant::now());trailing=None;}
        }
    };
    if trailing.is_some() {
        emit()?;
    }
    let (outcome, sweep, timed_out_grace) = match settled {
        super::foreground_detach::ForegroundOutcome::Exit(exit) => (Some(exit), false, false),
        super::foreground_detach::ForegroundOutcome::Aborted => (None, true, false),
        super::foreground_detach::ForegroundOutcome::TimedOut => (None, true, true),
        super::foreground_detach::ForegroundOutcome::Detached => (None, false, false),
    };
    cleanup.armed = false;
    let sweep_manager = manager.clone();
    // The tree kill already went out at the instant the abort or the timeout landed (see `tree_kill` above);
    // this sweep only settles the session as cancelled. Killing again here would be a second group signal with
    // no tree snapshot, because the command's shell is gone by now. A command that refused the kill still runs, so
    // its session stays live for `kill_bash`.
    if sweep
        && !kill_refused.load(Ordering::SeqCst)
        && let Some(runtime) = manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
    {
        runtime.settle_cancelled();
    }
    let mut manager = manager
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let runtime = manager.get(&id).ok_or("terminal session missing")?;
    let formatted =
        format_terminal_tool_output(&runtime.full_output().map_err(|error| error.to_string())?);
    // senpi#9454: a command stopped by an abort or a timeout says when its programs may still be running.
    let programs_warning = runtime.programs_may_remain().map(|reason| {
        crate::tools::kill_bash::programs_may_remain_text(
            &crate::manager::ProgramsMayRemain {
                id: id.clone(),
                pid: runtime.pid(),
                command: runtime.command.clone(),
                reason,
            },
            "was ended",
        )
    });
    if call.signal.is_aborted() {
        let aborted = format!(
            "{}Command aborted",
            if formatted.text.is_empty() {
                String::new()
            } else {
                format!("{}\n\n", formatted.text)
            }
        );
        return Ok(match programs_warning {
            Some(warning) => {
                let mut result = error_result(format!("{aborted}\n\n{warning}"));
                result.details = json!({
                    "bash_id": id,
                    "aborted_programs_may_remain": warning
                })
                .as_object()
                .cloned();
                result
            }
            None => error_result(aborted),
        });
    }
    // `${output ? `${output}\n\n` : ""}`: an empty output adds no leading blank lines.
    let output_prefix = if formatted.text.is_empty() {
        String::new()
    } else {
        format!("{}\n\n", formatted.text)
    };
    let timed_out_after = || {
        let mut timed_out = format!(
            "{output_prefix}Command timed out after {} seconds",
            call.params.get("timeout").unwrap_or(&Value::Null)
        );
        // senpi#9454: a stop doubt is reported on a timeout too; the Windows pipe fallback adds the
        // shell it was still stopping (senpi#9691) instead of repeating that same doubt.
        if let Some(programs) = timed_out_programs(runtime) {
            timed_out.push_str("\n\n");
            timed_out.push_str(&programs);
        } else if let Some(warning) = &programs_warning {
            timed_out.push_str("\n\n");
            timed_out.push_str(warning);
        }
        error_result(timed_out)
    };
    if timed_out_grace {
        return Ok(timed_out_after());
    }
    if let Some(exit) = outcome {
        if exit.timed_out {
            return Ok(timed_out_after());
        }
        let duration_ms = spawned_at.elapsed().as_millis();
        if let Some(code) = exit.exit_code
            && code != 0
        {
            let mut result =
                error_result(format!("{output_prefix}Command exited with code {code}"));
            result.details = json!({"durationMs":duration_ms}).as_object().cloned();
            return Ok(result);
        }
        // senpi#7209: a silent success carries the model-only placeholder, not output, so a programmatic
        // caller sees empty text while the model still receives `(no output)`.
        let mut result = if formatted.text.is_empty() {
            TerminalToolResult {
                content: vec![empty_output_placeholder()],
                details: None,
                is_error: None,
            }
        } else {
            noticed_result(&formatted.text, &[formatted.marker.as_deref()])
        };
        result.details = Some(
            json!({"status":describe_exit(Some(&exit)), "durationMs":duration_ms})
                .as_object()
                .ok_or("exit details missing")?
                .clone(),
        );
        return Ok(result);
    }
    if let Some(delay) = detached_sweep_delay(call.params.get("timeout").and_then(Value::as_f64)) {
        spawn_detached_sweep(sweep_manager, &id, runtime, spawned_at + delay);
    }
    let delta = runtime.read_delta().map_err(|error| error.to_string())?;
    let partial = format_terminal_tool_output(&delta.text).text;
    let timeout_note = call
        .params
        .get("timeout")
        .and_then(Value::as_f64)
        .filter(|timeout| timeout.is_finite())
        .map_or_else(
            || "not killed; it will run until exit or kill_bash".to_owned(),
            |timeout| format!("not killed; the original {timeout}s timeout still applies"),
        );
    let guidance = if let Some(wait) = &sleep_wait {
        format!(
            "This command is a wait ({}s sleep), so it detached immediately; the wait continues in the background. Do nothing and end your turn: completion will be reported automatically with exit status and output tail. Do NOT poll bash_output({{ bash_id: \"{id}\" }}) for it. When you are waiting for a pattern in a command's output, launch it with monitor({{ command, filter }}) instead so matching lines arrive as events. Use kill_bash({{ bash_id: \"{id}\" }}) to stop this session.",
            wait.seconds
        )
    } else {
        format!(
            "Continue other work; completion will be reported automatically with exit status and output tail. Use bash_output({{ bash_id: \"{id}\" }}) only to peek at new output. monitor cannot attach to this session; use it for future event-driven launches. Use kill_bash({{ bash_id: \"{id}\" }}) to stop this session."
        )
    };
    let mut result = text_result(format!(
        "Command is still running; auto-detached to background with ID: {id} ({timeout_note}).\n\nPartial output:\n{}\n\n{guidance}",
        if partial.is_empty() {
            "(no output yet)"
        } else {
            &partial
        }
    ));
    let mut details =
        json!({"bash_id":id,"background":true,"auto_detached":true,"status":"running"});
    if sleep_wait.is_some() {
        details["sleep_wait"] = json!(true);
    }
    if delta.dropped_chars > 0 {
        details["droppedChars"] = json!(delta.dropped_chars);
    }
    result.details = details.as_object().cloned();
    Ok(result)
}
/// What a timed-out command may have left running (senpi#9691): only a Windows pipe session looks
/// its programs up at a stop; a PTY's console ends them with the terminal itself.
fn timed_out_programs(runtime: &TerminalRuntimeSession) -> Option<String> {
    if !cfg!(windows) || runtime.backend() != "pipe-fallback" {
        return None;
    }
    timed_out_programs_text(
        runtime.exited().unwrap_or(true),
        runtime.pid(),
        &runtime.command,
        runtime.programs_may_remain(),
    )
}
/// The answer a timeout adds beside `Command timed out after N seconds`: a shell still being stopped
/// with the programs it started, or the reason the stop could not account for them.
fn timed_out_programs_text(
    exited: bool,
    pid: Option<u32>,
    command: &str,
    may_remain: Option<String>,
) -> Option<String> {
    if !exited {
        return Some(format!(
            "Its shell (process id {}) and the programs it started may still be running: senpi was still stopping them when this answer was due. The command was: {command}",
            pid_text(pid)
        ));
    }
    let doubt = ProgramsMayRemain {
        id: String::new(),
        pid,
        command: command.to_owned(),
        reason: may_remain?,
    };
    Some(programs_may_remain_text(&doubt, "was ended"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn dropping_foreground_future_settles_subscribed_exit() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let running = manager.clone();
        let (sender, mut ready) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            execute_bash(
                running,
                ToolCall {
                    id: "dropped",
                    params: json!({"command":"read value","timeout":10}),
                    signal: Default::default(),
                    on_update: Some(Arc::new(move |_| {
                        sender.send(()).unwrap();
                        Ok(())
                    })),
                    context: None,
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), ready.recv())
            .await
            .unwrap()
            .unwrap();
        let mut exit = manager
            .lock()
            .unwrap()
            .list()
            .first()
            .unwrap()
            .1
            .subscribe_exit();
        task.abort();
        assert!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap_err()
                .is_cancelled()
        );
        let settled = tokio::time::timeout(Duration::from_secs(5), exit.wait_for(Option::is_some))
            .await
            .unwrap()
            .unwrap()
            .clone()
            .unwrap()
            .unwrap();
        assert!(settled.cancelled);
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    struct SessionContext(std::path::PathBuf);
    impl maho_tools::definition::ToolSessionManager for SessionContext {
        fn session_id(&self) -> &str {
            "terminal-session"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            Some(std::path::Path::new("/tmp/session.jsonl"))
        }
    }
    impl maho_tools::definition::ToolContext for SessionContext {
        fn cwd(&self) -> &std::path::Path {
            &self.0
        }
        fn model(&self) -> Option<&maho_ai::model::Model> {
            None
        }
        fn thinking_level(&self) -> Option<maho_ai::types::ThinkingLevel> {
            Some(maho_ai::types::ThinkingLevel::High)
        }
        fn session_manager(&self) -> &dyn maho_tools::definition::ToolSessionManager {
            self
        }
        fn goal_store_file(&self) -> Option<&std::path::Path> {
            Some(std::path::Path::new("/tmp/goal.json"))
        }
    }
    fn call<'a>(params: Value) -> ToolCall<'a> {
        ToolCall {
            id: "call",
            params,
            signal: Default::default(),
            on_update: None,
            context: None,
        }
    }
    fn text_of(result: &TerminalToolResult) -> String {
        result
            .content
            .iter()
            .map(|part| part.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
    /// senpi#7120: a command attested to a session starts behind the go-line shim, and the go-line's echo is not
    /// part of its output.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_attested_command_runs_gated_and_its_go_line_echo_is_not_output() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let dir = tempfile::tempdir().unwrap();
        let context = SessionContext(dir.path().to_path_buf());
        let result = execute_bash(
            manager.clone(),
            ToolCall {
                context: Some(&context),
                ..call(json!({"command":"echo hello","timeout":10}))
            },
        )
        .await
        .unwrap();
        let text = text_of(&result);
        assert_eq!(text, "hello");
        assert!(!text.contains("~senpi-go-"), "{text}");
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    /// senpi#7061: the command starts only once its session-spawn record exists, so a command that proves its
    /// session the moment it runs finds the record.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_attested_command_finds_its_session_spawn_record_when_it_starts() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let dir = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let previous = maho_tools::session_spawn_attestation::session_spawns_store();
        maho_tools::session_spawn_attestation::set_session_spawns_store(Some(
            store.path().to_path_buf(),
        ));
        let context = SessionContext(dir.path().to_path_buf());
        let command = format!(
            "if [ -e '{}'/$$.json ]; then echo present; else echo missing; fi",
            store.path().display()
        );
        let result = execute_bash(
            manager.clone(),
            ToolCall {
                context: Some(&context),
                ..call(json!({"command": command, "timeout": 10}))
            },
        )
        .await;
        maho_tools::session_spawn_attestation::set_session_spawns_store(previous);
        assert_eq!(text_of(&result.unwrap()), "present");
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    #[cfg(unix)]
    struct RefusingBarrier(Arc<Mutex<Option<u32>>>);
    #[cfg(unix)]
    impl super::super::context::TerminalLaunchBarrier for RefusingBarrier {
        fn admit(
            &self,
            session: super::super::context::TerminalLaunchSession,
        ) -> super::super::context::TerminalBarrierFuture<'_> {
            *self.0.lock().unwrap() = session.pid;
            Box::pin(async { Err("launch refused".to_owned()) })
        }
    }
    /// senpi#7061: a gated command runs only once the barrier admits it; a refused launch never runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_launch_stops_the_gated_shell_before_the_command_runs() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let admitted = Arc::new(Mutex::new(None));
        let launch = super::super::context::TerminalChildLaunch {
            barrier: Arc::new(RefusingBarrier(admitted.clone())),
            env: maho_support::env_vars().collect(),
            non_utf8_env: Vec::new(),
            cwd: dir.path().to_path_buf(),
        };
        let outcome = execute_configured_bash_with_launch(
            manager.clone(),
            call(json!({"command": format!("touch '{}'", marker.display())})),
            None,
            &crate::settings::TERMINAL_SETTINGS_DEFAULTS,
            &ShellPolicy::default(),
            Some(&launch),
        )
        .await;
        assert_eq!(outcome.err().as_deref(), Some("launch refused"));
        assert!(admitted.lock().unwrap().is_some());
        assert!(!marker.exists());
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    #[cfg(unix)]
    struct AdmittingBarrier;
    #[cfg(unix)]
    impl super::super::context::TerminalLaunchBarrier for AdmittingBarrier {
        fn admit(
            &self,
            _session: super::super::context::TerminalLaunchSession,
        ) -> super::super::context::TerminalBarrierFuture<'_> {
            Box::pin(async { Ok(()) })
        }
    }
    /// A launch whose base environment (upstream `ctx.getEnv()`) is the process environment without `PAGER` and
    /// `GIT_PAGER`, with `set` applied: the pager assertions never depend on the host's own pager.
    #[cfg(unix)]
    fn launch_env(
        dir: &std::path::Path,
        set: &[(&str, &str)],
    ) -> super::super::context::TerminalChildLaunch {
        let mut env: std::collections::BTreeMap<String, String> = maho_support::env_vars()
            .filter(|(key, _)| key != "PAGER" && key != "GIT_PAGER")
            .collect();
        for (key, value) in set {
            env.insert((*key).to_owned(), (*value).to_owned());
        }
        super::super::context::TerminalChildLaunch {
            barrier: Arc::new(AdmittingBarrier),
            env,
            non_utf8_env: Vec::new(),
            cwd: dir.to_path_buf(),
        }
    }
    /// terminal-bash-tool-output.test.ts: foreground commands get the non-interactive environment, and unset
    /// pagers default to cat.
    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_commands_get_the_non_interactive_environment() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let dir = tempfile::tempdir().unwrap();
        let launch = launch_env(dir.path(), &[("TERM", "xterm-256color")]);
        let result = execute_configured_bash_with_launch(
            manager.clone(),
            call(json!({"command":"printf '%s|%s|%s|%s|%s|%s|%s' \"$NO_COLOR\" \"$TERM\" \"$PAGER\" \"$GIT_PAGER\" \"$GH_PAGER\" \"$GIT_EDITOR\" \"$GIT_TERMINAL_PROMPT\"","timeout":10})),
            None,
            &crate::settings::TERMINAL_SETTINGS_DEFAULTS,
            &ShellPolicy::default(),
            Some(&launch),
        )
        .await
        .unwrap();
        assert!(
            text_of(&result).contains("1|dumb|cat|cat|cat|true|0"),
            "{}",
            text_of(&result)
        );
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    /// senpi#8946: an explicit pager, including an empty string, takes precedence over the default.
    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_pager_choices_are_kept_independently() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let dir = tempfile::tempdir().unwrap();
        for (set, expected) in [
            (&[("PAGER", "custom")][..], "custom|cat"),
            (&[("GIT_PAGER", "")][..], "cat|"),
        ] {
            let launch = launch_env(dir.path(), set);
            let result = execute_configured_bash_with_launch(
                manager.clone(),
                call(json!({"command":"set -u; printf '%s|%s' \"$PAGER\" \"$GIT_PAGER\"","timeout":10})),
                None,
                &crate::settings::TERMINAL_SETTINGS_DEFAULTS,
                &ShellPolicy::default(),
                Some(&launch),
            )
            .await
            .unwrap();
            assert_eq!(text_of(&result).trim(), expected);
        }
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    /// senpi#8946: the background command must also exit without a pager waiting for input, while its terminal and
    /// git prompt settings stay the user's.
    #[cfg(unix)]
    #[tokio::test]
    async fn background_pagers_default_while_terminal_and_git_prompt_settings_stay() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let dir = tempfile::tempdir().unwrap();
        let launch = launch_env(
            dir.path(),
            &[
                ("TERM", "xterm-256color"),
                ("GIT_EDITOR", "nvim"),
                ("GIT_TERMINAL_PROMPT", "1"),
            ],
        );
        let result = execute_configured_bash_with_launch(
            manager.clone(),
            call(json!({"command":"printf 'TERM=%s GIT_EDITOR=%s GIT_TERMINAL_PROMPT=%s PAGER=%s GIT_PAGER=%s' \"$TERM\" \"$GIT_EDITOR\" \"$GIT_TERMINAL_PROMPT\" \"$PAGER\" \"$GIT_PAGER\"","run_in_background":true})),
            None,
            &crate::settings::TERMINAL_SETTINGS_DEFAULTS,
            &ShellPolicy::default(),
            Some(&launch),
        )
        .await
        .unwrap();
        let id = result.details.as_ref().unwrap()["bash_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let exit = manager.lock().unwrap().get(&id).unwrap().subscribe_exit();
        tokio::time::timeout(Duration::from_secs(5), wait_exit(exit))
            .await
            .unwrap()
            .unwrap();
        let output = manager
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .full_output()
            .unwrap();
        assert_eq!(
            format_terminal_tool_output(&output).text.trim(),
            "TERM=xterm-256color GIT_EDITOR=nvim GIT_TERMINAL_PROMPT=1 PAGER=cat GIT_PAGER=cat"
        );
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    /// ...and background sessions keep the inherited environment (no non-interactive overrides).
    #[tokio::test]
    async fn background_sessions_do_not_get_the_non_interactive_environment() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let result = execute_bash(manager.clone(), call(json!({"command":"printf 'EDITOR=%s PROMPT=%s' \"$GIT_EDITOR\" \"$GIT_TERMINAL_PROMPT\"","run_in_background":true}))).await.unwrap();
        let id = result.details.as_ref().unwrap()["bash_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let exit = manager.lock().unwrap().get(&id).unwrap().subscribe_exit();
        tokio::time::timeout(Duration::from_secs(5), wait_exit(exit))
            .await
            .unwrap()
            .unwrap();
        let inherited = |key: &str| maho_ext_api::process_env::var(key).unwrap_or_default();
        assert!(
            manager
                .lock()
                .unwrap()
                .get(&id)
                .unwrap()
                .full_output()
                .unwrap()
                .contains(&format!(
                    "EDITOR={} PROMPT={}",
                    inherited("GIT_EDITOR"),
                    inherited("GIT_TERMINAL_PROMPT")
                ))
        );
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    /// terminal-bash-session-env.test.ts: inherited session paths are cleared without a session
    /// context, and a context without a goal store clears only that path.
    #[tokio::test]
    async fn inherited_session_paths_are_cleared_unless_the_context_sets_them() {
        maho_ext_api::process_env::set("PI_SESSION_CWD", "stale-cwd");
        maho_ext_api::process_env::set("PI_GOAL_STORE_FILE", "stale-goal.json");
        let command = "printf '%s|%s' \"${PI_SESSION_CWD-unset}\" \"${PI_GOAL_STORE_FILE-unset}\"";
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let result = execute_bash(
            manager.clone(),
            call(json!({"command":command,"timeout":10})),
        )
        .await
        .unwrap();
        assert_eq!(text_of(&result), "unset|unset");
        struct NoGoal(SessionContext);
        impl maho_tools::definition::ToolContext for NoGoal {
            fn cwd(&self) -> &std::path::Path {
                &self.0.0
            }
            fn model(&self) -> Option<&maho_ai::model::Model> {
                None
            }
            fn thinking_level(&self) -> Option<maho_ai::types::ThinkingLevel> {
                None
            }
            fn session_manager(&self) -> &dyn maho_tools::definition::ToolSessionManager {
                &self.0
            }
            fn goal_store_file(&self) -> Option<&std::path::Path> {
                None
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let context = NoGoal(SessionContext(dir.path().to_path_buf()));
        let result = execute_bash(
            manager.clone(),
            ToolCall {
                context: Some(&context),
                ..call(json!({"command":command,"timeout":10}))
            },
        )
        .await
        .unwrap();
        assert_eq!(text_of(&result), format!("{}|unset", dir.path().display()));
        maho_ext_api::process_env::delete("PI_SESSION_CWD");
        maho_ext_api::process_env::delete("PI_GOAL_STORE_FILE");
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    /// terminal-bash-tool-output.test.ts: ANSI sequences are stripped and spinner frames collapse.
    #[tokio::test]
    async fn foreground_result_strips_ansi_and_collapses_spinner_frames() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let script = "i=0; while [ $i -lt 2000 ]; do printf '\\r\\033[K\\033[36m*\\033[0m'; i=$((i+1)); done; printf '\\r\\033[K\\033[32mOK\\033[0m finished\\n'";
        let result = execute_bash(
            manager.clone(),
            call(json!({"command":script,"timeout":30})),
        )
        .await
        .unwrap();
        let text = text_of(&result);
        assert_eq!(text, "OK finished");
        assert!(!text.contains('\u{1b}'));
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    /// bash.ts error results add no leading blank lines when the command printed nothing.
    #[tokio::test]
    async fn silent_failures_and_timeouts_report_without_a_blank_prefix() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let failed = execute_bash(
            manager.clone(),
            call(json!({"command":"exit 3","timeout":10})),
        )
        .await
        .unwrap();
        assert_eq!(failed.is_error, Some(true));
        assert_eq!(text_of(&failed), "Command exited with code 3");
        assert!(failed.details.as_ref().unwrap()["durationMs"].is_u64());
        let printed = execute_bash(
            manager.clone(),
            call(json!({"command":"printf 'partial'; exit 4","timeout":10})),
        )
        .await
        .unwrap();
        assert_eq!(text_of(&printed), "partial\n\nCommand exited with code 4");
        // The timeout is the behavior under test: a 0.2s process deadline on a blocked read.
        let timed_out = execute_bash(
            manager.clone(),
            call(json!({"command":"stty -echo; read value","timeout":0.2})),
        )
        .await
        .unwrap();
        assert_eq!(timed_out.is_error, Some(true));
        assert_eq!(text_of(&timed_out), "Command timed out after 0.2 seconds");
        assert!(timed_out.details.is_none());
        let completed = execute_bash(
            manager.clone(),
            call(json!({"command":"true","timeout":10})),
        )
        .await
        .unwrap();
        assert_eq!(text_of(&completed), "(no output)");
        // senpi#7209: the placeholder is model-only, so a programmatic caller's text is empty.
        assert_eq!(completed.content.len(), 1);
        assert_eq!(
            completed.content[0].audience,
            Some(maho_ai::types::TextAudience::Model)
        );
        assert_eq!(completed.details.as_ref().unwrap()["status"], "completed");
        assert!(completed.details.as_ref().unwrap()["durationMs"].is_u64());
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    /// "never hands a process deadline to an explicit background session": the timeout is ignored.
    #[tokio::test]
    async fn explicit_background_sessions_ignore_the_timeout() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let started = execute_bash(
            manager.clone(),
            call(
                json!({"command":"stty -echo; read value; printf done","run_in_background":true,"timeout":0.01}),
            ),
        )
        .await
        .unwrap();
        assert!(text_of(&started).starts_with("Command running in background with ID: bash_1"));
        assert_eq!(started.details.as_ref().unwrap()["background"], true);
        // An explicit launch was asked to outlive the turn: it never holds a one-shot run open.
        assert_eq!(started.details.as_ref().unwrap()["auto_detached"], false);
        // Released only after the call returned: a 10 ms process deadline would long have fired.
        let exit = {
            let mut manager = manager.lock().unwrap();
            let runtime = manager.get("bash_1").unwrap();
            runtime.write(b"go\n").unwrap();
            runtime.subscribe_exit()
        };
        let exit = tokio::time::timeout(Duration::from_secs(5), wait_exit(exit))
            .await
            .unwrap()
            .unwrap();
        assert!(!exit.timed_out);
        assert_eq!(exit.exit_code, Some(0));
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    #[test]
    fn detached_sweep_waits_for_the_deadline_plus_kill_grace() {
        assert_eq!(detached_sweep_delay(None), None);
        assert_eq!(
            detached_sweep_delay(Some(900.0)),
            Some(Duration::from_millis(905_000))
        );
        assert_eq!(
            detached_sweep_delay(Some(0.0015)),
            Some(Duration::from_millis(5_001))
        );
        assert_eq!(detached_sweep_delay(Some(f64::INFINITY)), None);
        assert_eq!(detached_sweep_delay(Some(3_000_000.0)), None);
    }
    /// "auto-detaches ... and sweeps after its native grace": at the sweep deadline a still-running
    /// detached session is stopped (the paused clock jumps to the deadline once the runtime idles).
    #[tokio::test(start_paused = true)]
    async fn detached_sweep_stops_a_session_still_running_at_the_deadline() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let id = manager
            .lock()
            .unwrap()
            .create("read", crate::shared::test_sh_options("read value"))
            .unwrap();
        let exit = {
            let mut guard = manager.lock().unwrap();
            let runtime = guard.get(&id).unwrap();
            spawn_detached_sweep(
                manager.clone(),
                &id,
                runtime,
                tokio::time::Instant::now() + Duration::from_secs(905),
            );
            runtime.subscribe_exit()
        };
        let exit = wait_exit(exit).await.unwrap();
        assert!(exit.cancelled);
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    #[tokio::test]
    async fn huge_foreground_output_has_model_only_truncation_notice() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let result = execute_bash(
            manager.clone(),
            ToolCall {
                id: "huge",
                params: json!({"command":"printf '%0204800d' 0","timeout":5}),
                signal: Default::default(),
                on_update: None,
                context: None,
            },
        )
        .await
        .unwrap();
        assert!(
            result
                .content
                .iter()
                .map(|part| part.text.len())
                .sum::<usize>()
                < crate::output_format::TERMINAL_TOOL_MAX_BYTES * 2
        );
        let marker = result.content.last().unwrap();
        assert_eq!(marker.audience, Some(maho_ai::types::TextAudience::Model));
        assert!(marker.text.contains("earlier output dropped"));
        assert!(
            !result
                .content
                .iter()
                .filter(|part| part.audience.is_none())
                .any(|part| part.text.contains("earlier output dropped"))
        );
        manager.lock().unwrap().teardown().unwrap();
    }
    #[tokio::test]
    async fn pre_aborted_foreground_does_not_spawn() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let signal = maho_tools::definition::AbortSignal::default();
        signal.abort();
        let result = execute_bash(
            manager.clone(),
            ToolCall {
                id: "pre-aborted",
                params: json!({"command":"echo never-runs"}),
                signal,
                on_update: None,
                context: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(result.is_error, Some(true));
        assert!(result.content[0].text.contains("Command aborted"));
        assert_eq!(manager.lock().unwrap().size(), 0);
    }
    #[tokio::test]
    async fn abort_kills_a_shell_that_ignores_sigterm_after_ready_signal() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let running = manager.clone();
        let signal = maho_tools::definition::AbortSignal::default();
        let cancel = signal.clone();
        let (sender, mut ready) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            execute_bash(running,ToolCall {id:"abort",params:json!({"command":"stty -echo; trap '' TERM; read start; printf 'trap-ready\\n'; while :; do :; done","timeout":10}),signal,on_update:Some(Arc::new(move |update| {sender.send(update).unwrap();Ok(())})),context:None}).await
        });
        tokio::time::timeout(Duration::from_secs(5),async {
            // The first update is emitted only after the output subscription is installed, so
            // receiving it proves the observer is attached; only then trigger the shell so the ready
            // line cannot be produced (and missed) before we are watching for it.
            assert!(ready.recv().await.unwrap().content.is_empty(),"first update is the subscription marker");
            manager.lock().unwrap().get("bash_1").unwrap().write(b"go\n").unwrap();
            let mut observed=false;
            while let Some(update)=ready.recv().await {if update.content.iter().any(|part|matches!(part,maho_tools::definition::ToolContent::Text {text,..} if text.contains("trap-ready"))) {observed=true;break;}}
            // An event-stream disconnect before the ready line must fail the test, never fall through.
            assert!(observed,"the trap-ready output must be observed before aborting");
            let mut exit=manager.lock().unwrap().get("bash_1").unwrap().subscribe_exit();
            cancel.abort();
            let result=task.await.unwrap().unwrap();
            assert_eq!(result.is_error,Some(true));
            assert!(result.content.iter().any(|part|part.text.contains("Command aborted")));
            // The SIGKILLed shell must actually exit and be reaped by its exit waiter.
            tokio::time::timeout(Duration::from_secs(5),async {while exit.borrow_and_update().is_none() {exit.changed().await.unwrap();}}).await.unwrap();
            assert!(exit.borrow().is_some(),"the aborted shell must be killed and reaped");
        }).await.unwrap();
        manager.lock().unwrap().teardown().unwrap();
    }
    /// senpi#9454: an abort whose stop lost track of the shell's programs says so in the result
    /// and names it in the details for a reader that only sees the structured content.
    #[tokio::test]
    async fn an_aborted_command_reports_programs_that_may_remain() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let running = manager.clone();
        let signal = maho_tools::definition::AbortSignal::default();
        let cancel = signal.clone();
        let (sender, mut ready) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            execute_bash(
                running,
                ToolCall {
                    id: "doubt",
                    params: json!({"command":"stty -echo; read start","timeout":10}),
                    signal,
                    on_update: Some(Arc::new(move |update| {
                        sender.send(update).unwrap();
                        Ok(())
                    })),
                    context: None,
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            // The first update is emitted only after the output subscription is installed, so
            // receiving it proves the session is registered and the observer is attached.
            assert!(
                ready.recv().await.unwrap().content.is_empty(),
                "first update is the subscription marker"
            );
            let (pid, command) = {
                let mut manager = manager.lock().unwrap();
                let runtime = manager.get("bash_1").unwrap();
                runtime.doubt_stop_for_test("listing the running programs failed");
                (runtime.pid(), runtime.command.clone())
            };
            cancel.abort();
            let result = task.await.unwrap().unwrap();
            assert_eq!(result.is_error, Some(true));
            assert!(
                result
                    .content
                    .iter()
                    .any(|part| part.text.contains("Command aborted"))
            );
            let warning = format!(
                "Programs it started may still be running: its shell (process id {}) was ended, but senpi could not look for the programs that shell started, or could not end them (listing the running programs failed). The command was: {command}",
                pid.unwrap()
            );
            assert!(
                result.content.iter().any(|part| part.text.contains(&warning)),
                "{warning}"
            );
            assert_eq!(
                result
                    .details
                    .as_ref()
                    .and_then(|details| details.get("aborted_programs_may_remain"))
                    .and_then(|value| value.as_str()),
                Some(warning.as_str())
            );
        })
        .await
        .unwrap();
        manager.lock().unwrap().teardown().unwrap();
    }
    /// senpi#9454: a timeout whose stop lost track of the shell's programs says so.
    #[tokio::test]
    async fn a_timed_out_command_reports_programs_that_may_remain() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let running = manager.clone();
        let (sender, mut ready) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            execute_bash(
                running,
                ToolCall {
                    id: "timeout-doubt",
                    params: json!({"command":"stty -echo; sleep 30","timeout":1}),
                    signal: Default::default(),
                    on_update: Some(Arc::new(move |update| {
                        sender.send(update).unwrap();
                        Ok(())
                    })),
                    context: None,
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(15), async {
            assert!(
                ready.recv().await.unwrap().content.is_empty(),
                "first update is the subscription marker"
            );
            let (pid, command) = {
                let mut manager = manager.lock().unwrap();
                let runtime = manager.get("bash_1").unwrap();
                runtime.doubt_stop_for_test("listing the running programs failed");
                (runtime.pid(), runtime.command.clone())
            };
            let result = task.await.unwrap().unwrap();
            assert_eq!(result.is_error, Some(true));
            let warning = format!(
                "Programs it started may still be running: its shell (process id {}) was ended, but senpi could not look for the programs that shell started, or could not end them (listing the running programs failed). The command was: {command}",
                pid.unwrap()
            );
            assert!(
                result.content.iter().any(|part| part.text.contains(&warning)),
                "missing programs-may-remain warning: {:?}",
                result.content.iter().map(|part| part.text.clone()).collect::<Vec<_>>()
            );
        })
        .await
        .unwrap();
        manager.lock().unwrap().teardown().unwrap();
    }
    /// terminal-bash-abort.test.ts: a descendant that escaped the group kill (its own session)
    /// keeps the PTY slave open and chattering; abort and timeout must still release the tool.
    /// Linux only: `setsid` is a util-linux binary absent on macOS.
    /// The command records the escaped pid in `pid_file` so the test can kill it afterwards.
    /// The escaped child is `<shell> -c ...` under `setsid` from the same shell (upstream's
    /// `TREE_COMMAND` shape): it leaves the process group, which is what the group kill misses,
    /// while its parent chain still leads back to the command's shell, so the tree snapshot finds
    /// it. A bare `setsid cmd` would instead be reparented away from the shell the snapshot walks.
    #[cfg(target_os = "linux")]
    fn escaped_descendant_command(pid_file: &std::path::Path) -> String {
        format!(
            "setsid sh -c 'while :; do echo orphan-tick; sleep 0.05; done' & E=$!; echo $E > '{}'; while :; do sleep 1; done",
            pid_file.display()
        )
    }
    #[cfg(target_os = "linux")]
    fn kill_escaped(pid_file: &std::path::Path) {
        if let Some(pid) = std::fs::read_to_string(pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
        {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
    /// Whether the pid the command recorded is gone: the whole tree the stop signalled took it (senpi#7863). A pid
    /// that is still alive is reported so a leak never hides. A killed orphan can linger as a zombie under a
    /// container init until that init reaps it, so a `/proc/<pid>/stat` state of `Z` counts as gone; without a
    /// readable stat the `kill(pid, 0)` answer is used.
    #[cfg(target_os = "linux")]
    fn escaped_is_gone(pid_file: &std::path::Path) -> bool {
        let Some(pid) = escaped_pid(pid_file) else {
            return true;
        };
        if escaped_is_zombie(pid) {
            return true;
        }
        matches!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH)
        )
    }
    /// The escaped pid the command recorded, if it recorded one.
    #[cfg(target_os = "linux")]
    fn escaped_pid(pid_file: &std::path::Path) -> Option<i32> {
        std::fs::read_to_string(pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
    }
    /// Bounded wait for the escaped pid to die, as upstream does (`GONE_DEADLINE_MS` 5000, `POLL_MS` 50): a signal is
    /// delivered asynchronously, so the tool returning is not the same instant as the process being gone.
    #[cfg(target_os = "linux")]
    fn wait_escaped_gone(pid_file: &std::path::Path) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(5000);
        loop {
            if escaped_is_gone(pid_file) {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    /// `/proc/<pid>/stat` reports `Z` (or `X`, a dying process) once the process has no code left to run.
    #[cfg(target_os = "linux")]
    fn escaped_is_zombie(pid: i32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some((_, after_comm)) = stat.rsplit_once(')') else {
            return false;
        };
        matches!(after_comm.split_whitespace().next(), Some("Z" | "X" | "x"))
    }
    #[cfg(target_os = "linux")]
    struct EscapedDescendantGuard(std::path::PathBuf);
    #[cfg(target_os = "linux")]
    impl Drop for EscapedDescendantGuard {
        fn drop(&mut self) {
            kill_escaped(&self.0);
        }
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn abort_releases_while_an_escaped_descendant_holds_the_pty_open() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("orphan.pid");
        let _cleanup = EscapedDescendantGuard(pid_file.clone());
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let signal = maho_tools::definition::AbortSignal::default();
        let cancel = signal.clone();
        let (sender, mut updates) = tokio::sync::mpsc::unbounded_channel();
        let running = manager.clone();
        let command = escaped_descendant_command(&pid_file);
        let task = tokio::spawn(async move {
            execute_bash(
                running,
                ToolCall {
                    id: "escaped-abort",
                    params: json!({"command": command, "timeout": 60}),
                    signal,
                    on_update: Some(Arc::new(move |update| {
                        sender.send(update).unwrap();
                        Ok(())
                    })),
                    context: None,
                },
            )
            .await
        });
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            // Abort only once the escaped descendant is proven alive and writing.
            while let Some(update) = updates.recv().await {
                if update.content.iter().any(|part| matches!(part, maho_tools::definition::ToolContent::Text { text, .. } if text.contains("orphan-tick"))) {
                    break;
                }
            }
            cancel.abort();
            task.await.unwrap().unwrap()
        })
        .await
        .expect("abort releases the tool while the PTY is held open");
        let gone = wait_escaped_gone(&pid_file);
        kill_escaped(&pid_file);
        crate::manager::teardown_shared(&manager).await.unwrap();
        assert_eq!(result.is_error, Some(true));
        assert!(text_of(&result).contains("Command aborted"));
        assert!(
            gone,
            "the abort must kill the escaped descendant too (senpi#7863)"
        );
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn timeout_releases_while_an_escaped_descendant_holds_the_pty_open() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("orphan.pid");
        let _cleanup = EscapedDescendantGuard(pid_file.clone());
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            execute_bash(
                manager.clone(),
                call(json!({"command": escaped_descendant_command(&pid_file), "timeout": 1})),
            ),
        )
        .await
        .expect("timeout releases the tool while the PTY is held open")
        .unwrap();
        let gone = wait_escaped_gone(&pid_file);
        kill_escaped(&pid_file);
        crate::manager::teardown_shared(&manager).await.unwrap();
        assert_eq!(result.is_error, Some(true));
        assert!(
            text_of(&result).contains("Command timed out after 1 seconds"),
            "{}",
            text_of(&result)
        );
        assert!(
            gone,
            "the timeout must kill the escaped descendant too (senpi#7863)"
        );
    }
    #[tokio::test]
    async fn subscribed_progress_reports_output_before_child_is_released() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let running = manager.clone();
        let (sender, mut updates) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            execute_bash(running,ToolCall {id:"progress",params:json!({"command":"stty -echo; read start; printf 'progress-ready\\n'; read value; printf '%s' \"$value\"","timeout":5}),signal:Default::default(),on_update:Some(Arc::new(move |update| {sender.send(update).unwrap();Ok(())})),context:None}).await
        });
        tokio::time::timeout(Duration::from_secs(5),async {
            assert!(updates.recv().await.unwrap().content.is_empty());
            manager.lock().unwrap().get("bash_1").unwrap().write(b"begin\n").unwrap();
            let mut observed=false;
            while let Some(update)=updates.recv().await {
                assert!(matches!(update.content.first(),Some(maho_tools::definition::ToolContent::Text {..})));
                assert!(update.details.as_ref().unwrap()["progress"]["startedAt"].is_number());
                if update.content.iter().any(|part|matches!(part,maho_tools::definition::ToolContent::Text {text,..} if text.contains("progress-ready"))) {observed=true;break;}
            }
            assert!(observed,"the progress-ready output must be observed before releasing the child");
            manager.lock().unwrap().get("bash_1").unwrap().write(b"released\n").unwrap();let result=task.await.unwrap().unwrap();assert!(result.content[0].text.contains("released"));
        }).await.unwrap();
        manager.lock().unwrap().teardown().unwrap();
    }
    #[tokio::test]
    async fn session_context_metadata_reaches_real_pty_children() {
        let dir = tempfile::tempdir().unwrap();
        let context = SessionContext(dir.path().to_path_buf());
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let result=execute_bash(manager.clone(),ToolCall {id:"env",params:json!({"command":"printf '%s|%s|%s|%s|%s' \"$PI_SESSION_ID\" \"$PI_SESSION_CWD\" \"$PI_SESSION_FILE\" \"$PI_GOAL_STORE_FILE\" \"$PI_REASONING_LEVEL\"","timeout":5}),signal:Default::default(),on_update:None,context:Some(&context)}).await.unwrap();
        assert_eq!(
            result.content[0].text,
            format!(
                "terminal-session|{}|/tmp/session.jsonl|/tmp/goal.json|high",
                dir.path().display()
            )
        );
        manager.lock().unwrap().teardown().unwrap();
    }
    #[tokio::test]
    async fn foreground_window_detaches_live_read_without_killing_runtime() {
        let manager = Arc::new(Mutex::new(TerminalManager::default()));
        let result = execute_bash_with_window(
            manager.clone(),
            ToolCall {
                id: "detach",
                params: json!({"command":"stty -echo; read value","timeout":10}),
                signal: Default::default(),
                on_update: None,
                context: None,
            },
            Some("0.001"),
        )
        .await
        .unwrap();
        assert_eq!(result.details.as_ref().unwrap()["auto_detached"], true);
        assert!(
            !manager
                .lock()
                .unwrap()
                .get("bash_1")
                .unwrap()
                .exited()
                .unwrap()
        );
        manager.lock().unwrap().teardown().unwrap();
    }
    /// senpi#9691: a timed-out command on the Windows pipe fallback says what the stop may have left
    /// running; a shell that already ended with every program accounted for adds nothing.
    #[test]
    fn a_timeout_names_the_programs_a_stop_could_not_account_for() {
        assert_eq!(
            timed_out_programs_text(true, Some(42), "npm run dev", None),
            None
        );
        assert_eq!(
            timed_out_programs_text(false, Some(42), "npm run dev", None),
            Some(
                "Its shell (process id 42) and the programs it started may still be running: senpi was still stopping them when this answer was due. The command was: npm run dev"
                    .to_owned()
            )
        );
        assert_eq!(
            timed_out_programs_text(
                true,
                Some(42),
                "npm run dev",
                Some("listing the running programs failed".to_owned())
            ),
            Some(
                "Programs it started may still be running: its shell (process id 42) was ended, but senpi could not look for the programs that shell started, or could not end them (listing the running programs failed). The command was: npm run dev"
                    .to_owned()
            )
        );
    }
}
