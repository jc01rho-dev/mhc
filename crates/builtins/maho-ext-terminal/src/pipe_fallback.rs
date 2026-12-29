//! Port of senpi `packages/pty/src/pipe-fallback.ts`: a plain child-process pipe backend used
//! when `SENPI_PTY_FORCE_PIPE` is set (memory reflection/facts children set it).
use maho_pty::{PtyError, PtyExit, PtyResult, PtySessionOptions};
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

pub const PIPE_FALLBACK_NOTE: &str = "Running with child_process pipe fallback because no PTY backend is active; terminal screen state and resize are unavailable.";

pub fn is_pipe_fallback_forced(value: Option<&str>) -> bool {
    matches!(value, Some("1" | "true"))
}

pub fn should_use_pipe_fallback(value: Option<&str>) -> bool {
    is_pipe_fallback_forced(value)
}

/// `terminateChildTree`: signal the child's whole process group on POSIX (the child leads its own
/// group, and grandchildren inheriting the pipes would otherwise keep them open), falling back to
/// a direct kill when the group is already gone.
#[cfg(unix)]
fn terminate_child_tree(pid: u32, signal: &str) -> PtyResult<&'static str> {
    use nix::sys::signal::{Signal, kill, killpg};
    use std::str::FromStr;
    let name = signal.to_ascii_uppercase();
    let name = if name.starts_with("SIG") {
        name
    } else {
        format!("SIG{name}")
    };
    let signal =
        Signal::from_str(&name).map_err(|error| PtyError::from(std::io::Error::from(error)))?;
    let pid = nix::unistd::Pid::from_raw(
        i32::try_from(pid).map_err(|error| PtyError::from(std::io::Error::other(error)))?,
    );
    signalled(killpg(pid, signal), || kill(pid, signal))
        .map_err(|error| PtyError::from(std::io::Error::from(error)))
}

/// What the signal to the group, or else to the child itself, reached.
#[cfg(unix)]
fn signalled(
    group: nix::Result<()>,
    direct: impl FnOnce() -> nix::Result<()>,
) -> nix::Result<&'static str> {
    use nix::errno::Errno;
    let Err(refused) = group else {
        return Ok("group");
    };
    match direct() {
        Ok(()) => Ok("direct"),
        // The child is gone, but what it started refuses. macOS also refuses a signal to a group
        // whose members are all exiting.
        Err(Errno::ESRCH) if refused == Errno::EPERM && !cfg!(target_os = "macos") => Err(refused),
        Err(Errno::ESRCH) => Ok("direct"),
        Err(error) => Err(error),
    }
}

/// Ends the child's tree. `Ok(Some(reason))` when programs it started may still be running (senpi#9454).
#[cfg(unix)]
fn stop_child_tree(pid: u32, signal: &str) -> PtyResult<Option<String>> {
    terminate_child_tree(pid, signal).map(|_| None)
}

/// NATIVE-DIVERGENCE(senpi process-tree.ts): upstream looks the tree up through `cscript.exe` or PowerShell and ends it
/// with `taskkill.exe`, each found by its full path under its own time limit (senpi#9439, senpi#9474). The native
/// backend's in-process walk needs none of them and names the step that failed. The waiter thread holds the shell's
/// handle until the session settles, so the pid cannot name another process here.
#[cfg(windows)]
fn stop_child_tree(pid: u32, _signal: &str) -> PtyResult<Option<String>> {
    Ok(maho_pty::terminate_process_tree(pid))
}

/// No signal reaches another process here, so a stop fails the way the upstream `taskkill.exe`
/// fallback did when it could not be spawned.
#[cfg(not(any(unix, windows)))]
fn stop_child_tree(_pid: u32, _signal: &str) -> PtyResult<Option<String>> {
    Err(PtyError::from(std::io::Error::other(
        "process signals are unsupported on this platform",
    )))
}

