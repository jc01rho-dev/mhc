//! Port of senpi packages/coding-agent/src/core/log-file-rotation.ts.

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// A log sink that failed waits this long before it tries the file again, so it recovers.
pub const LOG_SINK_RETRY_MS: u64 = 5_000;

const ROTATION_LOCK_STALE_MS: u64 = 10_000;
/// A lock this old is cleared even when its recorded pid is alive: that pid may have been reused.
const ROTATION_LOCK_ABANDONED_MS: u64 = 10 * 60_000;

/// File paths with a rotation in flight in this process (`rotations`).
static ROTATIONS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static ROTATIONS_SETTLED: Condvar = Condvar::new();

fn exceeds_cap(file_path: &str, incoming_bytes: u64, max_bytes: u64) -> io::Result<bool> {
    match std::fs::metadata(file_path) {
        Ok(metadata) => Ok(metadata.len() + incoming_bytes > max_bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn size_of(file_path: &str) -> io::Result<Option<u64>> {
    match std::fs::metadata(file_path) {
        Ok(metadata) => Ok(Some(metadata.len())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

struct LockOwner {
    pid: u64,
    nonce: String,
}

/// The rotation lock's path for a log file: `<file>.rotate-lock`.
fn lock_path_for(file_path: &Path) -> PathBuf {
    let mut lock_path = file_path.as_os_str().to_owned();
    lock_path.push(".rotate-lock");
    PathBuf::from(lock_path)
}

fn read_lock_owner(lock_path: &Path) -> io::Result<Option<LockOwner>> {
    let text = match std::fs::read_to_string(lock_path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // The lock records `<pid>:<nonce>` (upstream `/^(\d+):(\S+)$/`).
    let trimmed = text.trim();
    let Some((pid, nonce)) = trimmed.split_once(':') else {
        return Ok(None);
    };
    if pid.is_empty()
        || !pid.bytes().all(|b| b.is_ascii_digit())
        || nonce.is_empty()
        || nonce.chars().any(char::is_whitespace)
    {
        return Ok(None);
    }
    let Ok(pid) = pid.parse::<u64>() else {
        return Ok(None);
    };
    Ok(Some(LockOwner {
        pid,
        nonce: nonce.to_owned(),
    }))
}

fn is_process_alive(pid: u64) -> bool {
    u32::try_from(pid).is_ok_and(crate::schedule::runner_lease::native_pid_alive)
}

/// Clears a stale rotation lock only once its owner is gone (senpi#2981): a stale lock whose owner still runs belongs
/// to a paused holder, and clearing it would let two processes rotate together. The owner is read again before the
/// removal, so a fresh lock taken meanwhile survives. An ownerless lock (an older release) falls back to staleness.
fn clear_stale_lock(lock_path: &Path) -> io::Result<()> {
    let age = match std::fs::metadata(lock_path) {
        Ok(metadata) => metadata
            .modified()
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .unwrap_or(Duration::ZERO),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if age <= Duration::from_millis(ROTATION_LOCK_STALE_MS) {
        return Ok(());
    }
    if let Some(owner) = read_lock_owner(lock_path)? {
        if age <= Duration::from_millis(ROTATION_LOCK_ABANDONED_MS) && is_process_alive(owner.pid) {
            return Ok(());
        }
        let current = read_lock_owner(lock_path)?;
        if current
            .as_ref()
            .is_none_or(|current| current.pid != owner.pid || current.nonce != owner.nonce)
        {
            return Ok(());
        }
    }
    match std::fs::remove_file(lock_path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(unix)]
fn private_mode(path: &str) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn private_mode(_path: &str) -> io::Result<()> {
    Ok(())
}

/// DIVERGENCE(senpi log-file-rotation.ts): upstream renames the log. The debug log is also what stdout
/// and stderr of this process and its children point at while the terminal UI runs; after a rename
/// they would fill a file that nobody caps. The content moves to the generation and the log stays
/// the same file, except for a line another process adds in between, which is lost.
#[cfg(unix)]
fn move_content(file_path: &str, generation: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    // The generation holds the same private log content as the source, so it must never exist with
    // the default umask mode: an existing file is tightened first and a new one is created 0o600.
    if std::fs::metadata(generation).is_ok() {
        private_mode(generation)?;
    }
    let mut source = std::fs::File::open(file_path)?;
    let mut target = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(generation)?;
    std::io::copy(&mut source, &mut target)?;
    target.sync_all()?;
    OpenOptions::new().write(true).open(file_path)?.set_len(0)
}

#[cfg(not(unix))]
fn move_content(file_path: &str, generation: &str) -> io::Result<()> {
    std::fs::copy(file_path, generation)?;
    private_mode(generation)?;
    OpenOptions::new().write(true).open(file_path)?.set_len(0)
}

fn rotate_log(file_path: &str, incoming_bytes: u64, max_bytes: u64) -> io::Result<()> {
    let lock_path = lock_path_for(Path::new(file_path));
    let nonce = uuid::Uuid::new_v4().to_string();
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut lock = match options.open(&lock_path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return clear_stale_lock(&lock_path);
        }
        Err(error) => return Err(error),
    };
    let rotated = (|| {
        if let Err(error) = lock.write_all(format!("{}:{nonce}", std::process::id()).as_bytes()) {
            drop(lock);
            // We created this lock with create_new, so the failed write left it without another
            // owner's content; remove it when it does not record one, rather than leaving an
            // ownerless lock behind until it goes stale.
            if matches!(read_lock_owner(&lock_path), Ok(None)) {
                let _ = std::fs::remove_file(&lock_path);
            }
            return Err(error);
        }
        drop(lock);
        let Some(size) = size_of(file_path)? else {
            return Ok(());
        };
        if size.saturating_add(incoming_bytes) <= max_bytes {
            return Ok(());
        }
        let generation = format!("{file_path}.1");
        match move_content(file_path, &generation) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            moved => moved,
        }
    })();
    // Only our own lock: another process may have taken a fresh one if ours was cleared while we held it.
    let cleanup = clear_owned_lock(&lock_path, &nonce);
    rotated.and(cleanup)
}

fn finish_rotation(file_path: &str) {
    let mut rotations = ROTATIONS.lock().unwrap_or_else(PoisonError::into_inner);
    rotations.remove(file_path);
    drop(rotations);
    ROTATIONS_SETTLED.notify_all();
}

/// Marks the rotation finished on every exit, including a panic in the rotation thread.
struct FinishRotation {
    file_path: String,
}

impl Drop for FinishRotation {
    fn drop(&mut self) {
        finish_rotation(&self.file_path);
    }
}

/// Removes the rotation lock only while it still records our own nonce: another process may have
/// cleared ours and taken a fresh one while we held it.
fn clear_owned_lock(lock_path: &Path, nonce: &str) -> io::Result<()> {
    match read_lock_owner(lock_path) {
        Ok(Some(owner)) if owner.nonce == nonce => match std::fs::remove_file(lock_path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    }
}

/// A held rotation lock, released when dropped.
pub struct LogFileLock {
    lock_path: PathBuf,
    nonce: String,
}

impl Drop for LogFileLock {
    fn drop(&mut self) {
        let _ = clear_owned_lock(&self.lock_path, &self.nonce);
    }
}

/// Takes the rotation lock for `file_path` without waiting: `Ok(None)` while another process holds
/// it or a stale one is being cleared. A caller that rewrites the same log beside a rotation holds
/// this so the two never interleave, and simply tries again later when it is busy.
pub fn try_lock_log_file(file_path: &Path) -> io::Result<Option<LogFileLock>> {
    let lock_path = lock_path_for(file_path);
    let nonce = uuid::Uuid::new_v4().to_string();
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut lock = match options.open(&lock_path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            clear_stale_lock(&lock_path)?;
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if let Err(error) = lock.write_all(format!("{}:{nonce}", std::process::id()).as_bytes()) {
        drop(lock);
        if matches!(read_lock_owner(&lock_path), Ok(None)) {
            let _ = std::fs::remove_file(&lock_path);
        }
        return Err(error);
    }
    drop(lock);
    Ok(Some(LogFileLock { lock_path, nonce }))
}

/// Schedules a rotation of `file_path` to `file_path.1` once appending `incoming_bytes` would pass `max_bytes`. The
/// append itself stays synchronous and lock-free: every append opens the file by path, so a line written while the
/// rotation renames lands in `.1` or in the fresh file, never lost (senpi#2981). Several processes append to one log
/// (engine host, CLI, desktop host), so the rotation takes an exclusive lock that records its owner (`<pid>:<nonce>`)
/// and re-checks the size while holding it (senpi#2976). One rotation per file runs at a time in a process; a failed
/// one is reported as a warning and the next append over the cap tries again.
pub fn rotate_log_if_needed(
    file_path: &str,
    incoming_bytes: u64,
    max_bytes: u64,
) -> io::Result<()> {
    let mut rotations = ROTATIONS.lock().unwrap_or_else(PoisonError::into_inner);
    if rotations.contains(file_path) || !exceeds_cap(file_path, incoming_bytes, max_bytes)? {
        return Ok(());
    }
    rotations.insert(file_path.to_owned());
    drop(rotations);
    let owned = file_path.to_owned();
    let spawned = std::thread::Builder::new()
        .name("log-rotation".to_owned())
        .spawn(move || {
            let _finish = FinishRotation {
                file_path: owned.clone(),
            };
            if let Err(error) = rotate_log(&owned, incoming_bytes, max_bytes) {
                crate::output_guard::maho_write_stderr(&format!(
                    "Warning: log rotation of {owned} failed: {error}\n"
                ));
            }
        });
    if let Err(error) = spawned {
        finish_rotation(file_path);
        return Err(error);
    }
    Ok(())
}

/// Returns once every rotation this process scheduled has finished. Every fork caller of this module is synchronous;
/// an async caller must run this on a blocking thread.
pub fn settled_log_rotations() {
    let guard = ROTATIONS.lock().unwrap_or_else(PoisonError::into_inner);
    let _guard = ROTATIONS_SETTLED
        .wait_while(guard, |rotations| !rotations.is_empty())
        .unwrap_or_else(PoisonError::into_inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locked_log(dir: &tempfile::TempDir, owner: Option<&str>, age: Duration) -> (String, String) {
        let log = dir.path().join("app.log").to_string_lossy().into_owned();
        let lock = format!("{log}.rotate-lock");
        assert!(std::fs::write(&log, "x".repeat(100)).is_ok());
        assert!(std::fs::write(&lock, owner.unwrap_or("")).is_ok());
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&lock)
            .expect("lock file");
        file.set_modified(SystemTime::now() - age)
            .expect("backdate");
        (log, lock)
    }

    #[test]
    fn rotates_only_past_the_cap_and_skips_while_another_process_holds_the_lock() {
        let Some(dir) = tempfile::tempdir().ok() else {
            panic!("tempdir")
        };
        let log = dir.path().join("app.log").to_string_lossy().into_owned();
        assert!(rotate_log_if_needed(&log, 10, 5).is_ok());
        assert!(std::fs::write(&log, "12345").is_ok());
        assert!(rotate_log_if_needed(&log, 5, 10).is_ok());
        assert!(std::path::Path::new(&log).exists());
        assert!(std::fs::write(format!("{log}.rotate-lock"), "").is_ok());
        assert!(rotate_log_if_needed(&log, 6, 10).is_ok());
        settled_log_rotations();
        assert!(std::path::Path::new(&log).exists());
        let _ = std::fs::remove_file(format!("{log}.rotate-lock"));
        let mut held = OpenOptions::new()
            .append(true)
            .open(&log)
            .expect("descriptor on the log");
        assert!(rotate_log_if_needed(&log, 6, 10).is_ok());
        settled_log_rotations();
        // Whoever has the log open goes on writing to it, not to the rotated generation.
        std::io::Write::write_all(&mut held, b"later").expect("late write");
        assert_eq!(std::fs::read_to_string(&log).ok().as_deref(), Some("later"));
        assert_eq!(
            std::fs::read_to_string(format!("{log}.1")).ok().as_deref(),
            Some("12345")
        );
        assert!(!std::path::Path::new(&format!("{log}.rotate-lock")).exists());
    }

    #[test]
    fn never_clears_a_stale_lock_whose_owner_process_is_still_alive() {
        let Some(dir) = tempfile::tempdir().ok() else {
            panic!("tempdir")
        };
        let owner = format!("{}:{}", std::process::id(), uuid::Uuid::new_v4());
        let (log, lock) = locked_log(&dir, Some(&owner), Duration::from_secs(20));
        assert!(rotate_log_if_needed(&log, 1, 10).is_ok());
        settled_log_rotations();
        assert_eq!(
            std::fs::read_to_string(&lock).ok().as_deref(),
            Some(owner.as_str())
        );
        assert!(!std::path::Path::new(&format!("{log}.1")).exists());
    }

    #[test]
    fn clears_an_abandoned_lock_even_though_its_owner_process_is_alive() {
        let Some(dir) = tempfile::tempdir().ok() else {
            panic!("tempdir")
        };
        let owner = format!("{}:{}", std::process::id(), uuid::Uuid::new_v4());
        let (log, lock) = locked_log(
            &dir,
            Some(&owner),
            Duration::from_millis(ROTATION_LOCK_ABANDONED_MS + 60_000),
        );
        // The attempt that meets the lock only clears it; the next one rotates.
        assert!(rotate_log_if_needed(&log, 1, 10).is_ok());
        settled_log_rotations();
        assert!(!std::path::Path::new(&lock).exists());
    }

    #[test]
    fn cleanup_leaves_a_lock_whose_nonce_belongs_to_another_owner() {
        let Some(dir) = tempfile::tempdir().ok() else {
            panic!("tempdir")
        };
        let other_nonce = uuid::Uuid::new_v4().to_string();
        let other = format!("{}:{other_nonce}", std::process::id());
        let (_, lock) = locked_log(&dir, Some(&other), Duration::ZERO);
        let ours = uuid::Uuid::new_v4().to_string();
        assert!(clear_owned_lock(Path::new(&lock), &ours).is_ok());
        assert_eq!(
            std::fs::read_to_string(&lock).ok().as_deref(),
            Some(other.as_str())
        );
        assert!(clear_owned_lock(Path::new(&lock), &other_nonce).is_ok());
        assert!(!std::path::Path::new(&lock).exists());
    }

    #[cfg(unix)]
    #[test]
    fn clears_a_stale_lock_whose_owner_is_gone_and_the_next_rotation_runs() {
        let Some(dir) = tempfile::tempdir().ok() else {
            panic!("tempdir")
        };
        let owner = format!("{}:{}", u32::MAX, uuid::Uuid::new_v4());
        let (log, lock) = locked_log(&dir, Some(&owner), Duration::from_secs(20));
        assert!(rotate_log_if_needed(&log, 1, 10).is_ok());
        settled_log_rotations();
        assert!(!std::path::Path::new(&lock).exists());
        assert!(rotate_log_if_needed(&log, 1, 10).is_ok());
        settled_log_rotations();
        assert_eq!(
            std::fs::read_to_string(format!("{log}.1"))
                .ok()
                .map(|s| s.len()),
            Some(100)
        );
        assert!(!std::path::Path::new(&lock).exists());
    }

    #[test]
    fn leaves_a_fresh_lock_alone_and_never_removes_a_lock_it_does_not_own() {
        let Some(dir) = tempfile::tempdir().ok() else {
            panic!("tempdir")
        };
        let owner = format!("{}:{}", std::process::id(), uuid::Uuid::new_v4());
        let (log, lock) = locked_log(&dir, Some(&owner), Duration::ZERO);
        assert!(rotate_log_if_needed(&log, 1, 10).is_ok());
        settled_log_rotations();
        assert_eq!(
            std::fs::read_to_string(&lock).ok().as_deref(),
            Some(owner.as_str())
        );
        assert!(!std::path::Path::new(&format!("{log}.1")).exists());
    }

    #[test]
    fn the_log_lock_is_exclusive_and_released_on_drop() {
        let Some(dir) = tempfile::tempdir().ok() else {
            panic!("tempdir")
        };
        let log = dir.path().join("app.log");
        let held = try_lock_log_file(&log).expect("lock").expect("first lock");
        assert!(try_lock_log_file(&log).expect("try").is_none());
        drop(held);
        assert!(try_lock_log_file(&log).expect("try").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn rotated_generation_is_private_even_when_it_already_exists() {
        use std::os::unix::fs::PermissionsExt;
        let Some(dir) = tempfile::tempdir().ok() else {
            panic!("tempdir")
        };
        let log = dir.path().join("app.log").to_string_lossy().into_owned();
        let generation = format!("{log}.1");
        assert!(std::fs::write(&log, "x".repeat(100)).is_ok());
        assert!(std::fs::write(&generation, "old").is_ok());
        assert!(
            std::fs::set_permissions(&generation, std::fs::Permissions::from_mode(0o644)).is_ok()
        );
        assert!(rotate_log_if_needed(&log, 5, 10).is_ok());
        settled_log_rotations();
        assert_eq!(
            std::fs::metadata(&generation)
                .ok()
                .map(|metadata| metadata.permissions().mode() & 0o777),
            Some(0o600)
        );
    }

    #[test]
    fn keeps_appends_synchronous_so_a_line_over_the_cap_is_never_lost() {
        let Some(dir) = tempfile::tempdir().ok() else {
            panic!("tempdir")
        };
        let log = dir.path().join("app.log").to_string_lossy().into_owned();
        assert!(std::fs::write(&log, "x".repeat(100)).is_ok());
        assert!(rotate_log_if_needed(&log, 5, 10).is_ok());
        let mut append = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&log)
            .expect("append");
        assert!(append.write_all(b"line\n").is_ok());
        drop(append);
        settled_log_rotations();
        let mut written = std::fs::read_to_string(&log).unwrap_or_default();
        written.push_str(&std::fs::read_to_string(format!("{log}.1")).unwrap_or_default());
        assert!(written.contains("line\n"));
    }
}
