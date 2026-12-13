//! Directory lock compatible with `proper-lockfile`, the lock omo and senpi take around shared
//! state files: the lock is the directory `<file>.lock`, its mtime is refreshed while held, and a
//! lock whose mtime is older than the stale window belongs to a dead holder and may be broken.
//!
//! Older mhc builds locked the same path as a regular file with an OS lock. Such a leftover file is
//! removed only after an OS lock on it proves that no older process still holds it.
//!
//! Ownership is judged by mtime, as proper-lockfile does: a holder whose directory now carries a
//! different mtime knows it was broken. A filesystem with coarse timestamps cannot tell a
//! replacement made within the same tick from the original.
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, SystemTime},
};

/// Retry and staleness policy, mirroring the `proper-lockfile` options of each upstream lock.
///
/// The retry budget is smaller than the stale window on purpose, because upstream is: `TOKENS`
/// waits about 10 s for a stale 60 s lock and `GRANTS` about 18 s for a stale 30 s one. A wait
/// therefore gives up and reports `held_error` while the other holder may still be alive; that is
/// the upstream behaviour, not a bug to widen here.
#[derive(Clone, Copy, Debug)]
pub struct DirectoryLockOptions {
    pub stale: Duration,
    pub retries: u32,
    pub factor: f64,
    pub min_timeout: Duration,
    pub max_timeout: Duration,
}

impl DirectoryLockOptions {
    /// `env-grants-store.ts`: stale 30 s, 100 retries backing off from 20 ms to 200 ms.
    pub const GRANTS: Self = Self {
        stale: Duration::from_secs(30),
        retries: 100,
        factor: 1.2,
        min_timeout: Duration::from_millis(20),
        max_timeout: Duration::from_millis(200),
    };
    /// `refresh-lock.ts`: stale 60 s, 200 retries every 50 ms (about 10 s).
    pub const TOKENS: Self = Self {
        stale: Duration::from_secs(60),
        retries: 200,
        factor: 1.0,
        min_timeout: Duration::from_millis(50),
        max_timeout: Duration::from_millis(50),
    };

    fn delay(&self, attempt: u32) -> Duration {
        let exponent = i32::try_from(attempt).unwrap_or(i32::MAX);
        let seconds = self.min_timeout.as_secs_f64() * self.factor.powi(exponent);
        if seconds.is_finite() && seconds < self.max_timeout.as_secs_f64() {
            Duration::from_secs_f64(seconds.max(0.0))
        } else {
            self.max_timeout
        }
    }
}

/// A held lock. Dropping it stops the heartbeat and removes the directory if it is still ours.
///
/// Each holder also puts a random owner token in `<lock>.owner` right after taking the directory, and removes the
/// directory only while that token is still its own: a holder that stalled past the stale bound and was taken over
/// would otherwise delete the next holder's lock on release (senpi#6431). Before the token exists, removal is plain.
pub struct DirectoryLock {
    path: PathBuf,
    token: Option<String>,
    mtime: Arc<Mutex<SystemTime>>,
    lost: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    heartbeat: Option<JoinHandle<()>>,
}

/// The Win32 flags a directory handle needs: `OpenOptionsExt` takes them as numbers, so they are
/// named once here instead of spelled inline wherever a directory is opened.
#[cfg(windows)]
pub mod win32 {
    pub const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    pub const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
    pub const FILE_SHARE_READ: u32 = 0x1;
    pub const FILE_SHARE_WRITE: u32 = 0x2;
    pub const FILE_SHARE_DELETE: u32 = 0x4;
    /// Without this Windows refuses to open a directory as a handle at all.
    pub const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
}

fn open_directory(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options
            .access_mode(win32::FILE_READ_ATTRIBUTES | win32::FILE_WRITE_ATTRIBUTES)
            .share_mode(win32::FILE_SHARE_READ | win32::FILE_SHARE_WRITE | win32::FILE_SHARE_DELETE)
            .custom_flags(win32::FILE_FLAG_BACKUP_SEMANTICS);
    }
    #[cfg(not(windows))]
    options.read(true);
    options.open(path)
}

