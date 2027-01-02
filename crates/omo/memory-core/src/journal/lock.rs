//! Inter-process and in-process lock primitives for transcript journal state.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::journal::store::JournalError;
use crate::locks::process_identity::start_identities_conflict;

/// Maximum duration in milliseconds to retry acquiring a lock before timing out.
pub const ACQUISITION_WAIT_MS: u64 = 5_000;

/// Delay in milliseconds between retry attempts when lock is contested.
pub const RETRY_DELAY_MS: u64 = 10;

/// Error raised when lock acquisition wait deadline expires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalLockTimeoutError {
    pub lock_path: PathBuf,
    pub retriable: bool,
}

impl JournalLockTimeoutError {
    /// Create a new timeout error for the given lock path.
    pub fn new(lock_path: impl Into<PathBuf>) -> Self {
        Self {
            lock_path: lock_path.into(),
            retriable: true,
        }
    }
}

impl std::fmt::Display for JournalLockTimeoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Timed out acquiring transcript journal lock: {}",
            self.lock_path.display()
        )
    }
}

impl std::error::Error for JournalLockTimeoutError {}

/// Process liveness status.
pub use crate::locks::process_identity::ProcessLiveness;

/// Check whether a process ID is currently alive.
pub fn get_pid_liveness(pid: u32) -> ProcessLiveness {
    if pid == 0 {
        return ProcessLiveness::Dead;
    }
    crate::locks::process_identity::get_pid_liveness(pid)
}

/// Read an OS-specific start identity for process reuse detection.
pub fn get_process_start_identity(pid: u32) -> Option<String> {
    crate::locks::process_identity::get_process_start_identity(pid)
}

struct OwnerPayload {
    pid: u32,
    start_identity: String,
}

fn path_stat(lock_path: &Path) -> Option<fs::Metadata> {
    match fs::metadata(lock_path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(_) => None,
    }
}

fn read_raw_if_present(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn unlink_if_present(lock_path: &Path) -> io::Result<()> {
    match fs::remove_file(lock_path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn sibling(lock_path: &Path, kind: &str) -> PathBuf {
    let mut name = lock_path.as_os_str().to_owned();
    name.push(format!(
        ".{kind}-{}-{}",
        std::process::id(),
        crate::support::random::random_id()
    ));
    PathBuf::from(name)
}

/// Atomically removes `lock_path` only if its exact bytes equal `expected_raw`: rename-then-inspect
/// restores a lock a third contender published meanwhile, so a stale reclaimer never deletes it.
fn remove_journal_lock_if_matches(lock_path: &Path, expected_raw: &str) -> io::Result<bool> {
    let tombstone = sibling(lock_path, "reaping");
    match fs::rename(lock_path, &tombstone) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let Some(moved) = read_raw_if_present(&tombstone)? else {
        return Ok(true);
    };
    if moved == expected_raw {
        let _ = unlink_if_present(&tombstone);
        return Ok(true);
    }
    let restored = match fs::hard_link(&tombstone, lock_path) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        result => result,
    };
    let _ = unlink_if_present(&tombstone);
    restored.map(|()| false)
}

fn parse_owner(raw: &str) -> Option<OwnerPayload> {
    let mut lines = raw.trim_end().split('\n');
    let pid_text = lines.next()?.trim();
    let pid: u32 = pid_text.parse().ok()?;
    if pid == 0 {
        return None;
    }
    let start_identity = lines.next().unwrap_or("").to_string();
    Some(OwnerPayload {
        pid,
        start_identity,
    })
}

fn is_owner_dead(owner: &OwnerPayload) -> bool {
    match get_pid_liveness(owner.pid) {
        ProcessLiveness::Dead => return true,
        ProcessLiveness::Unknown => return false,
        ProcessLiveness::Alive => {}
    }
    if owner.start_identity.is_empty() || owner.start_identity == "unavailable" {
        return false;
    }
    let Some(actual) = get_process_start_identity(owner.pid) else {
        return false;
    };
    actual != "unavailable" && start_identities_conflict(&owner.start_identity, &actual)
}

// Releases the lock file on every exit, including a task panic, when this holder still owns it.
struct AcquiredOwner<'a> {
    path: &'a Path,
    file: Option<File>,
    payload: &'a str,
}

impl Drop for AcquiredOwner<'_> {
    fn drop(&mut self) {
        let Some(file) = self.file.take() else {
            return;
        };
        let still_linked = link_count(&file) > 0;
        let ours = same_file_identity(&file, self.path, self.payload);
        drop(file);
        if still_linked && ours {
            let _ = unlink_if_present(self.path);
        }
    }
}

