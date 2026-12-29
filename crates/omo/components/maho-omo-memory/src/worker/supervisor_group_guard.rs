//! POSIX group guard for a detached reflection bootstrap (upstream `supervisor-group-guard.ts`).
//!
//! The guard is a second member of the bootstrap's detached group, started before the model so
//! containment can be requested from inside the owned group instead of signaling a remembered
//! group number after the leader was reaped. The bootstrap releases it (`finished`) only while
//! the run is in time; any other exit — parent death or the supervisor's command pipe closing —
//! contains the whole group with SIGKILL.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;

use tokio::io::AsyncWriteExt;

use super::supervisor_process_identity::signal_own_supervisor_group;

const READY: &str = "ready";
const FINISHED: &str = "finished";
const GROUP_PROBE_INTERVAL_MS: u64 = 100;

/// Spawns the guard as a non-detached child sharing this process group, and waits for its
/// `ready` handshake on stdout. The guard's stdin is the private command pipe (upstream fd 4);
/// the supervisor forwards deadline signals onto it. Returns a handle whose `finish` releases
/// the guard on the in-time path (upstream `finishGuard()`).
pub async fn start_group_guard(
    executable: &std::path::Path,
    prefix: &[String],
    leader_pid: u32,
) -> Result<GroupGuard, String> {
    let mut command = tokio::process::Command::new(executable);
    command
        .args(prefix)
        .arg("--group-guard")
        .arg(leader_pid.to_string())
        .env_clear()
        .envs(maho_support::env_vars())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(false);
    let mut child = command
        .spawn()
        .map_err(|error| format!("group guard spawn failed: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or("group guard stdout pipe is unavailable")?;
    let stdin = child
        .stdin
        .take()
        .ok_or("group guard stdin pipe is unavailable")?;
    let mut reader = tokio::io::BufReader::new(stdout);
    use tokio::io::AsyncBufReadExt;
    let mut line = String::new();
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        reader.read_line(&mut line),
    )
    .await
    .map_err(|_| "group guard startup timed out".to_string())?
    .map_err(|error| format!("group guard handshake read failed: {error}"))?;
    if read == 0 || line.trim() != READY {
        return Err(format!("group guard handshake failed: {:?}", line.trim()));
    }
    Ok(GroupGuard {
        stdin: Some(stdin),
        child,
    })
}

/// Handle to the spawned guard. Dropping it without `finish` leaves the guard to contain the
/// group on command-pipe EOF, which is exactly the supervisor-death path.
pub struct GroupGuard {
    stdin: Option<tokio::process::ChildStdin>,
    child: tokio::process::Child,
}

impl GroupGuard {
    /// Lets the guard exit without containing the group (upstream `finishGuard()`).
    pub async fn finish(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            if let Err(error) = stdin.write_all(FINISHED.as_bytes()).await {
                maho_ext_api::diagnostic(&format!("group guard finish write failed: {error}"));
            }
            if let Err(error) = stdin.write_all(b"\n").await {
                maho_ext_api::diagnostic(&format!("group guard finish write failed: {error}"));
            }
            if let Err(error) = stdin.flush().await {
                maho_ext_api::diagnostic(&format!("group guard finish flush failed: {error}"));
            }
        }
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        // Closing the command pipe is the containment trigger when the bootstrap dies without
        // finishing the guard; an explicit finish already sent `finished`, so this is inert.
        self.stdin.take();
        if let Err(error) = self.child.try_wait() {
            maho_ext_api::diagnostic(&format!("group guard reap check failed: {error}"));
        }
    }
}

/// Runs inside the guard child: answers commands on stdin until `finished`, then exits. EOF on
/// stdin means the supervisor (or bootstrap) is gone: contain the group. The guard is itself a
/// member at the kill syscall, which a reaped leader's remembered PGID could never establish.
pub fn run_group_guard(leader_pid: u32, env: &BTreeMap<String, String>) {
    let own_pid = std::process::id();
    if own_pid == leader_pid {
        // Defensive: a guard spawned with the leader's own pid would signal the wrong group.
        return;
    }
    {
        let mut stdout = std::io::stdout().lock();
        if let Err(error) = writeln!(stdout, "{READY}") {
            maho_ext_api::diagnostic(&format!("group guard ready write failed: {error}"));
            return;
        }
        if let Err(error) = stdout.flush() {
            maho_ext_api::diagnostic(&format!("group guard ready flush failed: {error}"));
            return;
        }
    }

    // SIGTERM/SIGINT are absorbed: containment arrives over the command pipe, and an
    // interrupting signal must not strand the group (upstream `runGroupGuard`). Registering a
    // tokio handler installs a handler-owned disposition from the first poll, so poll each
    // once without blocking (std `Waker::noop`, the same non-blocking poll the crate's index
    // uses for parked tasks).
    #[cfg(unix)]
    {
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use tokio::signal::unix::{SignalKind, signal};
        fn poll_signal(signal: &mut tokio::signal::unix::Signal) -> Poll<Option<()>> {
            Pin::new(signal).poll_recv(&mut Context::from_waker(std::task::Waker::noop()))
        }
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            let _polled = poll_signal(&mut term);
        }
        if let Ok(mut interrupt) = signal(SignalKind::interrupt()) {
            let _polled = poll_signal(&mut interrupt);
        }
    }

    let stdin = std::io::stdin();
    match run_guard_loop(leader_pid, env, BufReader::new(stdin.lock())) {
        GuardExit::Finished => {}
        GuardExit::Contains => {
            if let Err(error) = signal_own_supervisor_group(leader_pid, "SIGKILL", env) {
                maho_ext_api::diagnostic(&format!("group guard containment failed: {error}"));
            }
        }
    }
}

