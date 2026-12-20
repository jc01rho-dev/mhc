//! Port of senpi `packages/coding-agent/src/core/session-file-lock.ts` (senpi#8656: `ce05567a46`,
//! `d46b73028e`, `9b749d192e` combined end state).
//!
//! Serializes transcript writers, rewrites, discards, and tail repairs on one canonical `<path>.lock`
//! directory so symlink aliases and real paths contend on the same lock without waiting.

use std::io::ErrorKind;
use std::path::Path;

use crate::lockfile_policy::{LockGuard, acquire_host_lock_sync, is_lock_error};

/// Held transcript lock, released automatically on drop.
pub struct TranscriptLock {
    _lock: LockGuard,
}

fn canonical_target(path: &str) -> std::io::Result<String> {
    match std::fs::canonicalize(path) {
        Ok(real) => Ok(real.to_string_lossy().into_owned()),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let candidate = Path::new(path);
            if let (Some(parent), Some(name)) = (candidate.parent(), candidate.file_name())
                && !parent.as_os_str().is_empty()
                && let Ok(real_parent) = std::fs::canonicalize(parent)
            {
                return Ok(real_parent.join(name).to_string_lossy().into_owned());
            }
            Ok(path.to_owned())
        }
        Err(error) => Err(error),
    }
}

fn busy(path: &str) -> std::io::Error {
    std::io::Error::new(
        ErrorKind::WouldBlock,
        format!("ELOCKED: Session file is busy: {path}"),
    )
}

/// Acquires the non-blocking canonical transcript lock `<realpath>.lock` (senpi `lockTranscript`).
pub fn lock_transcript(path: &str) -> std::io::Result<TranscriptLock> {
    let target = canonical_target(path)?;
    let lock = acquire_host_lock_sync(&target, 0).map_err(|_| busy(&target))?;
    Ok(TranscriptLock { _lock: lock })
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

        let reacquired = lock_transcript(&path).expect("reacquire after drop");
        drop(reacquired);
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
