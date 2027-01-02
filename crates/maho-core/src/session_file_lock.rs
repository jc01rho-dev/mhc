//! Port of senpi `packages/coding-agent/src/core/session-file-lock.ts` (senpi#8656: `ce05567a46`,
//! `d46b73028e`, `9b749d192e` combined end state).
//!
//! Serializes transcript writers, rewrites, discards, and tail repairs on one canonical
//! `<realpath>.write.lock` owner-record file so symlink aliases (including dangling aliases for
//! not-yet-created files) and real paths contend on the same lock without waiting, without
//! colliding with `SessionManager`'s `<session>.jsonl.lock` retention sidecar file, and without
//! ever removing or stealing another holder's live lock.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use crate::lockfile_policy::{FILE_STORAGE_LOCK_STALE_MS, is_lock_error};

const MAX_SYMLINK_DEPTH: usize = 40;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TranscriptLockOwner {
    #[serde(default)]
    #[allow(dead_code)]
    token: String,
    pid: u32,
    process_started_at_ms: u64,
}

/// Held transcript lock, released only while the lock file still holds this acquisition's record.
pub struct TranscriptLock {
    path: PathBuf,
    owner: String,
}

impl Drop for TranscriptLock {
    fn drop(&mut self) {
        if std::fs::read_to_string(&self.path).ok().as_deref() == Some(self.owner.as_str()) {
            let _ = crate::schedule::runner_lease::break_stale_lock(&self.path, &self.owner);
        }
    }
}

fn lock_owner_record() -> String {
    let (_, process_started_at_ms) =
        crate::schedule::runner_lease::native_identity().unwrap_or((0, 0));
    serde_json::to_string(&TranscriptLockOwner {
        token: uuid::Uuid::new_v4().simple().to_string(),
        pid: std::process::id(),
        process_started_at_ms,
    })
    .unwrap_or_else(|_| "{}".to_owned())
}

fn parse_lock_owner(raw: &str) -> Option<TranscriptLockOwner> {
    let owner: TranscriptLockOwner = serde_json::from_str(raw).ok()?;
    if owner.pid == 0 || owner.process_started_at_ms == 0 {
        return None;
    }
    Some(owner)
}

fn owner_gone(owner: &TranscriptLockOwner) -> bool {
    let own_pid = std::process::id();
    if owner.pid == own_pid {
        return match crate::schedule::runner_lease::native_identity() {
            Ok((_, start)) => !crate::schedule::runner_lease::same_process_start(
                owner.process_started_at_ms,
                start,
            ),
            Err(_) => false,
        };
    }
    if !crate::schedule::runner_lease::native_pid_alive(owner.pid) {
        return true;
    }
    let boot = crate::schedule::runner_lease::native_boot_at_ms(false).unwrap_or(0);
    match crate::schedule::native_probes::read_process_start_ms(owner.pid, boot) {
        Ok(Some(start)) => {
            !crate::schedule::runner_lease::same_process_start(owner.process_started_at_ms, start)
        }
        _ => false,
    }
}

