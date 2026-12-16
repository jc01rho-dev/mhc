#![cfg(unix)]
use maho_ext_api::{AbortSignal, ExecOptions};
use maho_ext_host::exec::exec_command;
use std::{
    os::fd::{AsRawFd, OwnedFd},
    path::Path,
    time::Duration,
};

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
    // The descendant inherits this pipe's write end and holds it for as long as it lives, so the
    // read end reads EOF once the last holder is gone: its end is an event to wait for. Asking
    // `kill(pid, 0)` is not one: `exec_command` returns once the pipes are drained or abandoned,
    // which can be before a signalled descendant has been scheduled to take its signal, and a
    // killed process answers until it is reaped. An anonymous pipe, not a named FIFO: on macOS a
    // FIFO whose writers are all gone keeps answering a non-blocking read with EAGAIN instead of
    // EOF, so the end of the last holder never shows on it (#379).
    let (hold_reader, hold_writer) = std::io::pipe().expect("hold pipe");
    // std opens both ends close-on-exec; the write end has to survive exec so the script and the
    // descendant it starts inherit it. nextest runs each test in its own process, so no other
    // test's child inherits it as well.
    nix::fcntl::fcntl(
        hold_writer.as_raw_fd(),
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
    )
    .expect("let the hold pipe's write end survive exec");
    let held = tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(hold_reader))
        .expect("read the hold pipe");
    let script = format!(
        "sh -c 'while :; do :; done' & echo $! > {}; wait",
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
    // From here on only the script's processes hold the write end.
    drop(hold_writer);
    let descendant = std::fs::read_to_string(&marker)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .unwrap_or_else(|| panic!("descendant pid was not recorded"));
    assert!(result.killed);
    // The kill reaches the descendant itself only when the pipe the descendant holds open reaches
    // EOF — the last writer is gone. That EOF, not a probe of the pid (a zombie still answers
    // signal 0 on macOS), is the evidence the group kill took the descendant down.
    let released = tokio::time::timeout(Duration::from_secs(10), async {
        let mut byte = [0; 1];
        loop {
            held.readable().await.expect("the hold pipe is readable");
            match held.try_read(&mut byte) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("read the hold pipe: {error}"),
            }
        }
    })
    .await;
    if released.is_err() {
        // Do not leave the busy loop running behind a failed test. A descendant that ignores the
        // group's SIGTERM by trapping it still takes the group's SIGKILL, so this kill is the
        // cleanup; the pipe EOF above is what reports whether the kill reached it.
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(descendant),
            nix::sys::signal::Signal::SIGKILL,
        );
        panic!("the group kill must take the descendant down, not just end the drain");
    }
}