fn modified(path: &Path) -> std::io::Result<SystemTime> {
    fs::metadata(path)?.modified()
}

/// Refreshes the lock's mtime and returns the value the filesystem recorded.
fn touch(path: &Path) -> std::io::Result<SystemTime> {
    open_directory(path)?.set_times(fs::FileTimes::new().set_modified(SystemTime::now()))?;
    modified(path)
}

/// The mtime of a lock older than `stale`, if it is one.
fn stale_mtime(path: &Path, stale: Duration) -> Option<SystemTime> {
    let time = modified(path).ok()?;
    time.elapsed()
        .ok()
        .is_some_and(|age| age > stale)
        .then_some(time)
}

/// A regular file at the lock path is an older mhc's OS file lock. It is deleted only when an OS
/// lock on it succeeds; `Ok(false)` means an older process still holds it.
fn clear_legacy_file_lock(path: &Path) -> std::io::Result<bool> {
    let file = match fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(false),
        Err(fs::TryLockError::Error(error)) => return Err(error),
    }
    remove_locked_legacy_file(path, file)
}

/// Unix unlinks while the lock is still held: a process that opened the file before the unlink keeps
/// a lock on an inode nobody can open again, so the window closes here. The handle is taken by value
/// only to keep it alive until the unlink has run.
#[cfg(unix)]
fn remove_locked_legacy_file(path: &Path, _held: fs::File) -> std::io::Result<bool> {
    remove_legacy_file(path)
}

/// Windows refuses to delete a file it holds open, so the handle is released first. The residual
/// window is absorbed by the retry loop in `acquire`.
#[cfg(not(unix))]
fn remove_locked_legacy_file(path: &Path, held: fs::File) -> std::io::Result<bool> {
    held.unlock()?;
    drop(held);
    remove_legacy_file(path)
}

fn remove_legacy_file(path: &Path) -> std::io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn held_error(path: &Path, retries: u32) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        format!(
            "Lock {} is already being held (gave up after {retries} retries)",
            path.display()
        ),
    )
}

/// The owner token file beside a lock directory.
fn owner_path(lock: &Path) -> PathBuf {
    let mut owner = lock.as_os_str().to_owned();
    owner.push(".owner");
    PathBuf::from(owner)
}