/// The first doubt stays: a later signal is no proof that what an earlier one missed has ended.
fn note_stop_doubt(slot: &Mutex<Option<String>>, reason: String) {
    slot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert(reason);
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct PipeFallbackSession {
    pid: u32,
    child: Option<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    readers: Vec<JoinHandle<()>>,
    finished: Arc<AtomicBool>,
    kill_requested: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
    /// Why a stop could not account for every program the command started (senpi#9454).
    stop_doubt: Arc<Mutex<Option<String>>>,
    timeout_cancel: Option<Sender<()>>,
}

impl PipeFallbackSession {
    pub fn start(
        options: &PtySessionOptions,
        on_chunk: impl FnMut(&[u8]) + Send + 'static,
    ) -> PtyResult<Self> {
        Self::start_with_timeout_descendants(options, on_chunk, None)
    }

    pub(crate) fn start_with_timeout_descendants(
        options: &PtySessionOptions,
        on_chunk: impl FnMut(&[u8]) + Send + 'static,
        signalled_descendants: Option<
            Arc<Mutex<Option<crate::process_descendants::DescendantSnapshot>>>,
        >,
    ) -> PtyResult<Self> {
        if options.timeout.is_some_and(|timeout| timeout.is_zero()) {
            return Err(PtyError::from(std::io::Error::other(
                "Invalid timeoutMs: must be a finite positive number",
            )));
        }
        let mut command = Command::new(&options.command);
        if options.exact_env {
            command.env_clear();
        }
        command
            .args(&options.args)
            .envs(options.env.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for key in &options.env_remove {
            command.env_remove(key);
        }
        if let Some(cwd) = &options.cwd {
            command.current_dir(cwd);
        }
        // Match detached:true on POSIX: a new session has no controlling terminal,
        // so programs opening /dev/tty cannot steal keystrokes from the TUI.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            #[allow(unsafe_code)]
            // SAFETY: setsid() is async-signal-safe and runs only in the child
            // between fork and exec. The hook does not allocate or acquire locks.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(|error| {
            PtyError::from(std::io::Error::new(
                error.kind(),
                format!(
                    "Failed to spawn pipe fallback command \"{}\": {error}",
                    options.command
                ),
            ))
        })?;
        let pid = child.id();
        maho_pty::oom_score::prefer_as_oom_victim(Some(pid));
        let sink = Arc::new(Mutex::new(on_chunk));
        let mut readers = Vec::new();
        let streams: [Option<Box<dyn Read + Send>>; 2] = [
            child
                .stdout
                .take()
                .map(|stream| Box::new(stream) as Box<dyn Read + Send>),
            child
                .stderr
                .take()
                .map(|stream| Box::new(stream) as Box<dyn Read + Send>),
        ];
        for mut stream in streams.into_iter().flatten() {
            let sink = Arc::clone(&sink);
            readers.push(std::thread::spawn(move || {
                let mut buffer = [0_u8; 8192];
                while let Ok(count) = stream.read(&mut buffer) {
                    if count == 0 {
                        break;
                    }
                    if let Ok(mut sink) = sink.lock() {
                        (*sink)(&buffer[..count]);
                    }
                }
            }));
        }
        let finished = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let stop_doubt: Arc<Mutex<Option<String>>> = Arc::default();
        let timeout_cancel = options.timeout.map(|timeout| {
            let (sender, receiver) = std::sync::mpsc::channel::<()>();
            let finished = Arc::clone(&finished);
            let timed_out = Arc::clone(&timed_out);
            let stop_doubt = Arc::clone(&stop_doubt);
            std::thread::spawn(move || {
                if receiver.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout)
                    && !finished.load(Ordering::SeqCst)
                {
                    timed_out.store(true, Ordering::SeqCst);
                    let snapshot = (!cfg!(windows))
                        .then(|| {
                            crate::process_descendants::snapshot_descendants(
                                pid,
                                crate::process_descendants::DESCENDANT_SNAPSHOT_TIMEOUT_MS,
                            )
                        })
                        .flatten();
                    match stop_child_tree(pid, "SIGTERM") {
                        Ok(None) => {}
                        Ok(Some(reason)) => note_stop_doubt(&stop_doubt, reason),
                        Err(error) => maho_ext_api::diagnostic(&format!(
                            "pipe fallback timeout kill failed: {error}"
                        )),
                    }
                    if let Some(snapshot) = snapshot {
                        // Re-verify start instants after `terminate_child_tree` so a pid reused
                        // between the snapshot and the descendant signal is never hit.
                        let _ = crate::process_descendants::signal_surviving_descendants(
                            &snapshot,
                            "SIGTERM",
                            crate::process_descendants::DESCENDANT_SNAPSHOT_TIMEOUT_MS,
                        );
                        if let Some(slot) = &signalled_descendants {
                            let mut guard = slot
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.get_or_insert_default().pids.extend(snapshot.pids);
                        }
                    }
                }
            });
            sender
        });
        Ok(Self {
            pid,
            stdin: Mutex::new(child.stdin.take()),
            child: Some(child),
            readers,
            finished,
            kill_requested: Arc::new(AtomicBool::new(false)),
            timed_out,
            stop_doubt,
            timeout_cancel,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn write(&self, bytes: &[u8]) -> PtyResult<()> {
        if self.finished.load(Ordering::SeqCst) {
            return Err(PtyError::from(std::io::Error::other(
                "Cannot write to pipe fallback stdin: session has exited.",
            )));
        }
        let mut stdin = self.stdin.lock().map_err(|_| {
            PtyError::from(std::io::Error::other("pipe fallback stdin lock poisoned"))
        })?;
        let stdin = stdin.as_mut().ok_or_else(|| {
            PtyError::from(std::io::Error::other(
                "Cannot write to pipe fallback stdin: child stdin is unavailable.",
            ))
        })?;
        stdin.write_all(bytes)?;
        stdin.flush()?;
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> PtyResult<()> {
        Err(PtyError::from(std::io::Error::other(format!(
            "Cannot resize pipe fallback session to {cols}x{rows}: child_process pipes are not a PTY; session is still valid."
        ))))
    }

    pub fn kill(&self, signal: &str) -> PtyResult<()> {
        if self.finished.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.kill_requested.store(true, Ordering::SeqCst);
        if let Some(reason) = stop_child_tree(self.pid, signal)? {
            note_stop_doubt(&self.stop_doubt, reason);
        }
        Ok(())
    }

    /// Whether a stop or the timeout ever looked the tree up: a shell that ended on its own is never asked about.
    pub fn stop_looked_up(&self) -> bool {
        self.kill_requested.load(Ordering::SeqCst) || self.timed_out.load(Ordering::SeqCst)
    }

    /// After a stop: why it could not account for every program the command started (senpi#9454).
    pub fn programs_may_remain(&self) -> Option<String> {
        self.stop_doubt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn doubt_stop_for_test(&self, reason: &str) {
        note_stop_doubt(&self.stop_doubt, reason.to_owned());
    }

    /// Settles like upstream's `close` event: after the child exits AND its stdio pipes are drained.
    pub fn wait_in_background(&mut self) -> PtyResult<JoinHandle<PtyResult<PtyExit>>> {
        let mut child = self.child.take().ok_or_else(|| {
            PtyError::from(std::io::Error::other(
                "pipe fallback session is already being waited on",
            ))
        })?;
        let readers = std::mem::take(&mut self.readers);
        let finished = Arc::clone(&self.finished);
        let kill_requested = Arc::clone(&self.kill_requested);
        let timed_out = Arc::clone(&self.timed_out);
        let timeout_cancel = self.timeout_cancel.take();
        Ok(std::thread::spawn(move || {
            let status = child.wait()?;
            for reader in readers {
                let _ = reader.join();
            }
            finished.store(true, Ordering::SeqCst);
            drop(timeout_cancel);
            let timed_out = timed_out.load(Ordering::SeqCst);
            Ok(PtyExit {
                exit_code: status.code(),
                cancelled: kill_requested.load(Ordering::SeqCst) || timed_out,
                timed_out,
            })
        }))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    /// The shell is gone and a child of another user (sudo) holds the pipes: no test can start one.
    #[test]
    fn a_group_that_refuses_is_an_error_after_its_leader_is_gone() {
        use nix::errno::Errno::{EPERM, ESRCH};
        let refusal = if cfg!(target_os = "macos") {
            Ok("direct")
        } else {
            Err(EPERM)
        };
        for (group, direct, expected) in [
            (Ok(()), Err(ESRCH), Ok("group")),
            (Err(ESRCH), Ok(()), Ok("direct")),
            (Err(ESRCH), Err(ESRCH), Ok("direct")),
            (Err(EPERM), Err(ESRCH), refusal),
            (Err(EPERM), Err(EPERM), Err(EPERM)),
        ] {
            assert_eq!(
                signalled(group, || direct),
                expected,
                "{group:?} {direct:?}"
            );
        }
    }
    #[test]
    fn forced_flag_values() {
        assert!(should_use_pipe_fallback(Some("1")));
        assert!(should_use_pipe_fallback(Some("true")));
        assert!(!should_use_pipe_fallback(Some("0")));
        assert!(!should_use_pipe_fallback(None));
    }
    #[test]
    fn pipes_stdin_and_output_then_settles_after_exit() -> PtyResult<()> {
        let (sender, receiver) = std::sync::mpsc::channel::<Vec<u8>>();
        let mut session = PipeFallbackSession::start(
            &PtySessionOptions::new("/bin/sh")
                .arg("-c")
                .arg("read value; printf 'got:%s' \"$value\"; printf 'err' >&2"),
            move |chunk| {
                let _ = sender.send(chunk.to_vec());
            },
        )?;
        session.write(b"hi\n")?;
        assert!(session.resize(10, 10).is_err());
        let exit = session
            .wait_in_background()?
            .join()
            .map_err(|_| PtyError::from(std::io::Error::other("waiter panicked")))??;
        assert_eq!(
            exit,
            PtyExit {
                exit_code: Some(0),
                cancelled: false,
                timed_out: false
            }
        );
        let output = String::from_utf8(receiver.try_iter().flatten().collect())
            .map_err(std::io::Error::other)?;
        assert!(output.contains("got:hi"));
        assert!(output.contains("err"));
        assert!(session.write(b"late").is_err());
        Ok(())
    }

    /// A stop that arrives after the shell ended looks nothing up, so `kill_bash` must be able to tell.
    #[test]
    fn only_a_stop_that_finds_the_shell_running_looks_the_tree_up() -> PtyResult<()> {
        let options = |command: &str| PtySessionOptions::new("/bin/sh").arg("-c").arg(command);
        let mut ended = PipeFallbackSession::start(&options(":"), |_| {})?;
        ended
            .wait_in_background()?
            .join()
            .map_err(|_| PtyError::from(std::io::Error::other("waiter panicked")))??;
        ended.kill("SIGTERM")?;
        assert!(!ended.stop_looked_up());

        let mut running = PipeFallbackSession::start(&options("read value"), |_| {})?;
        let waiter = running.wait_in_background()?;
        running.kill("SIGKILL")?;
        assert!(running.stop_looked_up());
        waiter
            .join()
            .map_err(|_| PtyError::from(std::io::Error::other("waiter panicked")))??;
        Ok(())
    }

    #[test]
    fn an_exact_env_holds_nothing_from_this_process() -> PtyResult<()> {
        assert!(std::env::var_os("HOME").is_some());
        let (sender, receiver) = std::sync::mpsc::channel::<Vec<u8>>();
        let mut session = PipeFallbackSession::start(
            &PtySessionOptions::new("/bin/sh")
                .arg("-c")
                .arg("printf '%s|%s' \"$KEPT\" \"${HOME-unset}\"")
                .env("KEPT", "yes")
                .exact_env(),
            move |chunk| {
                let _ = sender.send(chunk.to_vec());
            },
        )?;
        session
            .wait_in_background()?
            .join()
            .map_err(|_| PtyError::from(std::io::Error::other("waiter panicked")))??;
        let output: Vec<u8> = receiver.try_iter().flatten().collect();
        assert_eq!(String::from_utf8_lossy(&output), "yes|unset");
        Ok(())
    }
}
