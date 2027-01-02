use super::{PtySession, PtySessionOptions};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

#[cfg(unix)]
#[test]
fn pty_session_streams_raw_bytes_and_exit_code() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("printf 'hello-stream\\n'"),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    let exit = session.wait().unwrap();
    assert_eq!(exit.exit_code, Some(0));
    assert!(!exit.cancelled);
    assert!(!exit.timed_out);
    assert_eq!(
        String::from_utf8_lossy(&output.lock().unwrap()).as_ref(),
        "hello-stream\r\n"
    );
}

#[cfg(unix)]
struct HeldOutputDir {
    dir: std::path::PathBuf,
    keep: String,
}

#[cfg(unix)]
impl Drop for HeldOutputDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.keep);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The program holds the terminal's output after the shell has ended. The session has to report the exit, deliver nothing
/// after it, and leave the program running, which touches `alive` until its file is gone.
#[cfg(unix)]
fn assert_exit_beside_a_program_that_holds_the_output(name: &str, start: &str) {
    let dir = std::env::temp_dir().join(format!("maho-pty-held-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = |file: &str| dir.join(file).display().to_string();
    let (keep, alive, work_script) = (path("keep"), path("alive"), path("work.sh"));
    let cleanup = HeldOutputDir {
        dir: dir.clone(),
        keep: keep.clone(),
    };
    std::fs::write(
        &work_script,
        format!(
            "i=0\nwhile [ -e '{keep}' ] && [ \"$i\" -lt 400 ]; do\n  i=$((i+1))\n  echo late\n  echo x >> '{alive}'\n  sleep 0.05\ndone\n"
        ),
    )
    .unwrap();
    std::fs::write(&keep, "").unwrap();
    let script = format!(
        "{} while [ ! -s '{alive}' ]; do sleep 0.02; done; echo done; exit 3",
        start.replace("WORK", &format!("sh '{work_script}'"))
    );
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(PtySessionOptions::new("sh").arg("-c").arg(script), move |chunk| {
        seen.lock().unwrap().extend_from_slice(chunk);
    })
    .unwrap();
    let waiter = session.wait_in_background().unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || done_tx.send(waiter.join().unwrap()).unwrap());
    let exit = done_rx.recv_timeout(Duration::from_secs(20));
    let at_exit = output.lock().unwrap().len();
    let written = || std::fs::metadata(&alive).map(|file| file.len()).unwrap_or(0);
    let before = written();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while written() < before + 10 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let after = written();
    drop(cleanup);
    let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();

    let exit = exit.expect("the terminal never reported its exit").unwrap();
    assert_eq!(exit.exit_code, Some(3));
    assert!(text.contains("done"), "output of the shell was lost: {text}");
    assert_eq!(text.len(), at_exit, "output came after the exit");
    assert!(
        after >= before + 10,
        "the program that let go of the shell was ended"
    );
}

#[cfg(unix)]
#[test]
fn a_shell_that_exits_is_reported_beside_a_program_that_ignores_the_hangup() {
    assert_exit_beside_a_program_that_holds_the_output("hup", "(trap '' HUP; WORK) &");
}

#[cfg(target_os = "linux")]
#[test]
fn a_shell_that_exits_is_reported_beside_a_program_in_its_own_session() {
    assert_exit_beside_a_program_that_holds_the_output(
        "setsid",
        "export BODY=\"WORK\"; setsid sh -c \"$BODY\" &",
    );
}

#[test]
fn background_wait_does_not_complete_before_reader_drain() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let reader_gate = Arc::new((Mutex::new(false), Condvar::new()));
    let callback_gate = Arc::clone(&reader_gate);
    let (reader_started_tx, reader_started_rx) = mpsc::channel();
    let mut session = PtySession::start(fast_exit_command(), move |chunk| {
        reader_started_tx.send(()).unwrap();
        let (lock, ready) = &*callback_gate;
        let mut released = lock.lock().unwrap();
        while !*released {
            released = ready.wait(released).unwrap();
        }
        seen.lock().unwrap().extend_from_slice(chunk);
    })
    .unwrap();

    reader_started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let waiter = session.wait_in_background().unwrap();
    let (wait_done_tx, wait_done_rx) = mpsc::channel();
    std::thread::spawn(move || wait_done_tx.send(waiter.join().unwrap()).unwrap());

    let early_result = wait_done_rx.recv_timeout(Duration::from_millis(100));
    let completed_before_drain = early_result.is_ok();
    let (lock, ready) = &*reader_gate;
    *lock.lock().unwrap() = true;
    ready.notify_one();

    let exit = match early_result {
        Ok(result) => result.unwrap(),
        Err(mpsc::RecvTimeoutError::Timeout) => wait_done_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap(),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("background wait channel disconnected"),
    };

    assert!(
        !completed_before_drain,
        "background wait completed before the reader callback drained final output"
    );
    assert_eq!(exit.exit_code, Some(0));
    assert!(String::from_utf8_lossy(&output.lock().unwrap()).contains("fast-exit-final-output"));
}

