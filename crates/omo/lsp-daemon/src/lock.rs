//! Port of `lock.ts`: atomically published pid lock files with stale-owner reclamation.
//!
//! A lock is staged in a temporary file and hard-linked into place, so it is never observable
//! half written. Every removal renames the file to a tombstone first and verifies that it is
//! still the record that was inspected.
//!
//! Divergence from `lock.ts`: the mutation guard is an OS file lock instead of a pid file. A guard
//! that has to be reaped itself can be moved aside while its live owner releases it, which lets a
//! second starter in or leaves a guard nobody can remove.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::ownership::random_uuid;
use crate::platform;

/// How long a lock that names no owner is treated as held.
const STALE_LOCK_GRACE: Duration = Duration::from_secs(5);

/// Held lock; released by `release` (TS `LockHandle`).
#[derive(Debug)]
pub struct LockHandle {
    path: PathBuf,
    identity: (u64, u64),
    nonce: String,
}

impl LockHandle {
    /// TS `releaseLock`: remove the lock only while it is still the one this handle published.
    pub fn release(&self) {
        if let Err(error) = self.try_release() {
            eprintln!(
                "lsp-daemon: cannot release {}: {error}",
                self.path.display()
            );
        }
    }

    fn try_release(&self) -> io::Result<()> {
        let dependencies = LockDependencies::default();
        let _guard = match acquire_mutation_guard(&self.path) {
            Ok(Some(guard)) => guard,
            Ok(None) => return Ok(()),
            // The version directory is gone, and the lock with it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if let Some(snapshot) = read_lock_snapshot(&self.path)?
            && snapshot.identity == self.identity
            && snapshot.nonce() == Some(&self.nonce)
        {
            remove_path_matching(&self.path, &snapshot, Some(&self.nonce), &dependencies)?;
        }
        Ok(())
    }
}

/// TS `LockDependencies`: interleaving seams for the race tests.
#[derive(Default)]
pub struct LockDependencies<'a> {
    pub before_write: Option<&'a dyn Fn(&Path)>,
    pub after_reap_rename: Option<&'a dyn Fn(&Path)>,
}

struct LockRecord {
    pid: i64,
    nonce: String,
}

struct LockSnapshot {
    identity: (u64, u64),
    content: String,
    record: Option<LockRecord>,
    pid: Option<i64>,
    modified: SystemTime,
}

impl LockSnapshot {
    fn nonce(&self) -> Option<&String> {
        self.record.as_ref().map(|record| &record.nonce)
    }

    /// A named owner is stale as soon as it is dead; an unnamed one only after the grace period.
    fn is_stale(&self) -> bool {
        match self.pid {
            Some(pid) => !is_process_alive(pid),
            None => SystemTime::now()
                .duration_since(self.modified)
                .is_ok_and(|age| age >= STALE_LOCK_GRACE),
        }
    }
}

/// TS `MutationGuard`: serializes acquisition, reaping and release of one lock path. The kernel
/// drops the lock of a process that dies. The file stays: a starter that opened it before an unlink
/// would lock an inode nobody else sees.
struct MutationGuard {
    file: File,
}

impl Drop for MutationGuard {
    fn drop(&mut self) {
        // Closing would leave the lock with a child forked meanwhile until that child execs.
        if let Err(error) = self.file.unlock() {
            eprintln!("lsp-daemon: cannot unlock the startup guard: {error}");
        }
    }
}

/// TS `isProcessAlive`: `kill(pid, 0)` succeeds or fails with EPERM.
pub fn is_process_alive(pid: i64) -> bool {
    u32::try_from(pid).is_ok_and(|pid| pid > 0 && platform::process_alive(pid))
}

/// TS `readLockPid`: the record's pid, else the leading integer of a legacy lock file.
pub fn read_lock_pid(lock_path: &Path) -> Option<i64> {
    let text = std::fs::read_to_string(lock_path).ok()?;
    parse_lock_record(&text)
        .map(|record| record.pid)
        .or_else(|| parse_leading_int(text.trim()))
}

/// Mirrors `Number.parseInt(text, 10)` for the digits this file format uses.
pub(crate) fn parse_leading_int(text: &str) -> Option<i64> {
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, text.strip_prefix('+').unwrap_or(text)),
    };
    let end = digits
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse::<i64>().ok().map(|value| sign * value)
}

/// TS `tryAcquireLock`: publish the lock exclusively; reap a dead owner's lock once.
pub fn try_acquire_lock(lock_path: &Path, owner_pid: u32) -> io::Result<Option<LockHandle>> {
    try_acquire_lock_with(lock_path, owner_pid, &LockDependencies::default())
}

/// `tryAcquireLock` with its TS `dependencies` argument.
pub fn try_acquire_lock_with(
    lock_path: &Path,
    owner_pid: u32,
    dependencies: &LockDependencies<'_>,
) -> io::Result<Option<LockHandle>> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let Some(_guard) = acquire_mutation_guard(lock_path)? else {
        return Ok(None);
    };
    for _attempt in 0..2 {
        if let Some(handle) = write_lock_file(lock_path, owner_pid, dependencies)? {
            return Ok(Some(handle));
        }
        if !reap_stale_lock(lock_path, dependencies)? {
            return Ok(None);
        }
    }
    Ok(None)
}

