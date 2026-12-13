#![cfg(unix)]
use maho_ext_api::{AbortSignal, ExecOptions};
use maho_ext_host::exec::exec_command;
use std::{path::Path, time::Duration};

#[tokio::test]
async fn captures_output_and_nonzero_exit() {
    let result = exec_command(
        "sh",
        &["-c".into(), "printf out; printf err >&2; exit 3".into()],
        Path::new("/tmp"),
        Default::default(),
    )
    .await;
    assert_eq!(
        (
            result.stdout.as_str(),
            result.stderr.as_str(),
            result.code,
            result.killed
        ),
        ("out", "err", 3, false)
    );
}

#[tokio::test]
async fn pre_aborted_exec_reports_termination() {
    let signal = AbortSignal::default();
    signal.abort();
    let result = exec_command(
        "sh",
        &["-c".into(), "while :; do :; done".into()],
        Path::new("/tmp"),
        ExecOptions {
            signal: Some(signal),
            ..Default::default()
        },
    )
    .await;
    assert!(result.killed);
}

#[tokio::test]
async fn quiet_inherited_pipe_releases_after_exit_idle_grace() {
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        exec_command(
            "sh",
            &["-c".into(), "sleep 60 & printf '%s' $!".into()],
            Path::new("/tmp"),
            Default::default(),
        ),
    )
    .await
    .expect("inherited pipe must not hold execution open");
    let pid = result.stdout.parse::<i32>().expect("background process id");
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    )
    .expect("terminate inherited pipe owner");
    assert_eq!(result.code, 0);
    assert!(!result.killed);
}

#[tokio::test]
async fn timeout_terminates_running_process() {
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        exec_command(
            "sh",
            &["-c".into(), "while :; do :; done".into()],
            Path::new("/tmp"),
            ExecOptions {
                timeout_ms: Some(50),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("timeout must terminate the process");
    assert!(result.killed);
}

#[tokio::test]
async fn timeout_reaches_a_descendant_that_holds_the_inherited_pipe() {
    let scratch = tempfile::tempdir().expect("scratch dir");
    let marker = scratch.path().join("descendant.pid");
    // The descendant inherits this FIFO's write end and holds it for as long as it lives, so the
    // read end reads EOF once the last holder is gone: its end is an event to wait for. Asking
    // `kill(pid, 0)` is not one: `exec_command` returns once the pipes are drained or abandoned,
    // which can be before a signalled descendant has been scheduled to take its signal, and a
    // killed process answers until it is reaped.
    let hold = scratch.path().join("hold");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&hold)
            .status()
            .expect("mkfifo")
            .success()
    );
    // Opened for reading before the script opens it for writing, which would block without one.
    let held = tokio::net::unix::pipe::OpenOptions::new()
        .open_receiver(&hold)
        .expect("open the hold fifo for reading");
    let script = format!(
        "exec 3>{}; sh -c 'while :; do :; done' & echo $! > {}; wait",
        hold.display(),
        marker.display()
    );
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        exec_command(
            "sh",
            &["-c".into(), script],
            Path::new("/tmp"),
            ExecOptions {
                timeout_ms: Some(100),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("the group kill must end the call even while a descendant holds the pipes");
    let descendant = std::fs::read_to_string(&marker)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .unwrap_or_else(|| panic!("descendant pid was not recorded"));
    assert!(result.killed);
    let released = tokio::time::timeout(Duration::from_secs(10), async {
        let mut byte = [0; 1];
        loop {
            held.readable().await.expect("the hold fifo is readable");
            match held.try_read(&mut byte) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("read the hold fifo: {error}"),
            }
        }
    })
    .await;
    if released.is_err() {
        // Do not leave the busy loop running behind a failed test.
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(descendant),
            nix::sys::signal::Signal::SIGKILL,
        );
        panic!("the group kill must take the descendant down, not just end the drain");
    }
    // The FIFO read reaches EOF once the last writer is gone; on macOS the descendant can outlive
    // the group kill by a scheduler beat while its inherited fd still holds the pipe, so confirm
    // the descendant itself is down before reporting the kill reached it. `waitid` with WNOWAIT
    // does not reap, so a still-running descendant has not exited here.
    #[cfg(target_os = "macos")]
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let mut info = libc::siginfo_t {
                si_signo: 0,
                si_errno: 0,
                si_code: 0,
            };
            let waited = unsafe {
                libc::waitid(
                    libc::P_PID,
                    descendant as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if waited == 0 && info.si_signo != 0 {
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!("the group kill must take the descendant down, not just end the drain");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
