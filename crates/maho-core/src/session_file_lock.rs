//! Port of senpi `packages/coding-agent/src/core/session-file-lock.ts` (senpi#8656: `ce05567a46`,
//! `d46b73028e`, `9b749d192e` combined end state).
//!
//! Serializes transcript writers, rewrites, discards, and tail repairs on one canonical
//! `<realpath>.write.lock` directory so symlink aliases and real paths contend on the same lock
//! without waiting and without colliding with `SessionManager`'s `<session>.jsonl.lock` retention
//! sidecar file.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::lockfile_policy::{FILE_STORAGE_LOCK_STALE_MS, is_lock_error};

/// Held transcript lock, released automatically on drop.
pub struct TranscriptLock {
    dir: PathBuf,
}

impl Drop for TranscriptLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.dir);
    }
}

fn canonical_target(path: &str) -> std::io::Result<PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(real) => Ok(real),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let candidate = Path::new(path);
            let absolute = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                std::env::current_dir()?.join(candidate)
            };
            let mut tail = Vec::new();
            let mut base = absolute.as_path();
            loop {
                match std::fs::canonicalize(base) {
                    Ok(real) => {
                        return Ok(tail.iter().rev().fold(real, |acc, part| acc.join(part)));
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {
                        match (base.parent(), base.file_name()) {
                            (Some(parent), Some(name)) => {
                                tail.push(name.to_owned());
                                base = parent;
                            }
                            _ => return Ok(absolute),
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        Err(error) => Err(error),
    }
}

fn write_lock_dir(target: &Path) -> PathBuf {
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

fn is_stale(dir: &Path) -> bool {
    std::fs::metadata(dir)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age.as_millis() as u64 > FILE_STORAGE_LOCK_STALE_MS)
}

fn reclaim_stale_dir(dir: &Path) -> bool {
    let claimed = dir.with_file_name(format!(
        ".{}.stale.{}",
        dir.file_name().unwrap_or_default().to_string_lossy(),
        uuid::Uuid::new_v4()
    ));
    match std::fs::rename(dir, &claimed) {
        Ok(()) => {
            let _ = std::fs::remove_dir_all(&claimed);
            true
        }
        Err(error) if error.kind() == ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Acquires the non-blocking canonical transcript lock `<realpath>.write.lock`
/// (senpi `lockTranscript`).
pub fn lock_transcript(path: &str) -> std::io::Result<TranscriptLock> {
    let target = canonical_target(path)?;
    let dir = write_lock_dir(&target);
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::create_dir(&dir) {
        Ok(()) => Ok(TranscriptLock { dir }),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            if is_stale(&dir) && reclaim_stale_dir(&dir) {
                match std::fs::create_dir(&dir) {
                    Ok(()) => return Ok(TranscriptLock { dir }),
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                        return Err(busy(&target));
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(busy(&target))
        }
        Err(error) => Err(error),
    }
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
}
