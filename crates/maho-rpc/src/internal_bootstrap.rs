//! The engine's internal key bootstrap (senpi `internal-bootstrap.ts`, senpi#3795, senpi#4839): a supervised POSIX
//! host reads the 32-byte memory-only internal key its supervisor wrote once to the inherited descriptor
//! `SENPI_RPC_INTERNAL_KEY_FD` names, then closes that descriptor so no descendant inherits the key pipe. The host
//! never reads, closes or replaces fd 0. A launcher that keeps the descriptor open without sending the key would
//! leave the read blocked forever, so a separate thread enforces the 2 s bound and SIGKILLs the process when it
//! expires.
//!
//! It must run before anything can spawn a descendant that would inherit the key descriptor. The CLI entry calls
//! `init_internal_host_bootstrap` and removes `SENPI_RPC_INTERNAL_KEY_FD` from the process environment (descendants
//! must never bootstrap again); this crate cannot write the process environment.
#[cfg(unix)]
use crate::host_supervisor_log::install_supervised_host_log_prefix_with;
#[cfg(unix)]
use crate::host_supervisor_log::write_stderr_line;
use std::collections::HashMap;
use std::sync::OnceLock;

pub const INTERNAL_KEY_FD_ENV: &str = maho_tools::env_scrub::INTERNAL_KEY_FD_ENV;
pub const INTERNAL_KEY_DEADLINE_MS: u64 = 2000;
/// Lowest descriptor allowed for the inherited internal key pipe: strictly above stdio (`0..=2`),
/// `HOST_CHILD_WATCH_FD` (`3`), and `MCP_PRESENTER_BOOTSTRAP_FD` (`4`, which the presenter
/// `/bin/sh` wrapper rebinds at `exec` time).
pub const INTERNAL_KEY_MIN_FD: i32 = crate::mcp_presenter_bootstrap::MCP_PRESENTER_BOOTSTRAP_FD + 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InternalHostBootstrap {
    pub key: [u8; 32],
    /// The reopened key descriptor (lifetime binding); `None` when the reopen is unavailable (a Linux socketpair).
    pub lifetime_fd: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InternalBootstrapError(pub String);

/// Arms the deadline on its own thread; the returned closure reports the read finished.
#[cfg(unix)]
fn arm_key_deadline() -> impl FnOnce() {
    let (done, watcher) = arm_key_deadline_after(
        std::time::Duration::from_millis(INTERNAL_KEY_DEADLINE_MS),
        || {
            write_stderr_line(&format!(
                "senpi rpc host: internal_key_unavailable: no key within {INTERNAL_KEY_DEADLINE_MS}ms"
            ));
            let _ = rustix::process::kill_process(
                rustix::process::getpid(),
                rustix::process::Signal::KILL,
            );
        },
    );
    move || {
        done();
        let _ = watcher.join();
    }
}

/// The deadline watcher with its bound and expiry action injected; also returns the watcher thread.
#[cfg(unix)]
fn arm_key_deadline_after(
    bound: std::time::Duration,
    expire: impl FnOnce() + Send + 'static,
) -> (impl FnOnce(), std::thread::JoinHandle<()>) {
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let watcher = std::thread::spawn(move || {
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = finished.recv_timeout(bound) {
            expire();
        }
    });
    (
        move || {
            let _ = done.send(());
        },
        watcher,
    )
}

/// Reads the 32-byte key with the read, clock and retry pause injected. Fails on EOF, a read error, or the clock
/// reaching the deadline before the key is complete.
#[cfg(unix)]
fn read_key(
    mut read: impl FnMut(&mut [u8]) -> Result<usize, rustix::io::Errno>,
    mut now: impl FnMut() -> std::time::Instant,
    mut pause: impl FnMut(),
) -> Result<[u8; 32], InternalBootstrapError> {
    let unavailable = || InternalBootstrapError("internal_key_unavailable".into());
    let mut key = [0u8; 32];
    let deadline = now() + std::time::Duration::from_millis(INTERNAL_KEY_DEADLINE_MS);
    let mut offset = 0;
    while offset < key.len() {
        if now() >= deadline {
            return Err(unavailable());
        }
        match read(&mut key[offset..]) {
            Ok(0) => return Err(unavailable()),
            Ok(count) => offset += count,
            Err(rustix::io::Errno::AGAIN) | Err(rustix::io::Errno::INTR) => pause(),
            Err(_) => return Err(unavailable()),
        }
    }
    Ok(key)
}

#[cfg(unix)]
fn bootstrap(
    env: &HashMap<String, String>,
) -> Result<Option<InternalHostBootstrap>, InternalBootstrapError> {
    use std::os::fd::IntoRawFd;
    let Some(named) = env.get(INTERNAL_KEY_FD_ENV) else {
        return Ok(None);
    };
    // senpi#8515: this process's first stderr lines are written here, into its generation's shared log.
    install_supervised_host_log_prefix_with(env);
    // The descriptor the supervisor named: an inherited fd strictly above stdio (0..=2),
    // HOST_CHILD_WATCH_FD (3), and MCP_PRESENTER_BOOTSTRAP_FD (4).
    let fd = (!named.is_empty() && named.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| named.parse::<i32>().ok())
        .flatten()
        .filter(|fd| *fd >= INTERNAL_KEY_MIN_FD)
        .ok_or_else(|| {
            InternalBootstrapError("internal_key_unavailable: invalid key descriptor".into())
        })?;
    if !descriptor_is_open(fd) {
        return Err(InternalBootstrapError(
            "internal_key_unavailable: invalid key descriptor".into(),
        ));
    }
    let key_fd = adopt_key_descriptor(fd);
    let read_finished = arm_key_deadline();
    let mut lifetime_fd = None;
    let read = read_key(
        |buffer| rustix::io::read(&key_fd, buffer),
        std::time::Instant::now,
        || std::thread::sleep(std::time::Duration::from_millis(5)),
    );
    let (key, failure) = match read {
        Ok(key) => (key, None),
        Err(error) => ([0u8; 32], Some(error)),
    };
    if failure.is_none() {
        // close-on-exec: no descendant inherits this lifetime fd.
        match std::fs::File::open(format!("/dev/fd/{}", fd)) {
            Ok(file) => lifetime_fd = Some(file.into_raw_fd()),
            // A Linux socketpair returns ENXIO. Every reopen failure has the same safe fallback.
            Err(_) => write_stderr_line(
                "senpi rpc host: key pipe lifetime reopen unavailable; using supervisor identity poll",
            ),
        }
    }
    read_finished();
    // Runs on success and failure alike, so no descendant inherits the key pipe. The key never travels on fd 0, which
    // this process never closes or replaces: nothing has to win a descriptor back (senpi#4839).
    drop(key_fd);
    if let Some(failure) = failure {
        return Err(failure);
    }
    Ok(Some(InternalHostBootstrap { key, lifetime_fd }))
}

/// Whether `fd` is an open descriptor: `fcntl(F_GETFD)` answers `-1`/EBADF for a closed number, so a stale
/// `SENPI_RPC_INTERNAL_KEY_FD` is refused before anything adopts or closes a descriptor it does not own.
#[cfg(unix)]
#[allow(unsafe_code)]
fn descriptor_is_open(fd: i32) -> bool {
    // SAFETY: `fcntl(F_GETFD)` takes no pointers and only reports whether `fd` is open (`-1`/EBADF otherwise).
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    flags != -1
}

/// Takes ownership of the key descriptor the supervisor named, so dropping it closes it exactly once.
#[cfg(unix)]
#[allow(unsafe_code)]
fn adopt_key_descriptor(fd: i32) -> std::os::fd::OwnedFd {
    use std::os::fd::FromRawFd;
    // SAFETY: the supervisor hands this process the read end of its key pipe at `fd`
    // (`INTERNAL_KEY_MIN_FD` or above, clear of stdio and fixed bootstrap slots) and nothing else
    // in the process knows that number; the bootstrap runs before anything can open, close or
    // inherit it, and the returned owner is the only one that ever closes it.
    unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }
}