fn canonical_target(path: &str) -> std::io::Result<PathBuf> {
    let mut current = {
        let candidate = Path::new(path);
        if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            std::env::current_dir()?.join(candidate)
        }
    };
    'resolve: for _ in 0..MAX_SYMLINK_DEPTH {
        match std::fs::canonicalize(&current) {
            Ok(real) => return Ok(real),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let mut tail = Vec::new();
                let mut probe = current.as_path();
                loop {
                    if let Ok(meta) = std::fs::symlink_metadata(probe)
                        && meta.file_type().is_symlink()
                    {
                        let link_target = std::fs::read_link(probe)?;
                        let resolved_base = if link_target.is_absolute() {
                            link_target
                        } else {
                            probe
                                .parent()
                                .unwrap_or_else(|| Path::new(""))
                                .join(link_target)
                        };
                        current = tail
                            .iter()
                            .rev()
                            .fold(resolved_base, |acc, part| acc.join(part));
                        continue 'resolve;
                    }
                    match std::fs::canonicalize(probe) {
                        Ok(real) => {
                            return Ok(tail.iter().rev().fold(real, |acc, part| acc.join(part)));
                        }
                        Err(err) if err.kind() == ErrorKind::NotFound => {
                            match (probe.parent(), probe.file_name()) {
                                (Some(parent), Some(name)) => {
                                    tail.push(name.to_owned());
                                    probe = parent;
                                }
                                _ => return Ok(current),
                            }
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::other(format!(
        "Too many levels of symbolic links resolving {}",
        current.display()
    )))
}

fn write_lock_path(target: &Path) -> PathBuf {
    let mut name = target.as_os_str().to_owned();
    name.push(".write.lock");
    PathBuf::from(name)
}

fn busy(target: &Path) -> std::io::Error {
    std::io::Error::new(
        ErrorKind::WouldBlock,
        format!("ELOCKED: Session file is busy: {}", target.display()),
    )
}

fn is_stale(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age.as_millis() as u64 > FILE_STORAGE_LOCK_STALE_MS)
}

fn publish_lock_file(path: &Path, owner: &str) -> std::io::Result<bool> {
    let Some(parent) = path.parent() else {
        return Ok(false);
    };
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("lock"),
        uuid::Uuid::new_v4().simple()
    ));
    let write_temp = || -> std::io::Result<()> {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(owner.as_bytes())
    };
    if let Err(error) = write_temp() {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    match std::fs::hard_link(&temp, path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&temp);
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&temp);
            Ok(false)
        }
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::Unsupported | ErrorKind::PermissionDenied
            ) =>
        {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let result = options
                .open(path)
                .and_then(|mut file| file.write_all(owner.as_bytes()));
            let _ = std::fs::remove_file(&temp);
            match result {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
                Err(e) => Err(e),
            }
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(error)
        }
    }
}

fn reclaim_stale_lock(path: &Path) -> std::io::Result<bool> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    if metadata.is_dir() {
        if !is_stale(path) {
            return Ok(false);
        }
        let claimed = path.with_file_name(format!(
            ".{}.stale.{}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            uuid::Uuid::new_v4().simple()
        ));
        return match std::fs::rename(path, &claimed) {
            Ok(()) => match std::fs::symlink_metadata(&claimed) {
                Ok(meta) if meta.is_dir() && is_stale(&claimed) => {
                    let _ = std::fs::remove_dir_all(&claimed);
                    Ok(true)
                }
                Ok(meta) => {
                    if meta.is_dir() {
                        if !path.exists() {
                            let _ = std::fs::rename(&claimed, path);
                        }
                    } else if std::fs::hard_link(&claimed, path).is_ok() {
                        let _ = std::fs::remove_file(&claimed);
                    } else if !path.exists() {
                        let _ = std::fs::rename(&claimed, path);
                    }
                    Ok(false)
                }
                Err(_) => Ok(false),
            },
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
            Err(_) => Ok(false),
        };
    }
    let raw = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    let reclaimable = match parse_lock_owner(&raw) {
        Some(owner) => owner_gone(&owner),
        None => is_stale(path),
    };
    if !reclaimable {
        return Ok(false);
    }
    crate::schedule::runner_lease::break_stale_lock(path, &raw)
        .map(|()| true)
        .map_err(|error| std::io::Error::other(error.to_string()))
}

