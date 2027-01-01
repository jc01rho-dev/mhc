//! The shell policy on the paths that really start a PTY command: the bash tool (gated, as on the tool child), monitors
//! and restored monitors. The sandbox cases are skipped where the platform tool is missing, except on CI
//! (`MHC_REQUIRE_SANDBOX_TEST=1`).
use crate::manager::TerminalManager;
use crate::monitor_registry::MonitorRegistry;
use crate::restore::RestoreOutcome;
use crate::settings::{ShellPolicy, TERMINAL_SETTINGS_DEFAULTS};
use crate::tools::context::{
    TerminalBarrierFuture, TerminalChildLaunch, TerminalLaunchBarrier, TerminalLaunchSession,
};
use maho_tools::definition::ToolCall;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
const BOUND: Duration = Duration::from_secs(30);

/// A secret-looking name the bash launch leaves out of its environment map.
#[cfg(unix)]
const PROBE: &str = "MAHO_FAKE_INHERITED_TOKEN";

struct Admitting;
impl TerminalLaunchBarrier for Admitting {
    fn admit(&self, _session: TerminalLaunchSession) -> TerminalBarrierFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}

async fn bash(
    manager: &Arc<Mutex<TerminalManager>>,
    policy: &ShellPolicy,
    cwd: &Path,
    command: &str,
) -> Result<String, String> {
    let launch = TerminalChildLaunch {
        barrier: Arc::new(Admitting),
        env: maho_support::env_vars().collect(),
        non_utf8_env: Vec::new(),
        cwd: cwd.to_path_buf(),
    };
    let result = crate::tools::bash::execute_configured_bash_with_launch(
        manager.clone(),
        ToolCall {
            id: "call",
            params: json!({"command": command, "timeout": 30}),
            signal: Default::default(),
            on_update: None,
            context: None,
        },
        None,
        &TERMINAL_SETTINGS_DEFAULTS,
        policy,
        Some(&launch),
    )
    .await?;
    Ok(result
        .content
        .iter()
        .map(|part| part.text.as_str())
        .collect())
}

fn monitor(
    manager: &mut TerminalManager,
    registry: &mut MonitorRegistry,
    policy: &ShellPolicy,
    cwd: &Path,
    command: &str,
) -> Result<(String, String), String> {
    let result = crate::tools::monitor::execute_configured_monitor(
        manager,
        registry,
        &json!({"description": "probe", "command": command}),
        cwd,
        None,
        policy,
        &TERMINAL_SETTINGS_DEFAULTS,
    );
    if result.is_error == Some(true) {
        return Err(result
            .content
            .iter()
            .map(|part| part.text.as_str())
            .collect());
    }
    let detail = |key: &str| {
        result
            .details
            .as_ref()
            .and_then(|details| details.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("no {key}"))
    };
    Ok((detail("bash_id")?, detail("monitor_id")?))
}

fn restore(
    manager: &mut TerminalManager,
    policy: &ShellPolicy,
    cwd: &Path,
    command: &str,
) -> (RestoreOutcome, Option<String>) {
    let saved = crate::restore::parse_terminal_manifest(
        &json!({"monitors":[{"monitorId":"mon_saved","sessionId":"s","description":"watch","runtimeKind":"command","durabilityClass":"restartable-command","command":command,"cwd":cwd,"createdAt":1,"expiresAt":null,"persistent":true,"suspended":false,"lastCheckpoint":null,"deliveryPaused":false,"fireWindow":{"startMs":1,"count":0}}],"backgroundSessions":[],"updatedAt":1}),
        "s",
    )
    .expect("manifest")
    .monitors
    .remove(0);
    let mut id = None;
    let outcome = crate::durable_command::restore_configured_command(
        &saved,
        manager,
        policy,
        &TERMINAL_SETTINGS_DEFAULTS,
        |restored, _, _| {
            id = Some(restored.to_owned());
            Ok(())
        },
    );
    (outcome, id)
}

#[cfg(unix)]
fn finished_output(manager: &mut TerminalManager, id: &str) -> String {
    let runtime = manager.get(id).expect("session");
    runtime.wait(BOUND).expect("exit");
    runtime.full_output().expect("output")
}

