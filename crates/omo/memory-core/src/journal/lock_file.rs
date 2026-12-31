//! Port of `packages/memory-core/src/journal/lock-file.ts`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::support::random::random_id;

fn is_windows_sharing_error(error: &io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 13 | 16 | 32))
}

pub fn read_raw_if_present(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn unlink_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn sibling(lock_path: &Path, kind: &str) -> PathBuf {
    let mut name = lock_path.as_os_str().to_owned();
    name.push(format!(".{kind}-{}-{}", std::process::id(), random_id()));
    PathBuf::from(name)
}

fn create_exclusive(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Publish the completed candidate without replacing an existing owner.
pub fn publish_journal_lock(lock_path: &Path, payload: &str) -> io::Result<bool> {
    let candidate = sibling(lock_path, "candidate");
    let mut file = create_exclusive(&candidate)?;
    let written = file.write_all(payload.as_bytes());
    drop(file);
    let result = written.and_then(|()| match fs::hard_link(&candidate, lock_path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::PermissionDenied | ErrorKind::Unsupported
            ) =>
        {
            publish_exclusive_fallback(lock_path, payload.as_bytes())
        }
        Err(error) => Err(error),
    });
    unlink_quietly(&candidate)?;
    result
}

fn publish_exclusive_fallback(lock_path: &Path, bytes: &[u8]) -> io::Result<bool> {
    let mut file = match create_exclusive(lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(error),
    };
    if let Err(error) = file.write_all(bytes) {
        drop(file);
        unlink_quietly(lock_path)?;
        return Err(error);
    }
    Ok(true)
}

fn unlink_quietly(path: &Path) -> io::Result<()> {
    match unlink_if_present(path) {
        Err(error) if is_windows_sharing_error(&error) => Ok(()),
        result => result,
    }
}

/// Compare the exact owner record, restoring a mismatch without overwriting a newer publication.
pub fn remove_journal_lock_if_matches(lock_path: &Path, expected_raw: &str) -> io::Result<bool> {
    let tombstone = sibling(lock_path, "reaping");
    match fs::rename(lock_path, &tombstone) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound || is_windows_sharing_error(&error) => {
            return Ok(false);
        }
        Err(error) => return Err(error),
    }
    let Some(moved) = read_raw_if_present(&tombstone)? else {
        return Ok(true);
    };
    if moved == expected_raw {
        unlink_quietly(&tombstone)?;
        return Ok(true);
    }
    let restored = match fs::hard_link(&tombstone, lock_path) {
        Err(error) if matches!(error.kind(), ErrorKind::AlreadyExists | ErrorKind::NotFound) => {
            Ok(())
        }
        result => result,
    };
    unlink_quietly(&tombstone)?;
    restored.map(|()| false)
}
