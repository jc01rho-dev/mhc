//! Port of senpi packages/coding-agent/src/core/credential-pool/state-file.ts.
//!
//! The pool state file's lock, lock-free read, and atomic replace. Lock acquisition is the workspace
//! lockfile policy (`acquire_lock_async`), which already queues and retries within the budget.

use std::cell::Cell;
use std::path::Path;
use std::time::Instant;

use maho_support::{AtomicStep, is_sharing_violation, replace_file_with};

use crate::lockfile_policy::{CredentialStoreBusyError, LockGuard, acquire_lock_async};

/// Waits for the file lock within `budget_ms`, then fails naming the lock and the wait.
pub async fn acquire_state_file_lock(
    path: &str,
    budget_ms: u64,
) -> Result<LockGuard, CredentialStoreBusyError> {
    acquire_lock_async(path, budget_ms).await
}

/// The file's content, or `None` when it does not exist yet. Bytes that are not UTF-8 are replaced,
/// as upstream reads them, so a damaged document fails to parse instead of failing to load.
pub fn read_state_file(path: &str) -> std::io::Result<Option<String>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Debug)]
pub enum StateFileWriteError {
    Io(std::io::Error),
    /// A transient refusal outlasted the retries; reads as a busy store.
    Busy(CredentialStoreBusyError),
}

impl std::fmt::Display for StateFileWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => std::fmt::Display::fmt(error, f),
            Self::Busy(error) => f.write_str(&error.message()),
        }
    }
}

impl std::error::Error for StateFileWriteError {}

/// Stages the document beside the file and renames it over the target, so a reader that takes no lock
/// always sees one complete document. The file is always owner-only (0o600), also when it was wider
/// before, and a symlink stays a link. A replace that Windows refuses transiently (antivirus, the
/// indexer, a lock-free reader) is retried; a refusal that outlasts the retries reads as a busy store.
///
/// The write owns `guard`: a caller that is cancelled leaves the write running, and the lock must
/// not be free before it ends.
pub async fn write_state_file_atomic(
    path: &str,
    content: &str,
    guard: LockGuard,
) -> Result<(), StateFileWriteError> {
    write_state_file_atomic_with(path, content, guard, |_| Ok(())).await
}

/// [`write_state_file_atomic`] with a hook before each step (tests).
async fn write_state_file_atomic_with(
    path: &str,
    content: &str,
    guard: LockGuard,
    hook: impl Fn(AtomicStep) -> std::io::Result<()> + Send + 'static,
) -> Result<(), StateFileWriteError> {
    let started = Instant::now();
    let target = path.to_owned();
    let content = content.to_owned();
    tokio::task::spawn_blocking(move || {
        let target = Path::new(&target);
        let renaming = Cell::new(false);
        guard
            .assert_held()
            .map_err(std::io::Error::other)
            .and_then(|()| {
                replace_file_with(target, content.as_bytes(), Some(0o600), &|step| {
                    renaming.set(step == AtomicStep::Rename);
                    hook(step)
                })
            })
            .map_err(|error| (renaming.get(), error))
    })
    .await
    .unwrap_or_else(|error| Err((false, std::io::Error::other(error))))
    .map_err(|(renaming, error)| {
        // Only the rename is retried. The same code from an earlier step is a real failure.
        if renaming && is_sharing_violation(&error) {
            let waited = started.elapsed().as_millis() as u64;
            StateFileWriteError::Busy(CredentialStoreBusyError::new(
                format!("{path}: {error}"),
                waited,
            ))
        } else {
            StateFileWriteError::Io(error)
        }
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn reads_a_missing_file_as_absent() {
        let dir = tempfile::tempdir().ok();
        let path = dir
            .as_ref()
            .map(|dir| dir.path().join("missing.json"))
            .unwrap_or_default();
        assert!(matches!(read_state_file(&path.to_string_lossy()), Ok(None)));
    }

    #[tokio::test]
    async fn replaces_the_file_atomically_and_leaves_no_temp_behind() {
        let Some(dir) = tempfile::tempdir().ok() else {
            panic!("tempdir")
        };
        let path = dir.path().join("state.json").to_string_lossy().into_owned();
        for content in ["{\"a\":1}", "{\"a\":2}"] {
            let guard = acquire_state_file_lock(&path, 1_000).await.expect("lock");
            write_state_file_atomic(&path, content, guard)
                .await
                .expect("write");
        }
        assert_eq!(
            read_state_file(&path).ok().flatten().as_deref(),
            Some("{\"a\":2}")
        );
        // The lock leaves its `.reclaim` file, so only staged files count.
        let staged = std::fs::read_dir(dir.path())
            .expect("entries")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(staged, 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0);
            assert_eq!(mode, 0o600);
        }
    }

    #[tokio::test]
    async fn only_a_refused_rename_reads_as_a_busy_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.json").to_string_lossy().into_owned();
        for (refused, busy) in [
            (AtomicStep::CreateTemp, false),
            (AtomicStep::Rename, cfg!(windows)),
        ] {
            let guard = acquire_state_file_lock(&path, 1_000).await.expect("lock");
            // ERROR_ACCESS_DENIED on Windows, EIO elsewhere.
            let error = write_state_file_atomic_with(&path, "new", guard, move |step| {
                if step == refused {
                    Err(std::io::Error::from_raw_os_error(5))
                } else {
                    Ok(())
                }
            })
            .await
            .expect_err("refused");
            assert_eq!(
                matches!(error, StateFileWriteError::Busy(_)),
                busy,
                "{refused:?}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn a_cancelled_write_keeps_the_lock_until_it_ends() {
        const LIMIT: Duration = Duration::from_secs(10);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.json").to_string_lossy().into_owned();
        let guard = acquire_state_file_lock(&path, 1_000).await.expect("lock");
        let lock = guard.path().to_path_buf();
        let (reached, mut at_rename) = tokio::sync::mpsc::unbounded_channel();
        let (resume, resumed) = std::sync::mpsc::channel::<()>();
        let caller = tokio::spawn({
            let path = path.clone();
            async move {
                write_state_file_atomic_with(&path, "new", guard, move |step| {
                    if step == AtomicStep::Rename {
                        let _ = reached.send(());
                        resumed.recv_timeout(LIMIT).map_err(std::io::Error::other)?;
                    }
                    Ok(())
                })
                .await
            }
        });
        tokio::time::timeout(LIMIT, at_rename.recv())
            .await
            .expect("the write starts")
            .expect("the write reaches the rename");
        caller.abort();
        assert!(caller.await.expect_err("cancelled").is_cancelled());
        assert!(lock.exists(), "the detached write still holds the lock");
        resume.send(()).expect("the write waits");
        let _next = acquire_state_file_lock(&path, 10_000).await.expect("lock");
        assert_eq!(
            read_state_file(&path).expect("read").as_deref(),
            Some("new")
        );
    }
}