#[tokio::test]
async fn settings_that_cannot_be_loaded_start_no_session_on_any_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let policy = ShellPolicy {
        load_error: Some("broken".to_owned()),
        ..Default::default()
    };
    let shared = Arc::new(Mutex::new(TerminalManager::default()));
    let mut direct = TerminalManager::default();
    let mut registry = MonitorRegistry::new(|_| {});
    let refused = bash(&shared, &policy, dir.path(), "echo ran")
        .await
        .expect_err("bash");
    assert!(refused.starts_with("No command was run: "), "{refused}");
    let refused =
        monitor(&mut direct, &mut registry, &policy, dir.path(), "echo ran").expect_err("monitor");
    assert!(refused.starts_with("No command was run: "), "{refused}");
    assert_eq!(
        restore(&mut direct, &policy, dir.path(), "echo ran"),
        (RestoreOutcome::Lost, None)
    );
    assert_eq!(direct.active_size().expect("size"), 0);
    let shared = shared.lock().expect("manager");
    assert_eq!(shared.active_size().expect("size"), 0);
}

/// The launch's map is the child's whole environment, and it is built from the process environment: a secret in there
/// reaches the command only when the settings pass it through. The process environment cannot be written here (`unsafe_code = "deny"`), so a copy of this
/// test binary runs the body with the variable set.
#[cfg(unix)]
#[tokio::test]
async fn an_inherited_secret_reaches_no_pty_path() {
    if std::env::var_os(PROBE).is_none() {
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, path)| path);
        let run = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                &format!("{module}::an_inherited_secret_reaches_no_pty_path"),
            ])
            .env(PROBE, "inherited")
            .output()
            .expect("run");
        let report = String::from_utf8_lossy(&run.stdout);
        assert!(
            run.status.success() && report.contains("1 passed"),
            "{report}"
        );
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let command = format!("printf 'token:%s.' \"${{{PROBE}-unset}}\"");
    for (passthrough, expected) in [
        (Vec::new(), "token:unset."),
        (vec![PROBE.to_owned()], "token:inherited."),
    ] {
        let policy = ShellPolicy {
            env_passthrough: Some(passthrough),
            ..Default::default()
        };
        let shared = Arc::new(Mutex::new(TerminalManager::default()));
        let mut direct = TerminalManager::default();
        let mut registry = MonitorRegistry::new(|_| {});

        let text = bash(&shared, &policy, dir.path(), &command)
            .await
            .expect("bash");
        assert!(text.contains(expected), "bash: {text}");

        let (id, _) =
            monitor(&mut direct, &mut registry, &policy, dir.path(), &command).expect("monitor");
        let text = finished_output(&mut direct, &id);
        assert!(text.contains(expected), "monitor: {text}");

        let (_, id) = restore(&mut direct, &policy, dir.path(), &command);
        let text = finished_output(&mut direct, &id.expect("restored session"));
        assert!(text.contains(expected), "restore: {text}");

        direct.teardown().expect("teardown");
        crate::manager::teardown_shared(&shared)
            .await
            .expect("teardown");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Sandbox {
    _root: tempfile::TempDir,
    project: std::path::PathBuf,
    outside: std::path::PathBuf,
    policy: ShellPolicy,
}

/// `None` where the platform tool is missing, which CI does not allow.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sandbox() -> Option<Sandbox> {
    let tool = if cfg!(target_os = "linux") {
        "bwrap"
    } else {
        "sandbox-exec"
    };
    if maho_tools::bash_sandbox::find_in_path(tool).is_none() {
        assert!(
            std::env::var("MHC_REQUIRE_SANDBOX_TEST").as_deref() != Ok("1"),
            "{tool} is required for sandbox tests"
        );
        return None;
    }
    // Not under /tmp: bwrap replaces it, so the outside folder would vanish instead of refusing.
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/test-tmp");
    std::fs::create_dir_all(&base).expect("base");
    let root = tempfile::tempdir_in(&base).expect("root");
    let path = std::fs::canonicalize(root.path()).expect("canonical");
    let (project, outside) = (path.join("project"), path.join("outside"));
    std::fs::create_dir(&project).expect("project");
    std::fs::create_dir(&outside).expect("outside");
    let policy = ShellPolicy {
        sandbox: maho_tools::bash_sandbox::BashSandboxMode::Required,
        agent_dir: Some(path.join("agent")),
        ..Default::default()
    };
    Some(Sandbox {
        _root: root,
        project,
        outside,
        policy,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn every_pty_path_writes_only_inside_the_project() {
    let Some(sandbox) = sandbox() else {
        return;
    };
    let command = |name: &str| {
        format!(
            "echo x > inside-{name}; echo x > '{}/{name}'; printf done",
            sandbox.outside.display()
        )
    };
    let shared = Arc::new(Mutex::new(TerminalManager::default()));
    let mut direct = TerminalManager::default();
    let mut registry = MonitorRegistry::new(|_| {});

    let text = bash(&shared, &sandbox.policy, &sandbox.project, &command("bash"))
        .await
        .expect("bash");
    assert!(text.contains("done"), "bash: {text}");

    let (id, _) = monitor(
        &mut direct,
        &mut registry,
        &sandbox.policy,
        &sandbox.project,
        &command("monitor"),
    )
    .expect("monitor");
    let text = finished_output(&mut direct, &id);
    assert!(text.contains("done"), "monitor: {text}");

    let (_, id) = restore(
        &mut direct,
        &sandbox.policy,
        &sandbox.project,
        &command("restore"),
    );
    let text = finished_output(&mut direct, &id.expect("restored session"));
    assert!(text.contains("done"), "restore: {text}");

    for name in ["bash", "monitor", "restore"] {
        assert!(
            sandbox.project.join(format!("inside-{name}")).exists(),
            "{name}"
        );
        assert!(!sandbox.outside.join(name).exists(), "{name}");
    }
    direct.teardown().expect("teardown");
    crate::manager::teardown_shared(&shared)
        .await
        .expect("teardown");
}

/// `bwrap` never execs into the shell: it is the process the PTY reports for as long as the command runs, so it names
/// the session and it is what a later process has to recognise and reap.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_sandboxed_monitor_is_bwrap_to_its_session_id_and_the_orphan_reaper() {
    use crate::orphan_reaper::{
        KillTreeOptions, OwnerProbes, OwnerVerdict, ReapAction, confirm_owner, reap_before_respawn,
    };
    let Some(sandbox) = sandbox() else {
        return;
    };
    let mut manager = TerminalManager::default();
    let mut registry = MonitorRegistry::new(|_| {});
    let (id, monitor_id) = monitor(
        &mut manager,
        &mut registry,
        &sandbox.policy,
        &sandbox.project,
        "printf ready; read value",
    )
    .expect("monitor");
    assert_eq!(id, "bwrap_1");
    let (mut seen, mut output) = manager
        .get(&id)
        .expect("session")
        .subscribe_output()
        .expect("output");
    tokio::time::timeout(BOUND, async {
        while !seen.contains("ready") {
            seen.push_str(&output.recv().await.expect("output open"));
        }
    })
    .await
    .expect("ready");
    let identity = manager
        .get(&id)
        .expect("session")
        .identity()
        .expect("identity");
    let bwrap = maho_tools::bash_sandbox::find_in_path("bwrap").expect("bwrap");
    assert_eq!(
        std::fs::read_link(format!("/proc/{}/exe", identity.pid)).expect("exe"),
        std::fs::canonicalize(bwrap).expect("canonical bwrap")
    );
    assert_eq!(
        confirm_owner(&identity, Some(&monitor_id), &OwnerProbes::default()).await,
        OwnerVerdict::Confirmed
    );
    let reaped = reap_before_respawn(
        &identity,
        &monitor_id,
        &OwnerProbes::default(),
        &KillTreeOptions::default(),
    )
    .await
    .expect("reap");
    assert_eq!(reaped.action, ReapAction::Killed);
    manager
        .get(&id)
        .expect("session")
        .wait(BOUND)
        .expect("exit");
    manager.teardown().expect("teardown");
}

/// `--unshare-pid`: a child that left the command's session and group still ends with the sandbox. It holds the write
/// end of a FIFO, so the read ends only once it is gone.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn what_a_sandboxed_command_started_ends_with_it() {
    let Some(sandbox) = sandbox() else {
        return;
    };
    let fifo = sandbox.project.join("alive");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo");
    assert!(made.success());
    let (sender, ended) = tokio::sync::oneshot::channel();
    // A thread of its own: opening a FIFO blocks until a writer opens it, and a failure must not hold up the runtime.
    std::thread::spawn(move || {
        let _ = sender.send(std::fs::read_to_string(&fifo));
    });
    let shared = Arc::new(Mutex::new(TerminalManager::default()));
    bash(
        &shared,
        &sandbox.policy,
        &sandbox.project,
        "exec 3>alive; setsid sleep 120 </dev/null >/dev/null 2>&1 & echo started >&3",
    )
    .await
    .expect("bash");
    let read = tokio::time::timeout(BOUND, ended)
        .await
        .expect("the grandchild outlived the sandbox")
        .expect("reader")
        .expect("fifo");
    assert_eq!(read, "started\n");
    crate::manager::teardown_shared(&shared)
        .await
        .expect("teardown");
}
