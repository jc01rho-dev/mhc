use super::context::{TerminalToolResult, error_result, resolve_terminal_id, text_result};
use crate::manager::{ProgramsMayRemain, TerminalManager, lock_manager};

pub(crate) fn pid_text(pid: Option<u32>) -> String {
    pid.map_or_else(|| "unknown".to_owned(), |pid| pid.to_string())
}

/// kill-bash.ts `programsMayRemainText`: what the model needs to look for the programs itself; which ones they are is
/// not known (senpi#9454). The bash tool names the same doubt when a timeout leaves programs behind (senpi#9691).
pub(crate) fn programs_may_remain_text(doubt: &ProgramsMayRemain, shell: &str) -> String {
    format!(
        "Programs it started may still be running: its shell (process id {}) {shell}, but senpi could not look for the programs that shell started, or could not end them ({}). The command was: {}",
        pid_text(doubt.pid),
        doubt.reason,
        doubt.command
    )
}

/// The answer to `all:true`: the count, then each state dir left behind, then each session with a doubt.
fn killed_all_text(
    count: usize,
    leftovers: Vec<String>,
    doubts: &[ProgramsMayRemain],
) -> TerminalToolResult {
    let mut lines = vec![format!("Killed {count} session(s).")];
    lines.extend(leftovers);
    lines.extend(doubts.iter().map(|doubt| {
        format!(
            "- {}: {}",
            doubt.id,
            programs_may_remain_text(doubt, "was ended")
        )
    }));
    text_result(lines.join("\n"))
}

/// Adds the line for a monitor state dir that could not be removed (senpi#2883).
fn with_leftover(killed: String, monitor_id: Option<&str>, leftover: Option<String>) -> String {
    match (monitor_id, leftover) {
        (Some(monitor_id), Some(reason)) => format!("{killed}\n- {monitor_id}: {reason}"),
        _ => killed,
    }
}

const SHELL_ENDED_BEFORE: &str = "had already ended";

/// How the answer names the shell, read before the stop.
fn shell_before_stop(manager: &mut TerminalManager, session_id: &str) -> &'static str {
    let ended = manager
        .get(session_id)
        .is_some_and(|runtime| matches!(runtime.exited(), Ok(true)));
    if ended {
        SHELL_ENDED_BEFORE
    } else {
        "was ended"
    }
}