#[cfg(unix)]
fn fast_exit_command() -> PtySessionOptions {
    PtySessionOptions::new("sh")
        .arg("-lc")
        .arg("printf fast-exit-final-output")
}

#[cfg(windows)]
fn fast_exit_command() -> PtySessionOptions {
    PtySessionOptions::new("cmd.exe")
        .arg("/d")
        .arg("/q")
        .arg("/c")
        .arg("echo fast-exit-final-output")
        .timeout(Duration::from_secs(120))
}

#[test]
fn pty_session_reports_nonexistent_command_error() {
    let result = PtySession::start(
        PtySessionOptions::new("__senpi_missing_command_for_pty_test__"),
        |_| {},
    );

    assert!(result.is_err());
}

/// A folder path that existed and was deleted, as when a project is removed under a running mhc.
fn deleted_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("maho-pty-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::remove_dir(&dir).unwrap();
    dir
}

#[test]
fn pty_session_refuses_a_deleted_cwd() {
    let cwd = deleted_dir("deleted-cwd");

    let error = PtySession::start(fast_exit_command().cwd(&cwd), |_| {})
        .err()
        .expect("a deleted cwd must not start the command");

    assert_eq!(
        error.to_string(),
        format!(
            "Working directory does not exist: {}\nCannot execute bash commands.",
            cwd.display()
        )
    );
}

/// The folder can vanish after `PtySession::start` checked it, so the spawn itself must fail too
/// instead of falling back to the home directory.
#[test]
fn spawn_does_not_replace_a_missing_cwd_with_home() {
    let options = fast_exit_command();
    let mut command = portable_pty::CommandBuilder::new(&options.command);
    command.args(&options.args);
    command.env("HOME", std::env::temp_dir());
    command.env("USERPROFILE", std::env::temp_dir());
    command.cwd(deleted_dir("spawn-cwd"));
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .unwrap();

    assert!(
        pair.slave.spawn_command(command).is_err(),
        "the command ran outside the requested cwd"
    );
}

#[cfg(unix)]
#[test]
fn pty_session_runs_in_the_requested_cwd() {
    let cwd = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("maho-pty-cwd-{}", std::process::id()));
    std::fs::create_dir_all(&cwd).unwrap();
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(PtySessionOptions::new("pwd").cwd(&cwd), move |chunk| {
        seen.lock().unwrap().extend_from_slice(chunk)
    })
    .unwrap();

    let exit = session.wait().unwrap();
    std::fs::remove_dir(&cwd).unwrap();

    assert_eq!(exit.exit_code, Some(0));
    assert_eq!(
        String::from_utf8_lossy(&output.lock().unwrap()),
        format!("{}\r\n", cwd.display())
    );
}

#[cfg(unix)]
#[test]
fn exact_env_child_sees_only_the_supplied_variables() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(
        PtySessionOptions::new("/usr/bin/env")
            .env("MAHO_PTY_EXACT", "yes")
            .exact_env(),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    assert_eq!(session.wait().unwrap().exit_code, Some(0));
    // Neither PATH from this process nor a synthesized SHELL reaches the child.
    assert_eq!(
        String::from_utf8_lossy(&output.lock().unwrap()),
        "MAHO_PTY_EXACT=yes\r\n"
    );
}

#[cfg(unix)]
#[test]
fn a_value_that_is_not_utf8_reaches_the_child_and_the_text_environment_wins() {
    use std::os::unix::ffi::OsStringExt;
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut options = PtySessionOptions::new("/bin/sh")
        .arg("-c")
        .arg("printf '%s|%s' \"$DATA\" \"$BOTH\"")
        .env("BOTH", "text")
        .exact_env();
    options.non_utf8_env = ["DATA", "BOTH"]
        .map(|name| {
            (
                name.to_owned(),
                std::ffi::OsString::from_vec(b"/d/caf\xe9".to_vec()),
            )
        })
        .into();
    let mut session = PtySession::start(options, move |chunk| {
        seen.lock().unwrap().extend_from_slice(chunk)
    })
    .unwrap();

    assert_eq!(session.wait().unwrap().exit_code, Some(0));
    assert_eq!(output.lock().unwrap().as_slice(), b"/d/caf\xe9|text");
}

