//! Starting the real `mhc-lsp` daemon after one that was killed while it owned the socket.
#![cfg(unix)]

use maho_lsp::daemon;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

const BOUND: Duration = Duration::from_secs(20);

fn start(socket: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_mhc-lsp"))
        .arg("serve")
        .arg("--socket")
        .arg(socket)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("mhc-lsp")
}

/// The first stdout line: the ready banner, or `None` when the daemon exited without one.
async fn first_line(child: &mut Child) -> Option<String> {
    let stdout = child.stdout.take().expect("stdout");
    tokio::time::timeout(BOUND, BufReader::new(stdout).lines().next_line())
        .await
        .expect("banner or exit")
        .expect("read")
}

#[tokio::test]
async fn a_killed_daemon_does_not_block_the_next_starter() {
    let root = tempfile::tempdir().expect("tempdir");
    let socket = root.path().join("lsp.sock");
    let mut first = start(&socket);
    assert_eq!(
        first_line(&mut first).await,
        Some(daemon::ready_banner(&socket))
    );

    tokio::time::timeout(BOUND, first.kill())
        .await
        .expect("killed in time")
        .expect("kill");
    assert!(socket.exists(), "SIGKILL leaves the socket behind");

    let mut second = start(&socket);
    assert_eq!(
        first_line(&mut second).await,
        Some(daemon::ready_banner(&socket))
    );
    assert!(daemon::ping(&socket).await);
}