#[cfg(not(unix))]
fn bootstrap(
    _env: &HashMap<String, String>,
) -> Result<Option<InternalHostBootstrap>, InternalBootstrapError> {
    Ok(None)
}

static BOOTSTRAP: OnceLock<Option<InternalHostBootstrap>> = OnceLock::new();

/// Runs the bootstrap once, before the CLI graph can read stdin. An error is fatal for the host: the caller exits.
pub fn init_internal_host_bootstrap(
    env: &HashMap<String, String>,
) -> Result<(), InternalBootstrapError> {
    if BOOTSTRAP.get().is_some() {
        return Ok(());
    }
    let result = bootstrap(env)?;
    let _ = BOOTSTRAP.set(result);
    Ok(())
}

/// senpi `getInternalHostBootstrap`: the key and lifetime descriptor, when this host was launched with one.
pub fn get_internal_host_bootstrap() -> Option<&'static InternalHostBootstrap> {
    BOOTSTRAP.get().and_then(Option::as_ref)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_host_without_the_key_descriptor_does_not_bootstrap() {
        assert_eq!(bootstrap(&HashMap::new()), Ok(None));
    }

    #[cfg(unix)]
    #[test]
    fn a_closed_key_descriptor_above_the_minimum_is_rejected() {
        // A number past any open-descriptor table: `fcntl(F_GETFD)` answers EBADF, so the bootstrap
        // refuses before adopting (and closing) a descriptor it does not own.
        let env = HashMap::from([(INTERNAL_KEY_FD_ENV.to_owned(), "2000000000".to_owned())]);
        assert_eq!(
            bootstrap(&env),
            Err(InternalBootstrapError(
                "internal_key_unavailable: invalid key descriptor".into()
            ))
        );
    }
    #[cfg(unix)]
    #[test]
    fn an_invalid_key_descriptor_is_rejected() {
        for named in ["", "0", "2", "3", "4", "-1", "+5", "five"] {
            let env = HashMap::from([(INTERNAL_KEY_FD_ENV.to_owned(), named.to_owned())]);
            assert_eq!(
                bootstrap(&env),
                Err(InternalBootstrapError(
                    "internal_key_unavailable: invalid key descriptor".into()
                )),
                "{named}"
            );
        }
    }

    /// senpi#4839: the key is read from the descriptor the supervisor names, which the bootstrap then closes, while
    /// fd 0 stays exactly what it was.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_key_is_read_from_the_named_descriptor_and_stdin_is_left_alone() {
        use std::os::fd::{AsRawFd, IntoRawFd};
        let (read_end, write_end) = rustix::pipe::pipe().unwrap();
        let read_end = if read_end.as_raw_fd() < INTERNAL_KEY_MIN_FD {
            rustix::io::fcntl_dupfd_cloexec(&read_end, INTERNAL_KEY_MIN_FD).unwrap()
        } else {
            read_end
        };
        let key = [7u8; 32];
        std::io::Write::write_all(&mut std::fs::File::from(write_end), &key).unwrap();
        let stdin = std::fs::read_link("/proc/self/fd/0").ok();
        let raw_fd = read_end.into_raw_fd();
        let before = std::fs::read_link(format!("/proc/self/fd/{raw_fd}")).ok();
        assert!(
            before.is_some(),
            "key descriptor {raw_fd} must exist before bootstrap"
        );
        let env = HashMap::from([(INTERNAL_KEY_FD_ENV.to_owned(), raw_fd.to_string())]);
        let bootstrapped = bootstrap(&env).unwrap().expect("a keyed host bootstraps");
        assert_eq!(bootstrapped.key, key);
        assert_eq!(std::fs::read_link("/proc/self/fd/0").ok(), stdin);
        assert_ne!(
            std::fs::read_link(format!("/proc/self/fd/{raw_fd}")).ok(),
            before,
            "key descriptor {raw_fd} must be closed after bootstrap"
        );
        if let Some(lifetime_fd) = bootstrapped.lifetime_fd {
            drop(adopt_key_descriptor(lifetime_fd));
        }
    }

    /// A scripted stdin on a fake clock: each step advances the clock, then reads that many 7 bytes (or fails).
    #[cfg(unix)]
    fn scripted(
        steps: Vec<(u64, Result<usize, rustix::io::Errno>)>,
    ) -> (Result<[u8; 32], InternalBootstrapError>, usize) {
        let start = std::time::Instant::now();
        let clock = std::cell::Cell::new(start);
        let mut steps = steps.into_iter();
        let mut pauses = 0;
        let result = read_key(
            |buffer| {
                let (advance_ms, step) = steps.next().expect("read past the script");
                clock.set(clock.get() + std::time::Duration::from_millis(advance_ms));
                step.inspect(|&count| {
                    buffer[..count].fill(7);
                })
            },
            || clock.get(),
            || pauses += 1,
        );
        (result, pauses)
    }

    #[cfg(unix)]
    #[test]
    fn assembles_a_fragmented_key_across_eagain_and_eintr() {
        let (result, pauses) = scripted(vec![
            (0, Ok(10)),
            (0, Err(rustix::io::Errno::AGAIN)),
            (1999, Err(rustix::io::Errno::INTR)),
            (0, Ok(22)),
        ]);
        assert_eq!(result, Ok([7; 32]));
        assert_eq!(pauses, 2);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_an_eof_or_a_read_error_before_the_whole_key() {
        for last in [Ok(0), Err(rustix::io::Errno::BADF)] {
            let (result, _) = scripted(vec![(0, Ok(31)), (0, last)]);
            assert_eq!(result.expect_err("refused").0, "internal_key_unavailable");
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_key_still_incomplete_at_the_2_s_deadline() {
        // The clock reaches the deadline during a retry; the next read is never attempted.
        let (result, pauses) = scripted(vec![
            (0, Ok(16)),
            (INTERNAL_KEY_DEADLINE_MS, Err(rustix::io::Errno::AGAIN)),
        ]);
        assert_eq!(result.expect_err("refused").0, "internal_key_unavailable");
        assert_eq!(pauses, 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_deadline_watcher_fires_only_when_the_read_never_finishes() {
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = fired.clone();
        let (finished, watcher) =
            arm_key_deadline_after(std::time::Duration::from_secs(3600), move || {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            });
        finished();
        watcher.join().expect("watcher");
        assert!(!fired.load(std::sync::atomic::Ordering::SeqCst));

        let flag = fired.clone();
        let (_unfinished, watcher) = arm_key_deadline_after(std::time::Duration::ZERO, move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        watcher.join().expect("watcher");
        assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
    }
}
