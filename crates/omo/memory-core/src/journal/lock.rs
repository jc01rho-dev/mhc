//! Inter-process and in-process lock primitives for transcript journal state.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::journal::store::JournalError;
use crate::locks::os_file_lock::OsLockAttempt;
#[cfg(unix)]
use crate::locks::os_file_lock::try_lock_exclusive;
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
}

impl Drop for AcquiredOwner<'_> {
    fn drop(&mut self) {
        let Some(file) = self.file.take() else {
            return;
        };
        let still_linked = link_count(&file) > 0;
        drop(file);
        if still_linked {
            let _ = unlink_if_present(self.path);
        }
    }
}

enum DirectoryGuard {
    Held(File),
    HeldDir { dir: PathBuf, owner: String },
    Busy,
    Unavailable,
}

impl Drop for DirectoryGuard {
    fn drop(&mut self) {
        if let DirectoryGuard::HeldDir { dir, owner } = self {
            let owner_path = dir.join("owner");
            let ours = fs::read_to_string(&owner_path)
                .map(|recorded| recorded == *owner)
                .unwrap_or(false);
            if ours {
                let _ = fs::remove_file(&owner_path);
                let _ = fs::remove_dir(dir);
            }
        }
    }
}

fn guard_dir_path(lock_path: &Path) -> PathBuf {
    let mut name = lock_path.as_os_str().to_owned();
    name.push(".guard");
    PathBuf::from(name)
}

/// Cross-process guard for filesystems without a directory flock: an exclusive directory create
/// with an owner record; a stale directory is renamed aside atomically before any contender retries.
fn try_lock_guard_dir(lock_path: &Path) -> DirectoryGuard {
    let dir = guard_dir_path(lock_path);
    let owner = format!(
        "{}\n{}\n",
        std::process::id(),
        get_process_start_identity(std::process::id()).unwrap_or_default()
    );
    for _ in 0..3 {
        match fs::create_dir(&dir) {
            Ok(()) => {
                let owner_path = dir.join("owner");
                if fs::write(&owner_path, &owner).is_err() {
                    let _ = fs::remove_file(&owner_path);
                    let _ = fs::remove_dir(&dir);
                    return DirectoryGuard::Unavailable;
                }
                return DirectoryGuard::HeldDir { dir, owner };
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                let owner_path = dir.join("owner");
                let stale = match read_raw_if_present(&owner_path) {
                    Ok(Some(raw)) => parse_owner(&raw).is_some_and(|owner| is_owner_dead(&owner)),
                    Ok(None) => fs::metadata(&dir)
                        .ok()
                        .and_then(|metadata| metadata.modified().ok())
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .is_some_and(|age| {
                            (crate::support::time::now_millis() as u64)
                                .saturating_sub(age.as_millis() as u64)
                                > ACQUISITION_WAIT_MS
                        }),
                    Err(_) => false,
                };
                if !stale {
                    return DirectoryGuard::Busy;
                }
                let tombstone = sibling(&dir, "reaping");
                if fs::rename(&dir, &tombstone).is_ok() {
                    let _ = fs::remove_dir_all(&tombstone);
                }
            }
            Err(_) => return DirectoryGuard::Unavailable,
        }
    }
    DirectoryGuard::Busy
}

fn try_lock_directory(lock_path: &Path) -> DirectoryGuard {
    let Some(parent) = lock_path.parent() else {
        return DirectoryGuard::Unavailable;
    };
    let directory = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let Ok(file) = File::open(directory) else {
        return DirectoryGuard::Unavailable;
    };
    #[cfg(unix)]
    let outcome = {
        use std::os::fd::AsRawFd;
        try_lock_exclusive(file.as_raw_fd())
    };
    #[cfg(not(unix))]
    let outcome = {
        let _ = &file;
        OsLockAttempt::Unavailable { errno: None }
    };
    match outcome {
        OsLockAttempt::Acquired => DirectoryGuard::Held(file),
        OsLockAttempt::Busy => DirectoryGuard::Busy,
        OsLockAttempt::Unavailable { .. } | OsLockAttempt::Failed { .. } => {
            DirectoryGuard::Unavailable
        }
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
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.number_of_links().unwrap_or(1) as u64
    }
    #[cfg(not(any(unix, windows)))]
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

fn write_owner(lock_path: &Path, file: &mut File, start_identity: &str) -> io::Result<()> {
    let payload = format!("{}\n{start_identity}\n", std::process::id());
    let written = file
        .write_all(payload.as_bytes())
        .and_then(|()| file.flush());
    if let Err(error) = written {
        let linked = link_count(file) > 0;
        if linked {
            let _ = unlink_if_present(lock_path);
        }
        return Err(error);
    }
    Ok(())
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
    let mut reclaimed_once = false;
    loop {
        if cancel.is_some_and(|c| c()) {
            return Err(JournalError::Aborted);
        }
        let guard = match try_lock_directory(lock_path) {
            DirectoryGuard::Unavailable => try_lock_guard_dir(lock_path),
            guard => guard,
        };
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
            continue;
        }
        let mut file = match create_exclusive(lock_path) {
            Ok(file) => file,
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
                try_reclaim_stale_lock(lock_path);
                if cancel.is_some_and(|c| c()) {
                    return Err(JournalError::Aborted);
                }
                if (crate::support::time::now_millis() as u64) >= deadline {
                    if wait_ms == 0 && !reclaimed_once {
                        reclaimed_once = true;
                        continue;
                    }
                    return Err(JournalError::LockTimeout(JournalLockTimeoutError::new(
                        lock_path,
                    )));
                }
                std::thread::sleep(std::time::Duration::from_millis(RETRY_DELAY_MS));
                continue;
            }
            Err(error) => return Err(JournalError::Io(error)),
        };
        if let Err(error) = write_owner(lock_path, &mut file, &start_identity) {
            drop(guard);
            return Err(JournalError::Io(error));
        }
        if matches!(&guard, DirectoryGuard::Unavailable) {
            drop(file);
            return Err(JournalError::Io(io::Error::other(
                "no safe journal lock guard is available on this filesystem",
            )));
        }
        let owner = AcquiredOwner {
            path: lock_path,
            file: Some(file),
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
