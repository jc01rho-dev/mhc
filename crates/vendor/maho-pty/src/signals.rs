use crate::{PtyError, PtyResult};
use portable_pty::{ChildKiller, MasterPty};
use std::sync::{Mutex, PoisonError};

/// Why a stop could not account for every program the command started (senpi#9454). The first doubt stays: a
/// later signal is no proof that what an earlier one missed has ended.
#[derive(Default)]
pub(crate) struct StopDoubt {
    reason: Mutex<Option<String>>,
    /// What refused a tree walk so far, for the next one: its parents may have ended since, so a
    /// later walk retries it by pid and creation time (mhc 184efaadc).
    #[cfg(windows)]
    refused: Mutex<Vec<(u32, u64)>>,
}

impl StopDoubt {
    pub(crate) fn record(&self, reason: String) {
        self.reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(reason);
    }

    pub(crate) fn reason(&self) -> Option<String> {
        self.reason.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

#[cfg(unix)]
pub(crate) fn process_group(master: &dyn MasterPty) -> Option<i32> {
    master.process_group_leader()
}

#[cfg(not(unix))]
pub(crate) fn process_group(_master: &dyn MasterPty) -> Option<i32> {
    None
}

#[cfg(unix)]
pub(crate) fn send_signal(
    process_group: Option<i32>,
    signal: i32,
    fallback: &mut dyn ChildKiller,
    _stop_doubt: &StopDoubt,
) -> PtyResult<()> {
    if let Some(process_group) = process_group {
        // SAFETY: libc::kill does not dereference Rust pointers. The process group id and signal
        // are plain integers from portable-pty/libc constants, and the negative pid intentionally
        // targets the child process group.
        let result = unsafe { libc::kill(-process_group, signal) };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        // macOS answers EPERM (not ESRCH) for a group whose members are all exiting zombies, so a
        // signal racing the child's exit must fall back to the direct child like a vanished group.
        if !matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EPERM)) {
            return Err(PtyError::from(error));
        }
    }
    fallback.kill().map_err(PtyError::from)
}

#[cfg(windows)]
pub(crate) fn send_signal(
    process_group: Option<i32>,
    _signal: i32,
    fallback: &mut dyn ChildKiller,
    stop_doubt: &StopDoubt,
) -> PtyResult<()> {
    send_signal_with(process_group, fallback, stop_doubt, |pid| {
        let mut refused = stop_doubt.refused.lock().unwrap_or_else(PoisonError::into_inner);
        crate::process_tree_windows::terminate_process_tree(pid, &mut refused)
    })
}