/// True when `path` still names the open file, so a replacement owner is never unlinked.
#[cfg(unix)]
fn same_file_identity(file: &File, path: &Path, _payload: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(opened) = file.metadata() else {
        return false;
    };
    let Ok(current) = fs::symlink_metadata(path) else {
        return false;
    };
    opened.dev() == current.dev() && opened.ino() == current.ino()
}

/// Off Unix there is no inode to compare: the file that owns the lock must still carry exactly the
/// payload this holder published, so a replacement owner is never unlinked.
#[cfg(not(unix))]
fn same_file_identity(file: &File, path: &Path, payload: &str) -> bool {
    let Ok(opened) = file.metadata() else {
        return false;
    };
    let Ok(current) = fs::metadata(path) else {
        return false;
    };
    opened.len() == current.len()
        && fs::read_to_string(path).is_ok_and(|content| content == payload)
}

enum DirectoryGuard {
    /// Held for the whole acquisition and task; dropping it releases the guard.
    Held {
        _file: File,
    },
    Busy,
    /// The filesystem or platform has no working directory lock.
    Unavailable,
    /// Opening or locking the guard failed; the original error is kept so the caller sees why.
    Failed(io::Error),
}

#[cfg(unix)]
fn try_lock_directory(lock_path: &Path) -> DirectoryGuard {
    use crate::locks::os_file_lock::{OsLockAttempt, try_lock_exclusive};
    use std::os::fd::AsRawFd;
    let Some(parent) = lock_path.parent() else {
        return DirectoryGuard::Failed(io::Error::new(
            ErrorKind::InvalidInput,
            "journal lock path has no parent directory",
        ));
    };
    let directory = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let file = match File::open(directory) {
        Ok(file) => file,
        Err(error) => return DirectoryGuard::Failed(error),
    };
    match try_lock_exclusive(file.as_raw_fd()) {
        OsLockAttempt::Acquired => DirectoryGuard::Held { _file: file },
        OsLockAttempt::Busy => DirectoryGuard::Busy,
        OsLockAttempt::Unavailable { .. } => DirectoryGuard::Unavailable,
        OsLockAttempt::Failed { errno } => {
            DirectoryGuard::Failed(io::Error::from_raw_os_error(errno))
        }
    }
}

/// Windows has no directory flock: an exclusive open (share mode 0) of a dedicated guard file is
/// held for the whole acquisition and released by the OS when the handle closes or the process dies,
/// so there is no stale guard to reclaim. The guard file itself is never removed.
#[cfg(windows)]
fn try_lock_directory(lock_path: &Path) -> DirectoryGuard {
    use std::os::windows::fs::OpenOptionsExt;
    let mut name = lock_path.as_os_str().to_owned();
    name.push(".guard");
    let guard_path = PathBuf::from(name);
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .share_mode(0)
        .open(&guard_path)
    {
        Ok(file) => DirectoryGuard::Held { _file: file },
        Err(error) if matches!(error.raw_os_error(), Some(5 | 32 | 33)) => DirectoryGuard::Busy,
        Err(error) => DirectoryGuard::Failed(error),
    }
}

#[cfg(not(any(unix, windows)))]
fn try_lock_directory(_lock_path: &Path) -> DirectoryGuard {
    DirectoryGuard::Unavailable
}

