//! `runners/rpc/terminate.ts`: THE definition of RPC child termination (single-writer rule).
//! This is the only module that sends process signals to an RPC child.

use std::io;
use std::time::Duration;

use crate::runners::rpc::process::RpcChildProcess;
use crate::runners::types::TerminateOptions;

const DEFAULT_SIGKILL_DELAY_MS: u64 = 5_000;

/// Terminate the owned process tree. POSIX sends SIGTERM to the process group, waits up to the
/// delay, then SIGKILLs the survivors; a child without its own group is signalled directly.
/// On Windows a parked child closes its input first so its RPC host can dispose the session.
pub fn terminate_rpc_child(child: &RpcChildProcess, options: TerminateOptions) -> io::Result<()> {
    let Some(pid) = child.pid() else {
        return Ok(());
    };
    let delay = Duration::from_millis(options.sigkill_delay_ms.unwrap_or(DEFAULT_SIGKILL_DELAY_MS));
    platform::terminate(child, pid, delay, options)
}

#[cfg(unix)]
mod platform {
    use super::{Duration, RpcChildProcess, TerminateOptions, io};

    pub(super) fn terminate(
        child: &RpcChildProcess,
        pid: u32,
        delay: Duration,
        _options: TerminateOptions,
    ) -> io::Result<()> {
        let pid = libc::pid_t::try_from(pid)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "pid out of range"))?;
        if !group_exists(pid) {
            return terminate_direct(child, pid, delay);
        }
        signal_group(pid, libc::SIGTERM)?;
        child.wait_exit_timeout(delay);
        if group_exists(pid) {
            signal_group(pid, libc::SIGKILL)?;
        }
        child.wait_exit();
        Ok(())
    }

    fn terminate_direct(
        child: &RpcChildProcess,
        pid: libc::pid_t,
        delay: Duration,
    ) -> io::Result<()> {
        if child.has_exited() {
            return Ok(());
        }
        signal(pid, libc::SIGTERM)?;
        if child.wait_exit_timeout(delay).is_none() {
            signal(pid, libc::SIGKILL)?;
        }
        child.wait_exit();
        Ok(())
    }

    fn group_exists(pid: libc::pid_t) -> bool {
        match signal(-pid, 0) {
            Ok(()) => true,
            Err(error) => error.raw_os_error() != Some(libc::ESRCH),
        }
    }

    fn signal_group(pid: libc::pid_t, signal_number: libc::c_int) -> io::Result<()> {
        match signal(-pid, signal_number) {
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
            other => other,
        }
    }

    fn signal(target: libc::pid_t, signal_number: libc::c_int) -> io::Result<()> {
        // SAFETY: kill(2) only reads its two integer arguments.
        if unsafe { libc::kill(target, signal_number) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(unix))]
mod platform {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::super::park_descendants::{capture_park_tree, reap_parked_descendants};
    use super::{RpcChildProcess, TerminateOptions, io};

    /// The one window the tree kill and the child's exit are observed in (#14300).
    const PROCESS_EXIT_OBSERVATION_TIMEOUT: Duration = Duration::from_millis(2_000);
    const PROCESS_EXIT_OBSERVATION_INTERVAL: Duration = Duration::from_millis(10);

    fn remaining(deadline: Instant) -> Duration {
        PROCESS_EXIT_OBSERVATION_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()))
    }

    // Unlike SIGTERM on POSIX, taskkill /F can interrupt an owner between a transcript append and
    // unlock. An abort ACK only ends the turn. EOF lets the stdio RPC host dispose its session
    // before it exits (#16856).
    pub(super) fn terminate(
        child: &RpcChildProcess,
        pid: u32,
        _delay: Duration,
        options: TerminateOptions,
    ) -> io::Result<()> {
        if child.has_exited() {
            return Ok(());
        }
        let deadline = Instant::now() + PROCESS_EXIT_OBSERVATION_TIMEOUT * 2;
        let mut observation = PROCESS_EXIT_OBSERVATION_TIMEOUT;
        let mut tree = None;
        // Capture the owned subtree *before* closing stdin: an EOF-cooperating root may exit as
        // soon as its input closes, and its descendants must already be recorded (#16856).
        let stdin_was_open = options.park && child.stdin_is_open();
        if stdin_was_open {
            tree = capture_park_tree(pid);
        }
        if stdin_was_open {
            // Spend half the existing observation window, not an extra timeout.
            let grace = observation / 2;
            // A missing snapshot prevents signalling descendants, not closing our own pipe.
            if child.end_stdin() {
                observation = observation.saturating_sub(grace);
                let _ = child.wait_exit_timeout(grace);
            }
        }
        let mut taskkill: Option<std::process::Child> = None;
        if !child.has_exited() {
            let mut lookup = Command::new("taskkill.exe")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            // taskkill.exe itself can hang (AV hooks, a tree member it cannot open): its completion
            // is not the cleanup contract, the child's exit is. Race the tool's end against the
            // child's exit inside one bounded window (#14300).
            let window_end = Instant::now()
                + observation.min(deadline.saturating_duration_since(Instant::now()));
            loop {
                let exited = child
                    .wait_exit_timeout(PROCESS_EXIT_OBSERVATION_INTERVAL)
                    .is_some();
                if exited || lookup.try_wait()?.is_some() || Instant::now() >= window_end {
                    break;
                }
            }
            // A still-running tree kill is left to finish detached: killing the tool would stop
            // /T /F partway and orphan descendants the child's own exit cannot reach (#14300 review M1).
            // Do not kill taskkill.exe; leave it running, reaped by a background thread, so
            // descendants are not orphaned.
            taskkill = Some(lookup);
        }
        // The forced kill ends the process, but its exit is observed for a bounded window, never
        // waited on open-ended (#14106).
        if !child.has_exited() {
            child.wait_exit_timeout(remaining(deadline));
        }
        // Retain the root observer until any outstanding taskkill lookup finishes (upstream
        // tree.close on lookup exit), so PID reuse cannot be mistaken for the original root.
        // The reap's own result is returned only after the observer handover and the taskkill
        // handoff below have both run, so a timed-out reap never skips them.
        let reap_result = if child.has_exited()
            && let Some(tree) = tree.as_mut()
        {
            reap_parked_descendants(&tree.survivors(), remaining(deadline))
        } else {
            Ok(())
        };
        let mut observer = tree.as_mut().map(|tree| tree.take_observer()).flatten();
        if let Some(mut lookup) = taskkill {
            if lookup.try_wait()?.is_some() {
                if let Some(observer) = observer.take() {
                    drop(observer);
                }
            } else {
                // Hand ownership to a background thread that reaps the tool and then closes the
                // retained root observer; never block teardown on the tool (#14300).
                std::thread::spawn(move || {
                    let _ = lookup.wait();
                    if let Some(observer) = observer {
                        drop(observer);
                    }
                });
                observer = None;
            }
        }
        if let Some(observer) = observer {
            drop(observer);
        }
        reap_result
    }
}