/// The answer for one stopped session: `Err` when its shell never reported an exit (senpi#9454).
fn stopped_text(
    manager: &mut TerminalManager,
    session_id: &str,
    id: &str,
    shell: &str,
) -> Result<String, String> {
    let killed = format!("Killed {id}.");
    // A teardown that ran meanwhile forgets the session only after stopping it.
    let Some(runtime) = manager.get(session_id) else {
        return Ok(killed);
    };
    let pid = runtime.pid();
    if !matches!(runtime.exited(), Ok(true)) {
        return Err(format!(
            "Could not confirm that {id} ended: its shell (process id {}) did not report an exit after a forced stop.",
            pid_text(pid)
        ));
    }
    // A Windows pipe has no console whose end would have taken the programs along. Asked after the stop, so a shell
    // that ended between `shell_before_stop` and the stop counts too.
    let nothing_looked_up = cfg!(windows) && !runtime.stop_looked_up();
    let shell = if nothing_looked_up {
        SHELL_ENDED_BEFORE
    } else {
        shell
    };
    let reason = runtime.programs_may_remain().or_else(|| {
        nothing_looked_up
            .then(|| "the shell ended before the stop, so nothing was looked up".to_owned())
    });
    let Some(reason) = reason else {
        return Ok(killed);
    };
    let doubt = ProgramsMayRemain {
        id: id.to_owned(),
        pid,
        command: runtime.command.clone(),
        reason,
    };
    Ok(format!(
        "{killed} {}",
        programs_may_remain_text(&doubt, shell)
    ))
}
pub fn kill_bash_schema() -> serde_json::Value {
    serde_json::json!({"type":"object","properties":{"bash_id":{"type":"string","description":"Session id to tree-kill."},"all":{"type":"boolean","description":"Tree-kill every live background session."}},"required":[]})
}
pub fn execute_kill_bash(
    manager: &mut TerminalManager,
    id: Option<&str>,
    all: bool,
) -> TerminalToolResult {
    if all {
        let count = manager.size();
        return match manager.teardown() {
            Ok(()) => killed_all_text(count, Vec::new(), &manager.take_torn_down_doubts()),
            Err(error) => error_result(error.to_string()),
        };
    }
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return error_result("Provide `bash_id` or set `all:true`.");
    };
    let resolved = resolve_terminal_id(manager, id);
    let shell = shell_before_stop(manager, &resolved);
    match manager.stop(&resolved) {
        Ok(true) => {
            stopped_text(manager, &resolved, id, shell).map_or_else(error_result, text_result)
        }
        Ok(false) => error_result(format!("No terminal session found with id: {id}")),
        Err(error) => error_result(error.to_string()),
    }
}
/// `execute_kill_bash` for a shared manager, as kill-bash.ts awaits it: the stop/teardown exit
/// graces are awaited with the manager lock released, never blocking the async runtime thread.
pub async fn execute_kill_bash_shared(
    manager: &std::sync::Arc<std::sync::Mutex<TerminalManager>>,
    id: Option<&str>,
    all: bool,
) -> TerminalToolResult {
    if all {
        let count = manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .size();
        return match crate::manager::teardown_shared(manager).await {
            Ok(()) => {
                let doubts = lock_manager(manager).take_torn_down_doubts();
                killed_all_text(count, Vec::new(), &doubts)
            }
            Err(error) => error_result(error.to_string()),
        };
    }
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return error_result("Provide `bash_id` or set `all:true`.");
    };
    let resolved = resolve_terminal_id(
        &manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        id,
    );
    let shell = shell_before_stop(&mut lock_manager(manager), &resolved);
    match crate::manager::stop_shared(manager, &resolved).await {
        Ok(true) => stopped_text(&mut lock_manager(manager), &resolved, id, shell)
            .map_or_else(error_result, text_result),
        Ok(false) => error_result(format!("No terminal session found with id: {id}")),
        Err(error) => error_result(error.to_string()),
    }
}
/// kill-bash.ts `execute` with the monitor registry and the session's terminal state dir: file
/// watches are stopped through the registry, `all` also counts and stops every file watch, and an
/// explicit kill ends a standing watch for good, so its restore state dir goes with it (a process
/// death does not come through here and keeps the dir for the next restore).
pub async fn execute_kill_bash_with_monitors(
    manager: &std::sync::Arc<std::sync::Mutex<TerminalManager>>,
    monitors: &std::sync::Arc<std::sync::Mutex<crate::monitor_registry::MonitorRegistry>>,
    terminal_dir: Option<&std::path::Path>,
    id: Option<&str>,
    all: bool,
) -> TerminalToolResult {
    let drop_state_dir = |monitor_id: Option<&str>| -> Option<String> {
        let (Some(dir), Some(monitor_id)) = (terminal_dir, monitor_id) else {
            return None;
        };
        crate::monitor_state_dir::drop_stopped_monitor_state_dir(dir, monitor_id)
    };
    if all {
        let terminal_count = manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .size();
        // Upstream `stopAllFiles` + `stopAllRpc`: every file watch (and every registration still
        // proving its target) and every rpc watch ends. They run the monitor-ended callbacks, so
        // the manager lock is not held across them. Command watches are manager sessions, so
        // `teardown_shared` already ends them (and their exit watchers settle the records);
        // releasing the records here only settles them early.
        let (monitor_ids, file_count, rpc_count) = {
            let mut monitors = monitors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let monitor_ids = monitors
                .snapshot()
                .iter()
                .filter_map(|entry| entry.monitor_id.clone())
                .collect::<Vec<_>>();
            let file_count = monitors.stop_all_files();
            let rpc_count = monitors.stop_all_rpc();
            monitors.stop_all_commands();
            (monitor_ids, file_count, rpc_count)
        };
        if let Err(error) = crate::manager::teardown_shared(manager).await {
            return error_result(error.to_string());
        }
        let doubts = lock_manager(manager).take_torn_down_doubts();
        let leftovers = monitor_ids
            .iter()
            .filter_map(|monitor_id| {
                drop_state_dir(Some(monitor_id)).map(|reason| format!("- {monitor_id}: {reason}"))
            })
            .collect();
        // kill-bash.ts counts `terminalCount + fileCount + rpcCount`: a command watch is one of the
        // terminal sessions already counted above, never a second session of its own.
        return killed_all_text(terminal_count + file_count + rpc_count, leftovers, &doubts);
    }
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return error_result("Provide `bash_id` or set `all:true`.");
    };
    let (resolved, monitor_id) = {
        let manager = manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let resolved = resolve_terminal_id(&manager, id);
        let monitor_id = if id.starts_with("mon_") {
            Some(id.to_owned())
        } else {
            manager.monitor_id_of(&resolved)
        };
        (resolved, monitor_id)
    };
    let stopped = {
        let mut monitors = monitors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        monitors.stop_file(&resolved) || monitors.stop_rpc(&resolved)
    };
    if stopped {
        let leftover = drop_state_dir(monitor_id.as_deref());
        return text_result(with_leftover(
            format!("Killed {id}."),
            monitor_id.as_deref(),
            leftover,
        ));
    }
    // kill-bash.ts stops the file/rpc watch first and then the runtime; a command watch IS that
    // runtime, so releasing its record must never stand in for killing the process.
    let shell = shell_before_stop(&mut lock_manager(manager), &resolved);
    match crate::manager::stop_shared(manager, &resolved).await {
        Ok(true) => {
            let stopped = stopped_text(&mut lock_manager(manager), &resolved, id, shell);
            match stopped {
                Ok(killed) => {
                    let leftover = drop_state_dir(monitor_id.as_deref());
                    text_result(with_leftover(killed, monitor_id.as_deref(), leftover))
                }
                Err(unconfirmed) => error_result(unconfirmed),
            }
        }
        Ok(false) => {
            // No live runtime: only a command watch whose process is already dead or evicted still
            // has a record to release, and releasing it is the whole kill.
            let settled = {
                let mut monitors = monitors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                monitors.stop_command(id) || monitors.stop_command(&resolved)
            };
            if settled {
                let leftover = drop_state_dir(monitor_id.as_deref());
                return text_result(with_leftover(
                    format!("Killed {id}."),
                    monitor_id.as_deref(),
                    leftover,
                ));
            }
            error_result(format!("No terminal session found with id: {id}"))
        }
        Err(error) => error_result(error.to_string()),
    }
}
/// DIVERGENCE(terminal/tools/kill-bash.ts): upstream ignores the abort signal. A kill that cannot
/// finish (a stuck teardown) then held the turn past its deadline abort. Here the kill runs on its
/// own task: an abort ends the call at once while the kill still runs to its end, and a kill that
/// then fails has no caller left, so it goes to `report`.
pub async fn kill_past_abort(
    signal: &maho_tools::definition::AbortSignal,
    kill: impl std::future::Future<Output = TerminalToolResult> + Send + 'static,
    report: std::sync::Arc<dyn Fn(&str) + Send + Sync>,
) -> Result<TerminalToolResult, String> {
    let mut kill = tokio::spawn(kill);
    let finished = tokio::select! {
        biased;
        joined = &mut kill => Some(joined),
        () = signal.cancelled() => None,
    };
    if let Some(joined) = finished {
        return joined.map_err(|error| error.to_string());
    }
    tokio::spawn(async move {
        let reason = match kill.await {
            Ok(result) if result.is_error == Some(true) => result
                .content
                .iter()
                .map(|part| part.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            Ok(_) => return,
            Err(error) => error.to_string(),
        };
        report(&format!("kill_bash continued after abort failed: {reason}"));
    });
    Err("kill_bash aborted; the kill continues in the background.".to_owned())
}
#[cfg(test)]
mod tests {
    use super::*;
    type Report = std::sync::Arc<dyn Fn(&str) + Send + Sync>;
    fn report_channel() -> (Report, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let (sender, reports) = tokio::sync::mpsc::unbounded_channel();
        let report: Report = std::sync::Arc::new(move |line: &str| {
            sender.send(line.to_owned()).unwrap();
        });
        (report, reports)
    }
    /// An abort ends the call at once; the kill, held until then, still stops its session.
    #[tokio::test]
    async fn an_aborted_kill_returns_at_once_and_still_stops_the_session() {
        let (manager, monitors, _terminal) = shared_fixture();
        let id = manager
            .lock()
            .unwrap()
            .create("sleeper", crate::shared::test_sh_options("read line"))
            .unwrap();
        let mut exit = manager.lock().unwrap().get(&id).unwrap().subscribe_exit();
        let signal = maho_tools::definition::AbortSignal::default();
        signal.abort();
        let (release, gate) = tokio::sync::oneshot::channel::<()>();
        let (report, mut reports) = report_channel();
        let returned = kill_past_abort(
            &signal,
            async move {
                gate.await.unwrap();
                execute_kill_bash_with_monitors(&manager, &monitors, None, Some(&id), false).await
            },
            report,
        )
        .await;
        assert!(returned.is_err());
        release.send(()).unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            exit.wait_for(Option::is_some),
        )
        .await
        .expect("the session exits")
        .expect("exit watch stays open");
        // The ended kill dropped `report` without a line: nothing failed.
        let reported =
            tokio::time::timeout(std::time::Duration::from_secs(10), reports.recv()).await;
        assert_eq!(reported.expect("the detached kill ends"), None);
    }
    /// A kill failing after an abort is reported; an unaborted one returns its own result.
    #[tokio::test]
    async fn a_kill_that_fails_after_the_abort_is_reported() {
        let quiet: Report = std::sync::Arc::new(|_: &str| {});
        let done = kill_past_abort(
            &maho_tools::definition::AbortSignal::default(),
            async { error_result("not found") },
            quiet,
        )
        .await
        .unwrap();
        assert_eq!(done.is_error, Some(true));
        let signal = maho_tools::definition::AbortSignal::default();
        signal.abort();
        let (fail, failed) = tokio::sync::oneshot::channel::<TerminalToolResult>();
        let (report, mut reports) = report_channel();
        let returned = kill_past_abort(&signal, async move { failed.await.unwrap() }, report).await;
        assert!(returned.is_err());
        assert!(fail.send(error_result("teardown stuck")).is_ok());
        let line = tokio::time::timeout(std::time::Duration::from_secs(10), reports.recv())
            .await
            .expect("the failure is reported")
            .expect("report stays open until it is sent");
        assert!(line.ends_with("teardown stuck"), "{line}");
    }
    /// senpi#9454: a session whose shell never reported an exit is not answered as killed.
    #[tokio::test]
    async fn a_session_without_a_reported_exit_is_not_answered_as_killed() {
        let mut manager = TerminalManager::new(1).with_stop_graces(test_graces());
        let id = manager
            .create("sleeper", crate::shared::test_sh_options("read line"))
            .unwrap();
        let pid = pid_text(manager.get(&id).unwrap().pid());
        let answer = stopped_text(&mut manager, &id, &id, "was ended");
        assert!(
            answer
                .as_ref()
                .is_err_and(|error| error.contains(&id) && error.contains(&pid)),
            "{answer:?}"
        );
        manager.teardown().unwrap();
    }
    /// Real shells get no SIGTERM/SIGKILL windows where the platform supports them; the Windows
    /// manager only has the default graces.
    fn test_graces() -> crate::manager::StopGraces {
        #[cfg(unix)]
        {
            crate::manager::tests::immediate_graces()
        }
        #[cfg(not(unix))]
        {
            crate::manager::StopGraces::default()
        }
    }

    type Shared<T> = std::sync::Arc<std::sync::Mutex<T>>;
    fn shared_fixture() -> (
        Shared<TerminalManager>,
        Shared<crate::monitor_registry::MonitorRegistry>,
        tempfile::TempDir,
    ) {
        (
            std::sync::Arc::new(std::sync::Mutex::new(
                TerminalManager::new(crate::shared::DEFAULT_MAX_SESSIONS)
                    .with_stop_graces(test_graces()),
            )),
            std::sync::Arc::new(std::sync::Mutex::new(
                crate::monitor_registry::MonitorRegistry::new(|_| {}),
            )),
            tempfile::tempdir().unwrap(),
        )
    }
    /// The kill really stops the session it names: the wait is the exit watch, not a sleep. A
    /// session that survives its graces stays registered as stopping, so the entry count is not
    /// the assertion.
    #[tokio::test]
    async fn a_shared_kill_stops_the_named_session() {
        let (manager, monitors, _terminal) = shared_fixture();
        let id = manager
            .lock()
            .unwrap()
            .create("sleeper", crate::shared::test_sh_options("read line"))
            .unwrap();
        let mut exit = manager.lock().unwrap().get(&id).unwrap().subscribe_exit();
        let killed =
            execute_kill_bash_with_monitors(&manager, &monitors, None, Some(&id), false).await;
        assert_eq!(killed.content[0].text, format!("Killed {id}."));
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            exit.wait_for(Option::is_some),
        )
        .await
        .expect("the session exits")
        .expect("exit watch stays open");
        let state = manager.lock().unwrap().session_state(&id).unwrap();
        assert!(
            matches!(
                state,
                None | Some((crate::manager::TerminalSessionState::Exited, _))
            ),
            "{state:?}"
        );
    }
    #[tokio::test]
    async fn explicit_kill_drops_the_watch_state_dir_by_monitor_or_runtime_id() {
        let (manager, monitors, terminal) = shared_fixture();
        let dir = terminal.path();
        let mut ids = vec![];
        for monitor_id in ["mon_by_monitor", "mon_by_runtime"] {
            let id = manager
                .lock()
                .unwrap()
                .create("read", crate::shared::test_sh_options("read value"))
                .unwrap();
            manager.lock().unwrap().bind_monitor_id(monitor_id, &id);
            crate::monitor_state_dir::ensure_monitor_state_dir_sync(dir, monitor_id).unwrap();
            ids.push(id);
        }
        let killed = execute_kill_bash_with_monitors(
            &manager,
            &monitors,
            Some(dir),
            Some("mon_by_monitor"),
            false,
        )
        .await;
        assert_eq!(killed.content[0].text, "Killed mon_by_monitor.");
        assert!(!crate::monitor_state_dir::monitor_state_dir(dir, "mon_by_monitor").exists());
        assert!(crate::monitor_state_dir::monitor_state_dir(dir, "mon_by_runtime").exists());
        let killed =
            execute_kill_bash_with_monitors(&manager, &monitors, Some(dir), Some(&ids[1]), false)
                .await;
        assert_eq!(killed.content[0].text, format!("Killed {}.", ids[1]));
        assert!(!crate::monitor_state_dir::monitor_state_dir(dir, "mon_by_runtime").exists());
        assert!(
            manager
                .lock()
                .unwrap()
                .get(&ids[0])
                .unwrap()
                .exited()
                .unwrap()
        );
        // Without a session state dir (print/json mode) the kill still succeeds.
        crate::manager::teardown_shared(&manager).await.unwrap();
    }
    #[tokio::test]
    async fn file_watch_is_killed_through_the_registry_and_all_counts_files_and_terminals() {
        let (manager, monitors, terminal) = shared_fixture();
        let dir = terminal.path();
        let (watch, monitor_id) = monitors
            .lock()
            .unwrap()
            .register_file(
                "artifact",
                &dir.join("artifact"),
                crate::terminal_manifest_model::FileEvent::Create,
                60_000,
            )
            .unwrap();
        manager.lock().unwrap().bind_monitor_id(&monitor_id, &watch);
        crate::monitor_state_dir::ensure_monitor_state_dir_sync(dir, &monitor_id).unwrap();
        let killed =
            execute_kill_bash_with_monitors(&manager, &monitors, Some(dir), Some(&watch), false)
                .await;
        assert_eq!(killed.content[0].text, format!("Killed {watch}."));
        assert!(monitors.lock().unwrap().snapshot().is_empty());
        assert!(!crate::monitor_state_dir::monitor_state_dir(dir, &monitor_id).exists());
        // A killed watch is gone: a second kill reports it missing.
        let again =
            execute_kill_bash_with_monitors(&manager, &monitors, Some(dir), Some(&watch), false)
                .await;
        assert_eq!(again.is_error, Some(true));
        assert_eq!(
            again.content[0].text,
            format!("No terminal session found with id: {watch}")
        );

        let (second, second_monitor) = monitors
            .lock()
            .unwrap()
            .register_file(
                "second",
                &dir.join("second"),
                crate::terminal_manifest_model::FileEvent::Create,
                60_000,
            )
            .unwrap();
        crate::monitor_state_dir::ensure_monitor_state_dir_sync(dir, &second_monitor).unwrap();
        manager
            .lock()
            .unwrap()
            .create("read", crate::shared::test_sh_options("read value"))
            .unwrap();
        let all = execute_kill_bash_with_monitors(&manager, &monitors, Some(dir), None, true).await;
        assert_eq!(all.content[0].text, "Killed 2 session(s).");
        assert!(monitors.lock().unwrap().snapshot().is_empty());
        assert_eq!(manager.lock().unwrap().size(), 0);
        assert!(!crate::monitor_state_dir::monitor_state_dir(dir, &second_monitor).exists());
        assert_eq!(manager.lock().unwrap().resolve_id(&second_monitor), None);
        let _ = second;
        let missing = execute_kill_bash_with_monitors(&manager, &monitors, None, None, false).await;
        assert_eq!(
            missing.content[0].text,
            "Provide `bash_id` or set `all:true`."
        );
        let empty =
            execute_kill_bash_with_monitors(&manager, &monitors, None, Some(""), false).await;
        assert_eq!(empty.is_error, Some(true));
    }
    /// kill-bash.ts `stopRpc` / `stopAllRpc`: an rpc watch is killed by its runtime id and by
    /// `all`, which counts it with the terminals and file watches.
    #[tokio::test]
    async fn rpc_watches_are_killed_by_id_and_counted_by_all() {
        let (manager, monitors, terminal) = shared_fixture();
        let arm = |monitor_id: &str| {
            let source = monitors.lock().unwrap().rpc_source();
            let (id, _, _start) = source
                .arm(crate::rpc_monitor_source::RegisterRpcMonitorOptions {
                    description: "kids".into(),
                    target: crate::rpc_monitor_targets::RpcTarget::All,
                    target_text: "all".into(),
                    events: crate::rpc_monitor_targets::RpcEvents::Kinds(vec![
                        "session_status".into(),
                    ]),
                    exclude: vec![],
                    filter: None,
                    persistent: true,
                    timeout_ms: None,
                    expires_at: None,
                    monitor_id: Some(monitor_id.to_owned()),
                    delivery_paused: false,
                    agent_dir: terminal.path().into(),
                    endpoints: Some(std::sync::Arc::new(
                        || -> crate::rpc_monitor_watch::BoxFuture<Vec<String>> {
                            Box::pin(async { vec![] })
                        },
                    )),
                    opener: None,
                    restored_from: None,
                    on_checkpoint: None,
                    remote: None,
                    ended: None,
                })
                .unwrap();
            id
        };
        let first = arm("mon_RPCKILL00000001");
        let killed = execute_kill_bash_with_monitors(
            &manager,
            &monitors,
            Some(terminal.path()),
            Some(&first),
            false,
        )
        .await;
        assert_eq!(killed.content[0].text, format!("Killed {first}."));
        assert!(monitors.lock().unwrap().snapshot().is_empty());
        arm("mon_RPCKILL00000002");
        let all =
            execute_kill_bash_with_monitors(&manager, &monitors, Some(terminal.path()), None, true)
                .await;
        assert_eq!(all.content[0].text, "Killed 1 session(s).");
        assert!(monitors.lock().unwrap().snapshot().is_empty());
    }
    #[tokio::test]
    async fn command_watch_is_killed_by_monitor_id_when_process_is_dead_or_evicted() {
        let (manager, monitors, terminal) = shared_fixture();
        let monitor_id = "mon_DEADPROCESS001";
        // Directly seed a command monitor record into the registry simulating an evicted/dead process.
        let entry = crate::monitor_registry::MonitorSnapshotEntry {
            id: "bash_dead_99".into(),
            monitor_id: Some(monitor_id.to_owned()),
            description: "dead watch".into(),
            ..Default::default()
        };
        let record = crate::monitor_registry::CommandMonitor::new(entry, None);
        monitors
            .lock()
            .unwrap()
            .seed_command_for_test("bash_dead_99", record);
        crate::monitor_state_dir::ensure_monitor_state_dir_sync(terminal.path(), monitor_id)
            .unwrap();
        assert_eq!(monitors.lock().unwrap().snapshot().len(), 1);

        let killed = execute_kill_bash_with_monitors(
            &manager,
            &monitors,
            Some(terminal.path()),
            Some(monitor_id),
            false,
        )
        .await;
        assert_eq!(killed.content[0].text, format!("Killed {monitor_id}."));
        assert!(monitors.lock().unwrap().snapshot().is_empty());
        assert!(!crate::monitor_state_dir::monitor_state_dir(terminal.path(), monitor_id).exists());
    }
    #[test]
    fn stable_monitor_id_kills_live_runtime_and_all_clears_bindings() {
        let mut manager = TerminalManager::default();
        let id = manager
            .create("read", crate::shared::test_sh_options("read value"))
            .unwrap();
        manager.bind_monitor_id("mon_saved", &id);
        assert_eq!(
            execute_kill_bash(&mut manager, None, false).is_error,
            Some(true)
        );
        assert_eq!(
            execute_kill_bash(&mut manager, Some("missing"), false).is_error,
            Some(true)
        );
        assert_eq!(
            execute_kill_bash(&mut manager, Some("mon_saved"), false).is_error,
            None
        );
        assert!(manager.get(&id).unwrap().exited().unwrap());
        assert_eq!(manager.active_size().unwrap(), 0);
        assert_eq!(execute_kill_bash(&mut manager, None, true).is_error, None);
        assert_eq!(manager.size(), 0);
        assert_eq!(manager.resolve_id("mon_saved"), None);
    }
    #[tokio::test]
    async fn shared_kill_awaits_stop_without_holding_the_manager_lock() {
        let manager = std::sync::Arc::new(std::sync::Mutex::new(TerminalManager::default()));
        let id = manager
            .lock()
            .unwrap()
            .create("read", crate::shared::test_sh_options("read value"))
            .unwrap();
        manager.lock().unwrap().bind_monitor_id("mon_saved", &id);
        assert_eq!(
            execute_kill_bash_shared(&manager, Some("missing"), false)
                .await
                .is_error,
            Some(true)
        );
        assert_eq!(
            execute_kill_bash_shared(&manager, Some("mon_saved"), false)
                .await
                .is_error,
            None
        );
        assert!(manager.lock().unwrap().get(&id).unwrap().exited().unwrap());
        assert_eq!(
            execute_kill_bash_shared(&manager, None, true)
                .await
                .is_error,
            None
        );
        assert_eq!(manager.lock().unwrap().size(), 0);
    }
    #[tokio::test]
    async fn shared_kill_recovers_a_poisoned_manager() {
        let manager = std::sync::Arc::new(std::sync::Mutex::new(TerminalManager::default()));
        let id = manager
            .lock()
            .unwrap()
            .create(
                "read",
                crate::shared::test_sh_options("printf 'kill-ready\\n'; read value"),
            )
            .unwrap();
        let (mut exit, mut observed, mut output) = {
            let mut manager = manager.lock().unwrap();
            let runtime = manager.get(&id).unwrap();
            let (history, output) = runtime.subscribe_output().unwrap();
            (runtime.subscribe_exit(), history, output)
        };
        // A spawned PID does not prove that ConPTY's startup handshake and the shell's
        // initialization have finished. Kill only after observing the live shell, not
        // while its terminal is still starting. History and future output are atomic.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !observed.contains("kill-ready") {
                observed.push_str(&output.recv().await.expect("shell ready output"));
            }
        })
        .await
        .unwrap();
        let poisoner = manager.clone();
        assert!(
            std::thread::spawn(move || {
                let _guard = poisoner.lock().unwrap();
                panic!("poison the manager");
            })
            .join()
            .is_err()
        );
        assert!(manager.is_poisoned());
        assert_eq!(
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                execute_kill_bash_shared(&manager, Some(&id), false)
            )
            .await
            .unwrap()
            .is_error,
            None
        );
        let settled = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            exit.wait_for(Option::is_some),
        )
        .await
        .unwrap()
        .unwrap()
        .clone()
        .unwrap()
        .unwrap();
        assert!(settled.cancelled);
        assert_eq!(
            execute_kill_bash_shared(&manager, None, true)
                .await
                .is_error,
            None
        );
        assert_eq!(
            manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .size(),
            0
        );
    }
    /// kill-bash.ts stops the runtime after the file/rpc watch, so killing a command watch by its
    /// stable `mon_` id ends the watched process; releasing the record is never the whole kill.
    #[tokio::test]
    async fn live_command_watch_is_killed_by_its_monitor_id() {
        let (manager, monitors, terminal) = shared_fixture();
        let monitor_id = "mon_LIVEPROCESS001";
        let id = manager
            .lock()
            .unwrap()
            .create("read", crate::shared::test_sh_options("read value"))
            .unwrap();
        {
            let mut manager = manager.lock().unwrap();
            let entry = crate::monitor_registry::MonitorSnapshotEntry {
                id: id.clone(),
                monitor_id: Some(monitor_id.to_owned()),
                description: "live watch".into(),
                ..Default::default()
            };
            let record = crate::monitor_registry::CommandMonitor::new(entry, None);
            monitors
                .lock()
                .unwrap()
                .register(manager.get(&id).unwrap(), record)
                .unwrap();
            manager.bind_monitor_id(monitor_id, &id);
        }
        let mut exit = manager.lock().unwrap().get(&id).unwrap().subscribe_exit();
        let mut state = monitors.lock().unwrap().subscribe_state();
        crate::monitor_state_dir::ensure_monitor_state_dir_sync(terminal.path(), monitor_id)
            .unwrap();
        assert_eq!(monitors.lock().unwrap().snapshot().len(), 1);

        let killed = execute_kill_bash_with_monitors(
            &manager,
            &monitors,
            Some(terminal.path()),
            Some(monitor_id),
            false,
        )
        .await;
        assert_eq!(killed.content[0].text, format!("Killed {monitor_id}."));
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            exit.wait_for(Option::is_some),
        )
        .await
        .expect("the killed command's process must exit")
        .unwrap();
        assert!(manager.lock().unwrap().get(&id).unwrap().exited().unwrap());
        // The exit watcher releases the record; await that exact transition instead of assuming
        // it already ran when the kill returned.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            state.wait_for(Vec::is_empty),
        )
        .await
        .expect("the killed watch must leave the registry snapshot")
        .unwrap();
        assert!(!crate::monitor_state_dir::monitor_state_dir(terminal.path(), monitor_id).exists());
    }
    /// kill-bash.ts counts `terminalCount + fileCount + rpcCount`: a command watch is one of the
    /// terminal sessions, so `all` never reports the same session twice.
    #[tokio::test]
    async fn all_kill_counts_a_monitored_session_once() {
        let (manager, monitors, terminal) = shared_fixture();
        let monitor_id = "mon_COUNTOUNCE0001";
        let id = manager
            .lock()
            .unwrap()
            .create("read", crate::shared::test_sh_options("read value"))
            .unwrap();
        {
            let mut manager = manager.lock().unwrap();
            let entry = crate::monitor_registry::MonitorSnapshotEntry {
                id: id.clone(),
                monitor_id: Some(monitor_id.to_owned()),
                description: "counted watch".into(),
                ..Default::default()
            };
            let record = crate::monitor_registry::CommandMonitor::new(entry, None);
            monitors
                .lock()
                .unwrap()
                .register(manager.get(&id).unwrap(), record)
                .unwrap();
            manager.bind_monitor_id(monitor_id, &id);
        }
        assert_eq!(manager.lock().unwrap().size(), 1);
        assert_eq!(monitors.lock().unwrap().snapshot().len(), 1);

        let all =
            execute_kill_bash_with_monitors(&manager, &monitors, Some(terminal.path()), None, true)
                .await;
        assert_eq!(all.content[0].text, "Killed 1 session(s).");
        assert_eq!(manager.lock().unwrap().size(), 0);
        assert!(monitors.lock().unwrap().snapshot().is_empty());
    }
    /// senpi#2883: a monitor whose state dir cannot be removed is still killed, and the result
    /// says so instead of reporting a bare "Killed".
    #[tokio::test]
    async fn a_monitor_state_dir_that_cannot_be_removed_is_reported_after_the_kill() {
        let (manager, monitors, terminal) = shared_fixture();
        let monitor_id = "mon_LEFTOVERSTATE01";
        let entry = crate::monitor_registry::MonitorSnapshotEntry {
            id: "bash_dead_leftover".into(),
            monitor_id: Some(monitor_id.to_owned()),
            description: "dead watch".into(),
            ..Default::default()
        };
        let record = crate::monitor_registry::CommandMonitor::new(entry, None);
        monitors
            .lock()
            .unwrap()
            .seed_command_for_test("bash_dead_leftover", record);
        let state_dir = crate::monitor_state_dir::monitor_state_dir(terminal.path(), monitor_id);
        std::fs::create_dir_all(state_dir.parent().unwrap()).unwrap();
        // A plain file where the directory belongs makes the removal fail every time.
        std::fs::write(&state_dir, b"not a directory").unwrap();

        let killed = execute_kill_bash_with_monitors(
            &manager,
            &monitors,
            Some(terminal.path()),
            Some(monitor_id),
            false,
        )
        .await;
        let text = &killed.content[0].text;
        assert!(text.starts_with(&format!("Killed {monitor_id}.\n- {monitor_id}: stopped, but its state dir could not be removed: ")), "{text}");
        assert!(text.contains(&state_dir.display().to_string()), "{text}");
        assert_eq!(killed.is_error, None);
        assert!(monitors.lock().unwrap().snapshot().is_empty());
    }
    /// senpi#9454: a stop that could not account for every program names the shell pid and command,
    /// and the result still reports the session as killed.
    #[tokio::test]
    async fn a_stop_that_may_leave_programs_reports_the_pid_and_command() {
        let (manager, monitors, terminal) = shared_fixture();
        let id = manager
            .lock()
            .unwrap()
            .create("may-leave", crate::shared::test_sh_options("read value"))
            .unwrap();
        let (pid, command) = {
            let mut manager = manager.lock().unwrap();
            let runtime = manager.get(&id).unwrap();
            runtime.doubt_stop_for_test("listing the running programs failed");
            (runtime.pid(), runtime.command.clone())
        };
        let killed = execute_kill_bash_with_monitors(
            &manager,
            &monitors,
            Some(terminal.path()),
            Some(&id),
            false,
        )
        .await;
        assert_eq!(killed.is_error, None);
        let expected = format!(
            "Killed {id}. Programs it started may still be running: its shell (process id {}) was ended, but senpi could not look for the programs that shell started, or could not end them (listing the running programs failed). The command was: {command}",
            pid.unwrap()
        );
        assert_eq!(killed.content[0].text, expected);
    }
    /// senpi#9454: `all` reports every torn-down session whose programs may remain, each named.
    #[tokio::test]
    async fn an_all_kill_reports_programs_that_may_remain() {
        let (manager, monitors, terminal) = shared_fixture();
        let id = manager
            .lock()
            .unwrap()
            .create("may-leave", crate::shared::test_sh_options("read value"))
            .unwrap();
        let (pid, command) = {
            let mut manager = manager.lock().unwrap();
            let runtime = manager.get(&id).unwrap();
            runtime.doubt_stop_for_test("listing the running programs failed");
            (runtime.pid(), runtime.command.clone())
        };
        let all =
            execute_kill_bash_with_monitors(&manager, &monitors, Some(terminal.path()), None, true)
                .await;
        assert_eq!(all.is_error, None);
        assert_eq!(
            all.content[0].text,
            format!(
                "Killed 1 session(s).\n- {id}: Programs it started may still be running: its shell (process id {}) was ended, but senpi could not look for the programs that shell started, or could not end them (listing the running programs failed). The command was: {command}",
                pid.unwrap()
            )
        );
    }
}