/// Turn a guard attempt into the held/busy state or the exact failure the caller must report: a
/// missing or unreadable directory, or a failed flock, keeps its own `io::Error`.
fn lock_directory_guard(lock_path: &Path) -> Result<DirectoryGuard, JournalError> {
    match try_lock_directory(lock_path) {
        DirectoryGuard::Failed(error) => Err(JournalError::Io(error)),
        DirectoryGuard::Unavailable => Err(JournalError::Io(io::Error::other(
            "no safe journal lock guard is available on this filesystem",
        ))),
        guard => Ok(guard),
    }
}

fn link_count(file: &File) -> u64 {
    let Ok(metadata) = file.metadata() else {
        return 0;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.nlink()
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        1
    }
}

fn create_exclusive(lock_path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(lock_path)
}

fn write_owner(file: &mut File, payload: &str) -> io::Result<()> {
    file.write_all(payload.as_bytes())
        .and_then(|()| file.flush())
}

/// Attempt to reclaim a stale lock file left by a dead process or abandoned mid-acquisition.
pub fn try_reclaim_stale_lock(lock_path: &Path) {
    let Ok(Some(snapshot)) = read_raw_if_present(lock_path) else {
        return;
    };
    let Some(current) = path_stat(lock_path) else {
        return;
    };
    let owner = parse_owner(&snapshot);
    if let Some(owner) = owner {
        if !is_owner_dead(&owner) {
            return;
        }
    } else {
        let mtime_millis = current
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64);
        let now = crate::support::time::now_millis() as u64;
        match mtime_millis {
            Some(mtime) if now.saturating_sub(mtime) <= ACQUISITION_WAIT_MS => return,
            None => return,
            _ => {}
        }
    }
    let _ = remove_journal_lock_if_matches(lock_path, &snapshot);
}

fn local_path_mutex(path: &Path) -> Arc<Mutex<()>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let registry = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = registry.lock().unwrap();
    let key = path.to_path_buf();
    map.entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn acquire_and_run<T>(
    lock_path: &Path,
    task: impl FnOnce() -> Result<T, JournalError>,
    cancel: Option<&dyn Fn() -> bool>,
    wait_ms: u64,
) -> Result<T, JournalError> {
    let deadline = crate::support::time::now_millis() as u64 + wait_ms;
    let start_identity = get_process_start_identity(std::process::id()).unwrap_or_default();
    let payload = format!("{}\n{start_identity}\n", std::process::id());
    let mut reclaimed_once = false;
    let mut guard = lock_directory_guard(lock_path)?;
    loop {
        if cancel.is_some_and(|c| c()) {
            return Err(JournalError::Aborted);
        }
        if matches!(&guard, DirectoryGuard::Busy) {
            if wait_ms == 0 || (crate::support::time::now_millis() as u64) >= deadline {
                return Err(JournalError::LockTimeout(JournalLockTimeoutError::new(
                    lock_path,
                )));
            }
            if cancel.is_some_and(|c| c()) {
                return Err(JournalError::Aborted);
            }
            std::thread::sleep(std::time::Duration::from_millis(RETRY_DELAY_MS));
            guard = lock_directory_guard(lock_path)?;
            continue;
        }
        // Holding the directory guard: create the lock file, reclaiming a stale owner at most once.
        let file = loop {
            match create_exclusive(lock_path) {
                Ok(file) => break Some(file),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    let can_reclaim = (crate::support::time::now_millis() as u64) < deadline
                        || (wait_ms == 0 && !reclaimed_once);
                    if !can_reclaim {
                        return Err(JournalError::LockTimeout(JournalLockTimeoutError::new(
                            lock_path,
                        )));
                    }
                    if cancel.is_some_and(|c| c()) {
                        return Err(JournalError::Aborted);
                    }
                    reclaimed_once = true;
                    try_reclaim_stale_lock(lock_path);
                    if cancel.is_some_and(|c| c()) {
                        return Err(JournalError::Aborted);
                    }
                    if !lock_path.exists() {
                        // The stale lock is gone; retry at once while still holding the guard.
                        continue;
                    }
                    if (crate::support::time::now_millis() as u64) >= deadline {
                        return Err(JournalError::LockTimeout(JournalLockTimeoutError::new(
                            lock_path,
                        )));
                    }
                    break None;
                }
                Err(error) => return Err(JournalError::Io(error)),
            }
        };
        let Some(mut file) = file else {
            // A live owner still holds the lock; release the guard, back off and try again.
            drop(guard);
            if cancel.is_some_and(|c| c()) {
                return Err(JournalError::Aborted);
            }
            std::thread::sleep(std::time::Duration::from_millis(RETRY_DELAY_MS));
            guard = lock_directory_guard(lock_path)?;
            continue;
        };
        if let Err(error) = write_owner(&mut file, &payload) {
            let owner = AcquiredOwner {
                path: lock_path,
                file: Some(file),
                payload: &payload,
            };
            drop(owner);
            drop(guard);
            return Err(JournalError::Io(error));
        }
        let owner = AcquiredOwner {
            path: lock_path,
            file: Some(file),
            payload: &payload,
        };
        let outcome = if cancel.is_some_and(|c| c()) {
            Err(JournalError::Aborted)
        } else {
            task()
        };
        drop(owner);
        drop(guard);
        return outcome;
    }
}