/// `NUMBER_OF_PROCESSORS` is stored in the machine's registry environment on every Windows, so it
/// comes back through the registry merge unless the environment is exact.
#[cfg(windows)]
#[test]
fn exact_env_child_does_not_get_registry_variables() {
    let system_root = std::env::var("SystemRoot").unwrap();
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(
        PtySessionOptions::new(format!("{system_root}\\System32\\cmd.exe"))
            .arg("/d")
            .arg("/q")
            .arg("/c")
            .arg("set")
            .env("SystemRoot", &system_root)
            .env("MAHO_PTY_EXACT", "yes")
            .exact_env()
            .timeout(Duration::from_secs(120)),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    assert_eq!(session.wait().unwrap().exit_code, Some(0));
    let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
    assert!(text.contains("MAHO_PTY_EXACT=yes"), "{text:?}");
    assert!(!text.contains("NUMBER_OF_PROCESSORS="), "{text:?}");
}

#[cfg(unix)]
#[test]
fn pty_session_times_out_hung_command() {
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("sleep 30")
            .timeout(Duration::from_millis(100)),
        |_| {},
    )
    .unwrap();

    let exit = session.wait().unwrap();
    assert!(exit.cancelled);
    assert!(exit.timed_out);
}

#[cfg(unix)]
#[test]
fn background_wait_retains_deadline_after_session_drop() {
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-c")
            .arg("exec cat")
            .timeout(Duration::from_secs(2)),
        |_| {},
    )
    .unwrap();
    let pid = session.pid().unwrap();
    let waiter = session.wait_in_background().unwrap();
    drop(session);

    let (tx, rx) = mpsc::channel();
    let observer = std::thread::spawn(move || tx.send(waiter.join()).unwrap());
    let result = rx.recv_timeout(Duration::from_secs(20));
    if result.is_err() {
        let _ = std::process::Command::new("kill")
            .arg("-KILL")
            .arg(pid.to_string())
            .status();
        if rx.recv_timeout(Duration::from_secs(5)).is_ok() {
            observer.join().unwrap();
        }
        panic!("background waiter did not finish");
    }
    let exit = result.unwrap().unwrap().unwrap();
    observer.join().unwrap();
    assert!(exit.timed_out);
    assert!(exit.cancelled);
}

/// The command's child keeps the console open after the shell exits; the session ends it through the Job Object and
/// still reports the shell's exit.
#[cfg(windows)]
#[test]
fn windows_pty_session_ends_a_program_that_holds_the_console() {
    let (started_tx, started_rx) = mpsc::channel();
    let mut transcript = Vec::new();
    let mut session = PtySession::start(
        PtySessionOptions::new("cmd.exe")
            .arg("/d")
            .arg("/q")
            .arg("/c")
            .arg("start /b ping -n 120 127.0.0.1")
            .timeout(Duration::from_secs(120)),
        move |chunk| {
            transcript.extend_from_slice(chunk);
            if String::from_utf8_lossy(&transcript).contains("127.0.0.1") {
                let _ = started_tx.send(());
            }
        },
    )
    .unwrap();
    started_rx.recv_timeout(Duration::from_secs(60)).unwrap();
    let shell = session.pid().unwrap();
    let ping = crate::process_tree_windows::process_table()
        .expect("the process table is readable")
        .into_iter()
        .find_map(|(pid, parent)| (parent == shell).then_some(pid))
        .expect("ping runs as a child of cmd.exe");
    let exit = session.wait().unwrap();
    assert_eq!(exit.exit_code, Some(0));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while crate::process_alive(ping) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !crate::process_alive(ping),
        "ping (pid {ping}) outlived the closed console"
    );
}