/// How a guard run ended: an explicit `finished` (clean) or EOF/error (contain the group).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardExit {
    Finished,
    Contains,
}

/// The guard command loop over any buffered reader (stdin in production, a pipe in tests):
/// `finished` returns cleanly, SIGTERM/SIGKILL lines forward to the owned group, and EOF or
/// a read error means containment.
pub fn run_guard_loop<R: BufRead>(
    leader_pid: u32,
    env: &BTreeMap<String, String>,
    mut reader: R,
) -> GuardExit {
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return GuardExit::Contains,
            Ok(_) => {
                let command = line.trim();
                if command == FINISHED {
                    return GuardExit::Finished;
                }
                if (command == "SIGKILL" || command == "SIGTERM")
                    && let Err(error) = signal_own_supervisor_group(leader_pid, command, env)
                {
                    maho_ext_api::diagnostic(&format!(
                        "group guard signal {command} failed: {error}"
                    ));
                }
            }
            Err(_) => return GuardExit::Contains,
        }
    }
}

/// Polls the process table until every other member of this group is the bootstrap's own child
/// (the guard, or the probe itself). An unreadable table counts as occupied: the grace kill
/// still ends the group (upstream `waitUntilOnlyOwnChildrenRemain`, de6b26b0bd).
pub async fn wait_until_only_own_children_remain() {
    while group_has_foreign_members() {
        tokio::time::sleep(std::time::Duration::from_millis(GROUP_PROBE_INTERVAL_MS)).await;
    }
}

/// Pure core of the probe: true when a ps table row names a foreign member of `own_pid`'s
/// group (a pid that is neither the leader itself nor the leader's own child, e.g. the guard).
pub fn ps_table_has_foreign_members(table: &str, own_pid: u32) -> bool {
    table.lines().any(|line| {
        let mut fields = line.split_whitespace().map(str::parse::<u32>);
        match (fields.next(), fields.next(), fields.next()) {
            (Some(Ok(pid)), Some(Ok(ppid)), Some(Ok(pgid))) => {
                pgid == own_pid && pid != own_pid && ppid != own_pid
            }
            _ => false,
        }
    })
}

fn group_has_foreign_members() -> bool {
    let own_pid = std::process::id();
    let Ok(output) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid="])
        .stdin(Stdio::null())
        .output()
    else {
        return true;
    };
    if !output.status.success() {
        return true;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    ps_table_has_foreign_members(&text, own_pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_member_probe_counts_the_guard_as_own_child() {
        // Pure-function coverage with fixed tables (no dependence on this process's group or
        // on a ps binary): leader 100, its guard child 101 (ppid 100) is own, grandchild 102
        // (ppid 101) is foreign, unrelated group rows are ignored entirely.
        let own_only = " 100 1 100\n 101 100 100\n 200 1 200\n";
        assert!(!ps_table_has_foreign_members(own_only, 100));
        let with_grandchild = " 100 1 100\n 101 100 100\n 102 101 100\n";
        assert!(ps_table_has_foreign_members(with_grandchild, 100));
        assert!(!ps_table_has_foreign_members("", 100));
        assert!(!ps_table_has_foreign_members("garbage\n", 100));
        // The live probe still answers without panicking where ps exists; where it does not,
        // it conservatively reports occupied (true) rather than freeing the group.
        let _occupied = group_has_foreign_members();
    }

    /// Protocol only: `finished` ends the loop cleanly and EOF requests containment; lines
    /// that are not commands are ignored. No SIGTERM/SIGKILL line is fed, so nothing is
    /// signalled from the test process: `signal_own_supervisor_group` targets the CALLER's
    /// group (kill(0, ...)), which is only correct inside a guarded group. The real
    /// containment kill is exercised from a guard child inside a leader group in
    /// `memory_run_supervisor`'s tests.
    #[test]
    fn guard_loop_returns_finished_or_containment() {
        let env = BTreeMap::new();
        let finished = run_guard_loop(1, &env, std::io::Cursor::new(&b"noise\nfinished\n"[..]));
        assert_eq!(finished, GuardExit::Finished);
        let eof = run_guard_loop(1, &env, std::io::Cursor::new(&b"noise\n"[..]));
        assert_eq!(eof, GuardExit::Contains);
    }
}
