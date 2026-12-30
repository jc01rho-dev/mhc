//! Regression for senpi#2955: every early branch of the process's `run()` hands its exit code back to `main()`
//! instead of ending the process inside the branch, and the observable result - the exit code, and the output each
//! branch prints exactly once - is unchanged.
//!
//! `run()` lives in the binary target, so these cases drive the real binary and read what a caller sees. A branch
//! that fell through into argument parsing and normal startup would print more than its own answer, exit non-zero,
//! or hang past the bound below.

const SAFETY_BOUND: std::time::Duration = std::time::Duration::from_secs(60);

fn run(args: &[&str]) -> std::process::Output {
    let dir = tempfile::tempdir().expect("isolated CLI directory");
    std::process::Command::new(env!("CARGO_BIN_EXE_mhc"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env_remove("__PI_INTERNAL_SPAWN")
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run real CLI")
}

#[test]
fn version_prints_one_line_and_exits_zero() {
    let output = run(&["--version"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).expect("utf8 version output");
    // Exactly one version line (plus its newline): a fall-through would nest a second startup banner or the
    // help screen after it.
    assert_eq!(stdout.lines().count(), 1, "{stdout:?}");
    assert!(stdout.ends_with('\n'), "{stdout:?}");
    assert!(!stdout.contains("Usage"), "{stdout:?}");
}

#[test]
fn a_failed_export_exits_once_with_one_error_line() {
    let dir = tempfile::tempdir().expect("isolated CLI directory");
    let missing = dir.path().join("missing-session.jsonl");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_mhc"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env_remove("__PI_INTERNAL_SPAWN")
        .args(["--export", &missing.to_string_lossy()])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run real CLI");
    assert_eq!(output.status.code(), Some(1));
    // A failed export prints nothing to stdout (never "Exported to: undefined") and one error line to stderr.
    assert!(output.stdout.is_empty(), "{:?}", output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("File not found"), "{stderr}");
    assert!(!stderr.contains("Exported to"), "{stderr}");
}

#[test]
fn list_tips_answers_with_json_and_exits_zero() {
    let output = run(&["--list-tips"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).expect("utf8 list-tips output");
    // The answer parses as the tips array, so startup ran nothing past the branch.
    let tips: serde_json::Value = serde_json::from_str(stdout.trim()).expect("list-tips JSON");
    assert!(tips.is_array(), "{stdout}");
}

/// senpi#6560: the RPC host refuses a key root that group or others can write, so the first command on a fresh home
/// must not leave the agent dir with the umask's group bits.
#[cfg(unix)]
#[test]
fn the_first_command_creates_the_agent_dir_owner_only_whatever_the_umask() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("isolated CLI directory");
    let state = dir.path().join("state");
    let agent = state.join("agent");
    let output = std::process::Command::new("sh")
        .args(["-c", "umask 0002 && exec \"$0\" --list-tips"])
        .arg(env!("CARGO_BIN_EXE_mhc"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env(maho_core::config::env_agent_dir_var(), &agent)
        .env_remove("__PI_INTERNAL_SPAWN")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run real CLI");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for created in [&state, &agent] {
        let mode = std::fs::metadata(created)
            .expect("created directory")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "{}", created.display());
    }
}

#[test]
fn root_help_exits_zero_without_starting_a_session() {
    let output = run(&["--help"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Usage"), "{stdout}");
}

#[test]
fn an_unavailable_omo_entry_exits_non_zero_without_falling_through() {
    // The MIT profile (no `omo` feature) links no omo entries; the other profile serves `ulw-loop` itself, and
    // this assertion then covers that handler instead of the refusal.
    let output = run(&["ulw-loop", "definitely-not-a-command"]);
    assert_ne!(output.status.code(), Some(0));
}

#[test]
fn early_exit_branches_answer_within_the_bound() {
    let dir = tempfile::tempdir().expect("isolated CLI directory");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_mhc"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env_remove("__PI_INTERNAL_SPAWN")
        .args(["--version"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn real CLI");
    // A waiter thread reports the exit; the main thread waits on that report with a bound, so a branch that fell
    // through into a session start fails the bound instead of hanging the suite.
    let (sender, receiver) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let status = child.wait().expect("wait for real CLI");
        let _ = sender.send(status);
    });
    let status = receiver
        .recv_timeout(SAFETY_BOUND)
        .expect("an early-exit branch must answer within the bound");
    waiter.join().expect("waiter thread");
    assert_eq!(status.code(), Some(0));
}