/// A kill ends the whole tree, not just the direct child: a grandchild still attached to the
/// pseudoconsole keeps the ConPTY output pipe open, which blocks the reader and the exit wait until
/// it ends on its own. The session stays open here, so ConPTY's close event cannot end it instead.
#[cfg(windows)]
#[test]
fn windows_pty_session_kill_terminates_the_grandchild() {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0;
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, milliseconds: u32) -> u32;
        fn CloseHandle(object: *mut std::ffi::c_void) -> i32;
    }
    let (started_tx, started_rx) = mpsc::channel();
    let mut transcript = Vec::new();
    let mut session = PtySession::start(
        PtySessionOptions::new("cmd.exe")
            .arg("/d")
            .arg("/q")
            .arg("/c")
            .arg("ping -n 120 127.0.0.1")
            .timeout(Duration::from_secs(120)),
        move |chunk| {
            transcript.extend_from_slice(chunk);
            if String::from_utf8_lossy(&transcript).contains("127.0.0.1") {
                let _ = started_tx.send(());
            }
        },
    )
    .unwrap();
    // ping printed its banner, so it is running as cmd's child.
    started_rx.recv_timeout(Duration::from_secs(60)).unwrap();
    let cmd = session.pid().unwrap();
    let ping = crate::process_tree_windows::process_table()
        .expect("the process table is readable")
        .into_iter()
        .find_map(|(pid, parent)| (parent == cmd).then_some(pid))
        .expect("ping runs as a child of cmd.exe");
    // SAFETY: OpenProcess takes plain integers; the handle is checked before use.
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, ping) };
    assert!(!handle.is_null());
    session.kill().unwrap();
    // SAFETY: `handle` is a live process handle opened with SYNCHRONIZE.
    let waited = unsafe { WaitForSingleObject(handle, 10_000) };
    // SAFETY: `handle` came from OpenProcess and is closed exactly once.
    unsafe { CloseHandle(handle) };
    assert_eq!(waited, WAIT_OBJECT_0, "ping (pid {ping}) outlived the kill");
    assert!(session.wait().unwrap().cancelled);
}

#[cfg(unix)]
#[test]
fn pty_session_writes_stdin_round_trip() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(PtySessionOptions::new("cat"), move |chunk| {
        seen.lock().unwrap().extend_from_slice(chunk);
    })
    .unwrap();

    session.write(b"cat-round-trip\n").unwrap();
    wait_until(Duration::from_secs(2), "cat-round-trip output", || {
        String::from_utf8_lossy(&output.lock().unwrap()).contains("cat-round-trip")
    });
    session.kill().unwrap();
    let _ = session.wait().unwrap();
    assert!(String::from_utf8_lossy(&output.lock().unwrap()).contains("cat-round-trip"));
}

#[cfg(unix)]
#[test]
fn pty_session_resizes_reported_terminal_size() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("sleep 0.2; stty size"),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    session.resize(101, 33).unwrap();
    let exit = session.wait().unwrap();
    assert_eq!(exit.exit_code, Some(0));
    assert!(String::from_utf8_lossy(&output.lock().unwrap()).contains("33 101"));
}

#[cfg(unix)]
#[test]
fn pty_session_sends_signal_to_process_group() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("trap 'echo got-term; exit 7' TERM; echo ready; sleep 30 & wait"),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    wait_until(Duration::from_secs(2), "ready output", || {
        String::from_utf8_lossy(&output.lock().unwrap()).contains("ready")
    });
    session.signal("term").unwrap();
    let exit = session.wait().unwrap();
    assert_eq!(exit.exit_code, Some(7));
    assert!(String::from_utf8_lossy(&output.lock().unwrap()).contains("got-term"));
}

#[cfg(unix)]
#[test]
fn pty_session_kill_removes_child_process_tree() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    let mut session = PtySession::start(
        PtySessionOptions::new("sh")
            .arg("-lc")
            .arg("sleep 30 & echo child=$!; wait"),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    let child_pid = wait_for_child_pid(&output);
    session.kill().unwrap();
    let exit = session.wait().unwrap();
    assert!(exit.cancelled);
    wait_until(Duration::from_secs(3), "child process exit", || {
        !process_exists(child_pid)
    });
    assert!(!process_exists(child_pid), "child pid {child_pid} still exists");
}

#[cfg(unix)]
#[test]
fn pty_session_write_after_exit_returns_benign_error() {
    let mut session = PtySession::start(PtySessionOptions::new("true"), |_| {}).unwrap();
    let exit = session.wait().unwrap();
    assert_eq!(exit.exit_code, Some(0));

    let error = session.write(b"late").unwrap_err();
    assert!(error.to_string().contains("closed"));
}