fn acquire_mutation_guard(lock_path: &Path) -> io::Result<Option<MutationGuard>> {
    let file = private_file_options()
        .create(true)
        .truncate(false)
        .open(with_suffix(lock_path, ".mutation"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(MutationGuard { file })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn write_lock_file(
    lock_path: &Path,
    owner_pid: u32,
    dependencies: &LockDependencies<'_>,
) -> io::Result<Option<LockHandle>> {
    let nonce = random_uuid()?;
    let temporary = with_suffix(lock_path, &format!(".{}.{nonce}.tmp", std::process::id()));
    let published =
        create_private_file(&temporary, &lock_record_line(owner_pid, &nonce)).and_then(|()| {
            if let Some(before_write) = dependencies.before_write {
                before_write(lock_path);
            }
            // The link shares the inode, so this is the published lock's identity.
            let identity = platform::path_identity(&temporary)?;
            std::fs::hard_link(&temporary, lock_path)?;
            Ok(identity)
        });
    unlink_quietly(&temporary);
    match published {
        Ok(identity) => Ok(Some(LockHandle {
            path: lock_path.to_path_buf(),
            identity,
            nonce,
        })),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(error) => Err(error),
    }
}

fn reap_stale_lock(lock_path: &Path, dependencies: &LockDependencies<'_>) -> io::Result<bool> {
    let Some(snapshot) = read_lock_snapshot(lock_path)? else {
        return Ok(true);
    };
    if !snapshot.is_stale() {
        return Ok(false);
    }
    remove_path_matching(lock_path, &snapshot, None, dependencies)
}

/// TS `removePathMatching`: move the file aside, then delete it only if it is the expected one.
fn remove_path_matching(
    path: &Path,
    expected: &LockSnapshot,
    nonce: Option<&String>,
    dependencies: &LockDependencies<'_>,
) -> io::Result<bool> {
    let tombstone = with_suffix(
        path,
        &format!(".{}.{}.releasing", std::process::id(), random_uuid()?),
    );
    match std::fs::rename(path, &tombstone) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    }
    if let Some(after_reap_rename) = dependencies.after_reap_rename {
        after_reap_rename(path);
    }
    // A tombstone that cannot be read is not proven to be the expected record, so it goes back.
    let matches = matches!(
        read_lock_snapshot(&tombstone),
        Ok(Some(current)) if current.identity == expected.identity
            && current.content == expected.content
            && nonce.is_none_or(|nonce| current.nonce() == Some(nonce))
    );
    if matches {
        return match std::fs::remove_file(&tombstone) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            Ok(()) | Err(_) => Ok(true),
        };
    }
    if path.exists() {
        unlink_quietly(&tombstone);
    } else {
        restore_tombstone(&tombstone, path)?;
    }
    Ok(false)
}

fn restore_tombstone(tombstone: &Path, path: &Path) -> io::Result<()> {
    let restored = std::fs::hard_link(tombstone, path);
    unlink_quietly(tombstone);
    match restored {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// The lock file as it is now, `None` when there is none.
fn read_lock_snapshot(lock_path: &Path) -> io::Result<Option<LockSnapshot>> {
    match read_existing_lock(lock_path) {
        Ok(snapshot) => Ok(Some(snapshot)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_existing_lock(lock_path: &Path) -> io::Result<LockSnapshot> {
    let identity = platform::path_identity(lock_path)?;
    let modified = std::fs::metadata(lock_path)?.modified()?;
    // Like Node's utf8 read: a corrupt lock is one that names no owner, not an unreadable one.
    let content = String::from_utf8_lossy(&std::fs::read(lock_path)?).into_owned();
    let record = parse_lock_record(&content);
    let pid = record
        .as_ref()
        .map(|record| record.pid)
        .or_else(|| parse_leading_int(content.trim()));
    Ok(LockSnapshot {
        identity,
        content,
        record,
        pid,
        modified,
    })
}

fn parse_lock_record(content: &str) -> Option<LockRecord> {
    let value: Value = serde_json::from_str(content).ok()?;
    value.get("createdAt")?.as_u64()?;
    Some(LockRecord {
        pid: value.get("pid")?.as_i64()?,
        nonce: value.get("nonce")?.as_str()?.to_string(),
    })
}

fn lock_record_line(pid: u32, nonce: &str) -> String {
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        });
    format!(
        "{}\n",
        json!({"pid": pid, "nonce": nonce, "createdAt": created_at})
    )
}

fn private_file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn create_private_file(path: &Path, content: &str) -> io::Result<()> {
    private_file_options()
        .create_new(true)
        .open(path)?
        .write_all(content.as_bytes())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

/// TS `unlinkQuietly`: remove a file, ignoring every failure.
pub fn unlink_quietly(path: &Path) {
    let _ignored = std::fs::remove_file(path);
}

#[cfg(test)]
#[path = "lock_tests.rs"]
mod tests;