/// A token no other holder of the same path shares: process, time and a counter.
fn new_owner_token() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!(
        "{}-{nanos}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Removes a lock directory whose mtime is older than `stale`. `Ok(false)` leaves a live one and
/// `Ok(true)` means the path is free again, so the create is retried without spending an attempt.
fn break_stale_directory(path: &Path, stale: Duration) -> std::io::Result<bool> {
    let Some(seen) = stale_mtime(path, stale) else {
        return Ok(false);
    };
    // A heartbeat between the check and the removal means the holder is alive; wait it out.
    if modified(path).ok() != Some(seen) {
        return Ok(false);
    }
    // The stale holder's token goes with its directory.
    let _ = fs::remove_file(owner_path(path));
    match fs::remove_dir(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

/// Breaks a stale lock or clears a legacy file lock at most this often per retry, so a path that
/// another process keeps recreating falls back to the retry budget instead of spinning here.
const BREAKS_PER_ATTEMPT: usize = 8;

impl DirectoryLock {
    /// Takes the lock at `path` (conventionally `<file>.lock`), retrying per `options`.
    pub fn acquire(path: &Path, options: &DirectoryLockOptions) -> std::io::Result<Self> {
        for attempt in 0..=options.retries {
            // Breaking a stale lock or clearing a legacy file frees the path; proper-lockfile
            // retries the create at once instead of counting that as a failed attempt.
            for _ in 0..BREAKS_PER_ATTEMPT {
                match fs::create_dir(path) {
                    Ok(()) => return Self::held(path, options),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                let freed = if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
                    clear_legacy_file_lock(path)?
                } else {
                    break_stale_directory(path, options.stale)?
                };
                if !freed {
                    break;
                }
            }
            if attempt < options.retries {
                std::thread::sleep(options.delay(attempt));
            }
        }
        Err(held_error(path, options.retries))
    }

    fn held(path: &Path, options: &DirectoryLockOptions) -> std::io::Result<Self> {
        let first = match touch(path) {
            Ok(time) => time,
            Err(error) => {
                // Never leave a lock behind that no heartbeat refreshes.
                if let Err(cleanup) = fs::remove_dir(path) {
                    eprintln!("lock cleanup {}: {cleanup}", path.display());
                }
                return Err(error);
            }
        };
        let mtime = Arc::new(Mutex::new(first));
        let lost = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let heartbeat = std::thread::spawn({
            let (path, mtime, lost, stop) = (
                path.to_path_buf(),
                mtime.clone(),
                lost.clone(),
                stop.clone(),
            );
            let interval = options.stale / 2;
            move || {
                while !stop.load(Ordering::Acquire) {
                    std::thread::park_timeout(interval);
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let mut expected = mtime
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    // Another process broke the lock and took it: the directory is no longer ours.
                    let refreshed = match modified(&path) {
                        Ok(current) if current == *expected => touch(&path),
                        Ok(_) => Err(std::io::Error::other("lock was taken over")),
                        Err(error) => Err(error),
                    };
                    match refreshed {
                        Ok(next) => *expected = next,
                        Err(_) => {
                            lost.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
            }
        });
        // A holder stalled past the stale bound between the directory create and the token write must not write
        // into the next holder's directory (senpi#6431 residual): ownership is checked under the mtime lock before
        // the write and again after it. A holder that lost the directory gives the lock up and removes the token
        // file only while it still holds this holder's own token.
        let owns_directory = || {
            let expected = mtime
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
                && modified(path).is_ok_and(|current| current == *expected)
        };
        let candidate = new_owner_token();
        let token = (owns_directory() && fs::write(owner_path(path), &candidate).is_ok())
            .then(|| candidate.clone());
        if !owns_directory() {
            stop.store(true, Ordering::Release);
            heartbeat.thread().unpark();
            let _joined = heartbeat.join();
            if fs::read_to_string(owner_path(path)).is_ok_and(|current| current == candidate) {
                let _ = fs::remove_file(owner_path(path));
            }
            return Err(std::io::Error::other(format!(
                "Lock {} was taken over before its token was written",
                path.display()
            )));
        }
        Ok(Self {
            path: path.to_path_buf(),
            token,
            mtime,
            lost,
            stop,
            heartbeat: Some(heartbeat),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Fails once the lock was broken or replaced; callers check this right before committing.
    pub fn ensure_owned(&self) -> std::io::Result<()> {
        // Held across the read so a heartbeat cannot refresh the mtime between the two.
        let expected = self
            .mtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let owned = !self.lost.load(Ordering::Acquire)
            && fs::symlink_metadata(&self.path).is_ok_and(|meta| meta.is_dir())
            && modified(&self.path).is_ok_and(|current| current == *expected);
        drop(expected);
        if owned {
            Ok(())
        } else {
            self.lost.store(true, Ordering::Release);
            Err(std::io::Error::other(format!(
                "Lock {} was lost before the write committed",
                self.path.display()
            )))
        }
    }
}

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.thread().unpark();
            let _joined = heartbeat.join();
        }
        let owned = self.ensure_owned().is_ok();
        let owner = owner_path(&self.path);
        if let Some(token) = &self.token {
            // Only a token that is still ours lets anything beside it go; a replaced or missing one means another
            // writer took the lock over, so nothing of theirs is removed and the lock reads as lost.
            if fs::read_to_string(&owner).is_ok_and(|current| current == *token) {
                let _ = fs::remove_file(&owner);
            } else {
                self.lost.store(true, Ordering::Release);
                return;
            }
        } else if owned {
            let _ = fs::remove_file(&owner);
        }
        if owned
            && let Err(error) = fs::remove_dir(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("lock release {}: {error}", self.path.display());
        }
    }
}

#[cfg(test)]
#[path = "directory_lock_tests.rs"]
mod tests;