#[cfg(unix)]
fn wait_for_child_pid(output: &Arc<Mutex<Vec<u8>>>) -> u32 {
    let mut child_pid = None;
    wait_until(Duration::from_secs(2), "child pid output", || {
        let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
        child_pid = text
            .split_whitespace()
            .find_map(|part| part.strip_prefix("child=")?.parse().ok());
        child_pid.is_some()
    });
    child_pid.expect("child pid output")
}

#[cfg(windows)]
#[test]
fn windows_pty_session_writes_resizes_kills_and_reports_exit() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&output);
    // The timeout is only a hang guard: ConPTY startup on shared CI runners can take tens of
    // seconds, so it must stay far above the wait_until deadlines below.
    let mut session = PtySession::start(
        PtySessionOptions::new("cmd.exe")
            .arg("/d")
            .arg("/q")
            .timeout(Duration::from_secs(120)),
        move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
    )
    .unwrap();

    // Fail fast with forensics if anything below blocks (e.g. a reader-thread join that never
    // returns): abort well before the 45-minute CI job timeout so the run stays diagnostic.
    let watchdog_done = Arc::new(AtomicBool::new(false));
    spawn_windows_test_watchdog(
        Duration::from_secs(240),
        Arc::clone(&watchdog_done),
        Arc::clone(&output),
    );

    session.resize(100, 30).unwrap();
    // The session answers ConPTY's startup cursor-position query itself (see session.rs), so the
    // withheld prompt is released without the test standing in for a terminal. Just wait for it.
    windows_wait(
        &output,
        Duration::from_secs(60),
        "initial cmd.exe prompt",
        |text| text.contains('>'),
    );
    session.write(b"echo windows-pty-round-trip\r\n").unwrap();
    windows_wait(
        &output,
        Duration::from_secs(30),
        "windows-pty-round-trip output",
        |text| text.contains("windows-pty-round-trip"),
    );
    session.kill().unwrap();
    let exit = session.wait().unwrap();
    watchdog_done.store(true, Ordering::SeqCst);

    assert!(exit.cancelled);
    assert!(String::from_utf8_lossy(&output.lock().unwrap()).contains("windows-pty-round-trip"));
}

#[cfg(unix)]
fn wait_until(timeout: Duration, what: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(predicate(), "timed out after {timeout:?} waiting for {what}");
}

/// Wait until `ready` holds, or panic with forensic evidence (bytes received, lossy transcript, hex
/// head) on timeout so a Windows CI failure is diagnostic rather than opaque. ConPTY's startup
/// cursor-position query is answered by the session itself, so this only observes output.
#[cfg(windows)]
fn windows_wait(output: &Arc<Mutex<Vec<u8>>>, timeout: Duration, what: &str, ready: impl Fn(&str) -> bool) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
        if ready(&text) {
            return;
        }
        if std::time::Instant::now() >= deadline {
            let raw = output.lock().unwrap();
            panic!(
                "timed out after {timeout:?} waiting for {what}: received {} bytes; \
                 lossy={:?}; hex_head=[{}]",
                raw.len(),
                String::from_utf8_lossy(&raw),
                windows_hex_head(&raw, 256),
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
fn windows_hex_head(bytes: &[u8], max: usize) -> String {
    bytes
        .iter()
        .take(max)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Spawn a detached watchdog that aborts the test process with forensic evidence if `done` is not
/// set within `limit`. This bounds any unexpected block (a hung reader-thread join, a stuck kill)
/// so a Windows CI failure surfaces a diagnostic dump instead of silently consuming the 45-minute
/// job timeout.
#[cfg(windows)]
fn spawn_windows_test_watchdog(limit: Duration, done: Arc<AtomicBool>, output: Arc<Mutex<Vec<u8>>>) {
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + limit;
        while std::time::Instant::now() < deadline {
            if done.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if done.load(Ordering::SeqCst) {
            return;
        }
        let raw = output.lock().unwrap();
        eprintln!(
            "WATCHDOG: Windows PTY test exceeded {limit:?} without completing; \
             received {} bytes; lossy={:?}; hex_head=[{}]",
            raw.len(),
            String::from_utf8_lossy(&raw),
            windows_hex_head(&raw, 256),
        );
        std::process::abort();
    });
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    // SAFETY: libc::kill with signal 0 performs existence/permission checking only. The pid comes
    // from test child output and no Rust memory is shared with libc.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}