/// Execute a task holding both an in-process lock and an on-disk lock file.
pub fn with_local_journal_lock<T>(
    lock_path: &Path,
    task: impl FnOnce() -> Result<T, JournalError>,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<T, JournalError> {
    let mutex = local_path_mutex(lock_path);
    let _in_process_guard = loop {
        if let Some(c) = cancel
            && c()
        {
            return Err(JournalError::Aborted);
        }
        match mutex.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    };

    if let Some(c) = cancel
        && c()
    {
        return Err(JournalError::Aborted);
    }

    acquire_and_run(lock_path, task, cancel, ACQUISITION_WAIT_MS)
}

pub fn try_with_local_journal_lock<T>(
    lock_path: &Path,
    task: impl FnOnce() -> Result<T, JournalError>,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<T, JournalError> {
    let mutex = local_path_mutex(lock_path);
    let _in_process_guard = match mutex.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            return Err(JournalError::LockTimeout(JournalLockTimeoutError::new(
                lock_path,
            )));
        }
    };
    if cancel.is_some_and(|c| c()) {
        return Err(JournalError::Aborted);
    }
    acquire_and_run(lock_path, task, cancel, 0)
}

pub fn with_journal_lock_without_wait<T>(
    lock_path: &Path,
    task: impl FnOnce() -> Result<T, JournalError>,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<T, JournalError> {
    acquire_and_run(lock_path, task, cancel, 0)
}

/// Abstract lock contract for journal state operations.
pub trait JournalLock: Send + Sync {
    /// Execute a task within the lock boundary.
    fn with_lock(
        &self,
        lock_path: &Path,
        task: &mut dyn FnMut() -> Result<(), JournalError>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<(), JournalError>;
}

impl<F> JournalLock for F
where
    F: Fn(
            &Path,
            &mut dyn FnMut() -> Result<(), JournalError>,
            Option<&dyn Fn() -> bool>,
        ) -> Result<(), JournalError>
        + Send
        + Sync,
{
    fn with_lock(
        &self,
        lock_path: &Path,
        task: &mut dyn FnMut() -> Result<(), JournalError>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<(), JournalError> {
        (self)(lock_path, task, cancel)
    }
}

/// Default file and local mutex based journal lock.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultJournalLock;

impl JournalLock for DefaultJournalLock {
    fn with_lock(
        &self,
        lock_path: &Path,
        task: &mut dyn FnMut() -> Result<(), JournalError>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<(), JournalError> {
        with_local_journal_lock(lock_path, task, cancel)
    }
}

/// Helper to execute any generic task through a [`JournalLock`] trait object.
pub fn run_with_lock<T>(
    lock: &dyn JournalLock,
    lock_path: &Path,
    task: impl FnOnce() -> Result<T, JournalError>,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<T, JournalError> {
    let mut task_opt = Some(task);
    let mut result_opt = None;
    lock.with_lock(
        lock_path,
        &mut || {
            let t = task_opt.take().expect("task executed once");
            let res = t()?;
            result_opt = Some(res);
            Ok(())
        },
        cancel,
    )?;
    Ok(result_opt.expect("result must be set after task execution"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn remove_journal_lock_if_matches_removes_the_expected_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.lock");
        std::fs::write(&path, "123\nstart\n").unwrap();
        assert!(remove_journal_lock_if_matches(&path, "123\nstart\n").unwrap());
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn remove_journal_lock_if_matches_restores_a_lock_a_contender_published_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.lock");
        std::fs::write(&path, "999998\nother-start\n").unwrap();
        assert!(!remove_journal_lock_if_matches(&path, "123\nstart\n").unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "999998\nother-start\n"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    fn hold_directory_lock(dir: &Path) -> File {
        use crate::locks::os_file_lock::{OsLockAttempt, try_lock_exclusive};
        use std::os::fd::AsRawFd;
        let file = File::open(dir).unwrap();
        match try_lock_exclusive(file.as_raw_fd()) {
            OsLockAttempt::Acquired => file,
            other => panic!("could not hold the directory lock: {other:?}"),
        }
    }

    #[cfg(unix)]
    fn directory_lock_available() -> bool {
        crate::locks::os_file_lock::os_file_lock_available()
    }

    #[cfg(unix)]
    #[test]
    fn a_busy_directory_guard_times_out_without_running_the_task() {
        if !directory_lock_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let _held = hold_directory_lock(dir.path());
        let lock_path = dir.path().join("state.lock");
        let ran = AtomicBool::new(false);
        let error = acquire_and_run(
            &lock_path,
            || {
                ran.store(true, Ordering::SeqCst);
                Ok(())
            },
            None,
            0,
        )
        .unwrap_err();
        assert!(matches!(error, JournalError::LockTimeout(_)), "{error:?}");
        assert!(!ran.load(Ordering::SeqCst));
        assert!(!lock_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_busy_directory_guard_times_out_when_the_deadline_expires() {
        if !directory_lock_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let _held = hold_directory_lock(dir.path());
        let lock_path = dir.path().join("state.lock");
        let ran = AtomicBool::new(false);
        let error = acquire_and_run(
            &lock_path,
            || {
                ran.store(true, Ordering::SeqCst);
                Ok(())
            },
            None,
            1,
        )
        .unwrap_err();
        assert!(matches!(error, JournalError::LockTimeout(_)), "{error:?}");
        assert!(!ran.load(Ordering::SeqCst));
        assert!(!lock_path.exists());
    }

    #[test]
    fn a_missing_lock_directory_is_reported_as_an_io_error_without_running_the_task() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("missing").join("state.lock");
        let ran = AtomicBool::new(false);
        let error = acquire_and_run(
            &lock_path,
            || {
                ran.store(true, Ordering::SeqCst);
                Ok(())
            },
            None,
            0,
        )
        .unwrap_err();
        assert!(matches!(error, JournalError::Io(_)), "{error:?}");
        assert!(!ran.load(Ordering::SeqCst));
        assert!(!lock_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_busy_directory_guard_waits_for_the_holder_before_running_the_task() {
        if !directory_lock_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let held = hold_directory_lock(dir.path());
        let lock_path = dir.path().join("state.lock");
        let worker_path = lock_path.clone();
        let (observed_tx, observed_rx) = mpsc::channel::<()>();
        let calls = AtomicUsize::new(0);
        let ran = Arc::new(AtomicBool::new(false));
        let ran_in_worker = Arc::clone(&ran);
        let worker = std::thread::spawn(move || {
            let cancel = || {
                // Call 0 is the loop head; call 1 happens only after the guard reported Busy.
                if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                    let _ = observed_tx.send(());
                }
                false
            };
            acquire_and_run(
                &worker_path,
                || {
                    ran_in_worker.store(true, Ordering::SeqCst);
                    Ok(())
                },
                Some(&cancel),
                ACQUISITION_WAIT_MS,
            )
        });
        observed_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the acquisition must observe the busy guard");
        drop(held);
        worker.join().unwrap().unwrap();
        assert!(ran.load(Ordering::SeqCst));
        assert!(!lock_path.exists());
    }
}
