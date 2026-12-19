//! Its own test binary: the test leaves a pipe end inheritable across exec while `exec_command`
//! runs, and in the shared integration binary every child another test spawned meanwhile would
//! inherit that end too and keep the pipe open past the descendant under test.
#![cfg(unix)]
use maho_ext_api::{AbortSignal, ExecOptions};
use maho_ext_host::exec::exec_command;
use std::{
    os::fd::{AsRawFd, OwnedFd},
    path::Path,
    time::Duration,
};

#[tokio::test]
async fn group_termination_reaches_a_descendant_that_holds_the_inherited_pipe() {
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
    // descendant it starts inherit it.
    nix::fcntl::fcntl(
        hold_writer.as_raw_fd(),
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
    )
    .expect("let the hold pipe's write end survive exec");
    let held = tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(hold_reader))
        .expect("read the hold pipe");
    // The descendant records its own pid and then writes one byte through the end it inherited
    // before it starts spinning: the byte proves it holds the end, so the EOF below cannot come from
    // an end it never had, and it arrives only after the marker is written, so the abort it
    // triggers cannot kill the script before the pid is recorded.
    let script = format!(
        "sh -c 'echo $$ > {marker} && printf x > /dev/fd/{fd} || exit 1; while :; do :; done' & wait",
        fd = hold_writer.as_raw_fd(),
        marker = marker.display()
    );
    let args: [String; 2] = ["-c".into(), script];
    let signal = AbortSignal::default();
    let exec = exec_command(
        "sh",
        &args,
        Path::new("/tmp"),
        ExecOptions {
            signal: Some(signal.clone()),
            ..Default::default()
        },
    );
    // Terminate the group once the descendant is running and holding the end, not after a fixed
    // delay that could fire before it started. Abort and timeout share the group termination.
    let descendant_running = async {
        let mut byte = [0; 1];
        loop {
            held.readable().await.expect("the hold pipe is readable");
            match held.try_read(&mut byte) {
                Ok(0) => panic!("the hold pipe closed before the descendant wrote to it"),
                Ok(_) => break,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("read the hold pipe: {error}"),
            }
        }
        signal.abort();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(exec, descendant_running)
    })
    .await
    .expect(
        "the descendant must report through the inherited pipe, and the group kill must then end \
         the call even while it holds the pipes",
    );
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