/// [`send_signal`] with the tree walk passed in, so a test can observe the order of the two steps.
#[cfg(windows)]
fn send_signal_with(
    process_group: Option<i32>,
    fallback: &mut dyn ChildKiller,
    stop_doubt: &StopDoubt,
    walk_tree: impl FnOnce(u32) -> Option<String>,
) -> PtyResult<()> {
    // Terminate the whole tree, not just the direct child: descendants still attached to the
    // pseudoconsole keep its output pipe open, so the reader and the exit wait would block until
    // they exit on their own (see process_tree_windows.rs). A forced stop signals the owned child
    // first, inside the caller's grace, and only then walks the tree: the walk's queries can take
    // seconds and must never delay the signal to the handle we own.
    let forced = match fallback.kill() {
        Ok(()) => Ok(()),
        Err(err)
            if err.raw_os_error() == Some(5)
                || err.raw_os_error() == Some(6)
                || err.raw_os_error() == Some(2)
                || err.to_string().contains("Access is denied")
                || err.to_string().contains("No such process")
                || err.to_string().contains("os error 5")
                || err.to_string().contains("os error 6")
                || err.to_string().contains("os error 2") =>
        {
            Ok(())
        }
        Err(err) => Err(PtyError::from(err)),
    };
    if let Some(pid) = process_group.filter(|&pid| pid > 0) {
        if let Some(reason) = walk_tree(pid as u32) {
            stop_doubt.record(reason);
        }
    }
    forced
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn send_signal(
    _process_group: Option<i32>,
    _signal: i32,
    fallback: &mut dyn ChildKiller,
    _stop_doubt: &StopDoubt,
) -> PtyResult<()> {
    fallback.kill().map_err(PtyError::from)
}

#[cfg(unix)]
pub(crate) fn signal_signal(signal: &str) -> PtyResult<i32> {
    match signal.to_ascii_uppercase().as_str() {
        "HUP" | "SIGHUP" => Ok(libc::SIGHUP),
        "INT" | "SIGINT" => Ok(libc::SIGINT),
        "TERM" | "SIGTERM" => Ok(libc::SIGTERM),
        "KILL" | "SIGKILL" => Ok(libc::SIGKILL),
        other => Err(PtyError::new(format!("unsupported signal: {other}"))),
    }
}

#[cfg(not(unix))]
pub(crate) fn signal_signal(_signal: &str) -> PtyResult<i32> {
    Ok(0)
}

#[cfg(unix)]
pub(crate) fn kill_signal() -> i32 {
    libc::SIGKILL
}

#[cfg(not(unix))]
pub(crate) fn kill_signal() -> i32 {
    0
}

/// Whether `pid` names a live process. Access denied counts as alive: the process exists but
/// belongs to someone else.
#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: u32 = 5;
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut std::ffi::c_void;
        fn GetExitCodeProcess(process: *mut std::ffi::c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(object: *mut std::ffi::c_void) -> i32;
        fn GetLastError() -> u32;
    }
    if pid == 0 {
        return false;
    }
    // SAFETY: OpenProcess takes plain integers; a null handle is checked before any use.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // SAFETY: reads the calling thread's last-error value; no pointers involved.
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    let mut exit_code = 0u32;
    // SAFETY: `handle` is a live process handle and `exit_code` outlives the call.
    let queried = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
    // SAFETY: `handle` came from OpenProcess and is closed exactly once.
    unsafe { CloseHandle(handle) };
    queried != 0 && exit_code == STILL_ACTIVE
}

#[cfg(all(windows, test))]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// The steps of one stop, in the order they ran.
    #[derive(Clone, Debug, Default)]
    struct Steps(Arc<Mutex<Vec<&'static str>>>);

    impl Steps {
        fn push(&self, step: &'static str) {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(step);
        }

        fn taken(&self) -> Vec<&'static str> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    /// A killer that records its kill among the steps.
    #[derive(Debug)]
    struct RecordingKiller(Steps);

    impl ChildKiller for RecordingKiller {
        fn kill(&mut self) -> std::io::Result<()> {
            self.0.push("child_kill");
            Ok(())
        }

        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            Box::new(Self(self.0.clone()))
        }
    }

    #[test]
    fn a_forced_stop_signals_the_owned_child_before_the_tree_walk() {
        let steps = Steps::default();
        let mut killer = RecordingKiller(steps.clone());
        let walked = steps.clone();
        let doubt = StopDoubt::default();
        send_signal_with(Some(4242), &mut killer, &doubt, move |pid| {
            assert_eq!(pid, 4242);
            walked.push("tree_walk");
            None
        })
        .expect("the owned child was signalled");
        assert_eq!(doubt.reason(), None);
        assert_eq!(steps.taken(), ["child_kill", "tree_walk"]);
    }

    /// senpi#9454: the first walk that could not account for the tree names its reason, and a later walk that
    /// found nothing does not take it back.
    #[test]
    fn a_stop_keeps_the_first_reason_its_walk_gave() {
        let mut killer = RecordingKiller(Steps::default());
        let doubt = StopDoubt::default();
        for walk in [Some("listing failed".to_owned()), None, Some("later".to_owned())] {
            send_signal_with(Some(4242), &mut killer, &doubt, move |_| walk)
                .expect("the owned child was signalled");
        }
        assert_eq!(doubt.reason().as_deref(), Some("listing failed"));
    }

    #[test]
    fn a_stop_without_a_process_id_only_signals_the_owned_child() {
        let steps = Steps::default();
        let mut killer = RecordingKiller(steps.clone());
        let walked = steps.clone();
        send_signal_with(Some(-1), &mut killer, &StopDoubt::default(), move |_| {
            walked.push("tree_walk");
            None
        })
        .expect("the owned child was signalled");
        assert_eq!(steps.taken(), ["child_kill"]);
    }
}
