//! Port of senpi `terminal/monitor-state-dir.ts`: the per-session persistence dir for the
//! terminal lease, manifest and per-monitor state dirs.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

/// `terminalStateDir`: `None` when the context carries no durable absolute session dir or runs a
/// one-shot `print`/`json` turn, which has no later generation to restore into.
pub fn terminal_state_dir(ctx: Option<&maho_ext_api::ExtensionContext>) -> Option<PathBuf> {
    let ctx = ctx?;
    if matches!(
        ctx.mode,
        maho_ext_api::ExtensionMode::Print | maho_ext_api::ExtensionMode::Json
    ) {
        return None;
    }
    terminal_state_dir_for(
        maho_ext_api::SessionManager::get_session_dir(ctx.session_manager.as_ref()).as_deref(),
    )
}

/// The path half of `terminalStateDir`, for callers that already hold the session dir.
pub fn terminal_state_dir_for(session_dir: Option<&Path>) -> Option<PathBuf> {
    let session_dir = session_dir?;
    if session_dir.as_os_str().is_empty() || !session_dir.is_absolute() {
        return None;
    }
    Some(session_dir.join("extensions").join("terminal"))
}

pub fn monitor_state_dir(terminal_dir: &Path, monitor_id: &str) -> PathBuf {
    terminal_dir.join("state").join(monitor_id)
}

pub async fn ensure_monitor_state_dir(
    terminal_dir: &Path,
    monitor_id: &str,
) -> std::io::Result<PathBuf> {
    ensure_monitor_state_dir_sync(terminal_dir, monitor_id)
}

/// The synchronous body of `ensure_monitor_state_dir`, for the spawn paths that run under the
/// manager's std mutex.
pub fn ensure_monitor_state_dir_sync(
    terminal_dir: &Path,
    monitor_id: &str,
) -> std::io::Result<PathBuf> {
    let dir = monitor_state_dir(terminal_dir, monitor_id);
    // The crate's tokio has no `fs` feature; a single mkdir is not worth a blocking-pool hop.
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    Ok(dir)
}

pub async fn remove_monitor_state_dir(
    terminal_dir: &Path,
    monitor_id: &str,
) -> std::io::Result<()> {
    remove_monitor_state_dir_sync(terminal_dir, monitor_id)
}

/// One removal of a dir at a time.
type RemovalLock = Mutex<()>;

/// The lock that serializes the removals of `path`: a killed watch is removed by both the kill and the
/// monitor-ended sink, and one of two concurrent recursive removals can fail (senpi#2883).
fn removal_lock(path: &Path) -> Arc<RemovalLock> {
    static LOCKS: Mutex<BTreeMap<PathBuf, Weak<RemovalLock>>> = Mutex::new(BTreeMap::new());
    let mut locks = LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
        return lock;
    }
    locks.retain(|_, lock| lock.strong_count() > 0);
    let lock = Arc::new(RemovalLock::default());
    locks.insert(path.to_path_buf(), Arc::downgrade(&lock));
    lock
}

/// The synchronous body of `remove_monitor_state_dir`, for the monitor-ended sink, which runs
/// inside the registry's settle path.
pub fn remove_monitor_state_dir_sync(terminal_dir: &Path, monitor_id: &str) -> std::io::Result<()> {
    let dir = monitor_state_dir(terminal_dir, monitor_id);
    let lock = removal_lock(&dir);
    let _guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match std::fs::remove_dir_all(&dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Drops the restore state dir of a monitor that already stopped; a failure is returned as text,
/// never thrown, so a killed watch is still reported as killed (senpi#2883).
pub fn drop_stopped_monitor_state_dir(terminal_dir: &Path, monitor_id: &str) -> Option<String> {
    match remove_monitor_state_dir_sync(terminal_dir, monitor_id) {
        Ok(()) => None,
        Err(error) => Some(format!(
            "stopped, but its state dir could not be removed: {}: {error}",
            monitor_state_dir(terminal_dir, monitor_id).display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_dir_requires_an_absolute_session_dir() {
        assert_eq!(terminal_state_dir_for(None), None);
        assert_eq!(terminal_state_dir_for(Some(Path::new(""))), None);
        assert_eq!(terminal_state_dir_for(Some(Path::new("relative"))), None);
        let root = std::env::temp_dir();
        assert_eq!(
            terminal_state_dir_for(Some(&root)),
            Some(root.join("extensions").join("terminal"))
        );
    }

    /// senpi#2883: a failed removal does not poison the path; a later removal tries again.
    #[test]
    fn a_failed_removal_is_retried_and_successful_removal_is_shared() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state)?;
        let blocker = state.join("mon_retry");
        std::fs::write(&blocker, b"not a directory")?;
        let reason = drop_stopped_monitor_state_dir(dir.path(), "mon_retry")
            .expect("removing a file as a directory fails");
        assert!(reason.starts_with("stopped, but its state dir could not be removed: "));
        std::fs::remove_file(&blocker)?;
        assert_eq!(
            drop_stopped_monitor_state_dir(dir.path(), "mon_retry"),
            None
        );
        let created = ensure_monitor_state_dir_sync(dir.path(), "mon_concurrent")?;
        let root = dir.path().to_path_buf();
        let first = std::thread::spawn({
            let root = root.clone();
            move || remove_monitor_state_dir_sync(&root, "mon_concurrent")
        });
        let second =
            std::thread::spawn(move || remove_monitor_state_dir_sync(&root, "mon_concurrent"));
        first
            .join()
            .expect("first removal thread")
            .expect("first removal");
        second
            .join()
            .expect("second removal thread")
            .expect("second removal");
        assert!(!created.exists());
        Ok(())
    }

    #[tokio::test]
    async fn ensure_and_remove_monitor_state_dir() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let created = ensure_monitor_state_dir(dir.path(), "mon_1").await?;
        assert_eq!(created, dir.path().join("state").join("mon_1"));
        assert!(created.is_dir());
        remove_monitor_state_dir(dir.path(), "mon_1").await?;
        assert!(!created.exists());
        remove_monitor_state_dir(dir.path(), "mon_1").await
    }
}