/// Removes what contenders killed between creating and unlinking their temp files left beside the lock
/// (senpi#9306): `.<lock>.<id>.tmp` publish files and the `<lock>.<pid>.<id>.tmp` / `.broken` files of a
/// reclaim. A live contender's file stays: its record names a running process, or, while it is still being
/// written, it is younger than the stale window. Failures are ignored; a later acquisition sweeps again.
fn sweep_orphan_lock_temps(lock_path: &Path) {
    let (Some(parent), Some(name)) = (
        lock_path.parent(),
        lock_path.file_name().and_then(|name| name.to_str()),
    ) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let published = format!(".{name}.");
    let reclaimed = format!("{name}.");
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        let is_temp = (file_name.starts_with(&published) && file_name.ends_with(".tmp"))
            || (file_name.starts_with(&reclaimed)
                && (file_name.ends_with(".tmp") || file_name.ends_with(".broken")));
        if !is_temp {
            continue;
        }
        let path = entry.path();
        let Ok(raw) = std::fs::read(&path) else {
            continue;
        };
        // A torn record need not be UTF-8: it names no owner and ages out like an empty one.
        let orphaned = match parse_lock_owner(&String::from_utf8_lossy(&raw)) {
            Some(owner) => owner_gone(&owner),
            None => is_stale(&path),
        };
        if orphaned {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn sweep_due_slots() -> &'static Mutex<HashMap<PathBuf, Instant>> {
    static LAST_SWEEP: OnceLock<Mutex<HashMap<PathBuf, Instant>>> = OnceLock::new();
    LAST_SWEEP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Sweeps orphan lock temps on the first acquisition of a lock path, after a stale lock was
/// reclaimed, or once the stale window elapsed since the previous sweep. A sweep reads the whole
/// parent directory, so running it on every acquisition costs O(files in directory) per append.
fn sweep_orphan_lock_temps_when_due(lock_path: &Path, reclaimed: bool) {
    let now = Instant::now();
    let stale_window = std::time::Duration::from_millis(FILE_STORAGE_LOCK_STALE_MS);
    let mut last_sweeps = sweep_due_slots()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let due = reclaimed
        || last_sweeps
            .get(lock_path)
            .is_none_or(|last| now.saturating_duration_since(*last) >= stale_window);
    if due {
        sweep_orphan_lock_temps(lock_path);
        last_sweeps.insert(lock_path.to_path_buf(), now);
    }
}

/// Acquires the non-blocking canonical transcript lock `<realpath>.write.lock`
/// (senpi `lockTranscript`).
pub fn lock_transcript(path: &str) -> std::io::Result<TranscriptLock> {
    let target = canonical_target(path)?;
    let lock_path = write_lock_path(&target);
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let owner = lock_owner_record();
    if publish_lock_file(&lock_path, &owner)? {
        sweep_orphan_lock_temps_when_due(&lock_path, false);
        return Ok(TranscriptLock {
            path: lock_path,
            owner,
        });
    }
    if reclaim_stale_lock(&lock_path)? && publish_lock_file(&lock_path, &owner)? {
        sweep_orphan_lock_temps_when_due(&lock_path, true);
        return Ok(TranscriptLock {
            path: lock_path,
            owner,
        });
    }
    Err(busy(&target))
}

/// Whether `error` means the transcript lock or file is temporarily unavailable (busy or read-only).
pub fn unavailable(error: &std::io::Error) -> bool {
    is_lock_error(error)
        || matches!(
            error.kind(),
            ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_transcript_serializes_and_releases_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("s.jsonl");
        std::fs::write(&file, "{}\n").expect("write");
        let path = file.to_string_lossy().into_owned();

        let held = lock_transcript(&path).expect("first lock");
        let err = lock_transcript(&path).err().expect("second must fail busy");
        assert!(unavailable(&err), "{err}");
        drop(held);
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 1);

        let reacquired = lock_transcript(&path).expect("reacquire after drop");
        drop(reacquired);
    }

    #[test]
    fn lock_transcript_coexists_with_retention_sidecar_lock_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("s.jsonl");
        let retention_sidecar = dir.path().join("s.jsonl.lock");
        std::fs::write(&file, "{}\n").expect("write");
        std::fs::write(&retention_sidecar, "").expect("retention sidecar");
        let path = file.to_string_lossy().into_owned();

        let held = lock_transcript(&path).expect("lock must not collide with .jsonl.lock");
        let err = lock_transcript(&path).err().expect("second must fail busy");
        assert!(unavailable(&err), "{err}");
        drop(held);
        assert!(retention_sidecar.is_file());
    }

    #[test]
    fn lock_transcript_reclaims_dead_owner_and_drop_keeps_replacement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("s.jsonl");
        std::fs::write(&file, "{}\n").expect("write");
        let path = file.to_string_lossy().into_owned();
        let lock_path = write_lock_path(&canonical_target(&path).expect("canonical"));

        let dead = serde_json::json!({
            "token": "dead",
            "pid": std::process::id(),
            "processStartedAtMs": 1,
        })
        .to_string();
        std::fs::write(&lock_path, dead).expect("dead lock");
        let held = lock_transcript(&path).expect("dead owner must be reclaimed");

        let (_, start) = crate::schedule::runner_lease::native_identity().expect("identity");
        let replacement = serde_json::json!({
            "token": "replacement",
            "pid": std::process::id(),
            "processStartedAtMs": start,
        })
        .to_string();
        std::fs::write(&lock_path, &replacement).expect("replace lock");
        drop(held);
        assert_eq!(
            std::fs::read_to_string(&lock_path).expect("replacement survives"),
            replacement
        );
    }

    /// senpi#9306: the next holder removes a dead or abandoned contender's temp files and keeps a live one's.
    #[test]
    fn lock_transcript_sweeps_orphan_temps_and_keeps_live_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("s.jsonl");
        std::fs::write(&file, "{}\n").expect("write");
        let path = file.to_string_lossy().into_owned();
        let lock_path = write_lock_path(&canonical_target(&path).expect("canonical"));
        let name = lock_path.file_name().expect("name").to_string_lossy();
        let sibling = |file_name: String| lock_path.with_file_name(file_name);
        let (_, start) = crate::schedule::runner_lease::native_identity().expect("identity");
        let record = |started: u64| {
            serde_json::json!({"token":"t","pid":std::process::id(),"processStartedAtMs":started})
                .to_string()
        };
        let dead_publish = sibling(format!(".{name}.0a1b.tmp"));
        let dead_reclaim = sibling(format!("{name}.7.0a1b.broken"));
        let abandoned = sibling(format!("{name}.7.2c3d.tmp"));
        let live = sibling(format!(".{name}.4e5f.tmp"));
        let being_written = sibling(format!(".{name}.6a7b.tmp"));
        let unrelated = sibling("other.jsonl.write.lock.7.0a1b.tmp".to_owned());
        std::fs::write(&dead_publish, record(1)).expect("dead publish temp");
        std::fs::write(&dead_reclaim, record(1)).expect("dead reclaim aside");
        std::fs::write(&abandoned, "").expect("empty temp");
        filetime::set_file_mtime(&abandoned, filetime::FileTime::from_unix_time(0, 0))
            .expect("age temp");
        let torn = sibling(format!("{name}.7.8c9d.tmp"));
        std::fs::write(&torn, [0xff, 0xfe]).expect("torn temp");
        filetime::set_file_mtime(&torn, filetime::FileTime::from_unix_time(0, 0))
            .expect("age torn temp");
        std::fs::write(&live, record(start)).expect("live temp");
        std::fs::write(&being_written, "").expect("fresh temp");
        std::fs::write(&unrelated, record(1)).expect("another lock's temp");

        drop(lock_transcript(&path).expect("lock"));

        for removed in [&dead_publish, &dead_reclaim, &abandoned, &torn] {
            assert!(!removed.exists(), "{}", removed.display());
        }
        for kept in [&live, &being_written, &unrelated] {
            assert!(kept.exists(), "{}", kept.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn lock_transcript_excludes_symlink_alias_and_real_path_in_both_directions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real.jsonl");
        let alias = dir.path().join("alias.jsonl");
        std::fs::write(&real, "{}\n").expect("write");
        std::os::unix::fs::symlink(&real, &alias).expect("symlink");
        let real_s = real.to_string_lossy().into_owned();
        let alias_s = alias.to_string_lossy().into_owned();

        let held_alias = lock_transcript(&alias_s).expect("lock alias");
        assert!(unavailable(
            &lock_transcript(&real_s).err().expect("real blocked")
        ));
        drop(held_alias);

        let held_real = lock_transcript(&real_s).expect("lock real");
        assert!(unavailable(
            &lock_transcript(&alias_s).err().expect("alias blocked")
        ));
        drop(held_real);
    }

    #[cfg(unix)]
    #[test]
    fn lock_transcript_excludes_dangling_symlink_alias_and_missing_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("future.jsonl");
        let alias = dir.path().join("alias.jsonl");
        std::os::unix::fs::symlink(&real, &alias).expect("dangling symlink");
        let real_s = real.to_string_lossy().into_owned();
        let alias_s = alias.to_string_lossy().into_owned();

        let held_alias = lock_transcript(&alias_s).expect("lock dangling alias");
        assert!(unavailable(
            &lock_transcript(&real_s)
                .err()
                .expect("missing real path blocked by dangling alias lock")
        ));
        drop(held_alias);

        let held_real = lock_transcript(&real_s).expect("lock missing real path");
        assert!(unavailable(
            &lock_transcript(&alias_s)
                .err()
                .expect("dangling alias blocked by real path lock")
        ));
        drop(held_real);
    }
}
