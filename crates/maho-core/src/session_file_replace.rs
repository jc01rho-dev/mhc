//! Port of senpi packages/coding-agent/src/core/session-file-replace.ts.
//!
//! Replaces a session file through a temp file in the same directory: write, fsync, rename, then fsync
//! the directory, so a crash or a full disk never leaves a half-written file at the path. If the directory
//! refuses staging, the caller can defer migration. Never truncate the original.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::session_file_identity::{FileIdentity, capture_and_close_file_identity};

/// Receives the identity of the descriptor that wrote the replacement, before it closed.
pub type CaptureIdentity<'a> = &'a mut dyn FnMut(Option<FileIdentity>);

struct ReplaceTarget {
    path: PathBuf,
    #[cfg_attr(not(unix), allow(dead_code))]
    mode: Option<u32>,
}

/// A symlinked session file keeps its link: the replacement lands on the file it points at.
fn resolve_target(file_path: &Path) -> std::io::Result<ReplaceTarget> {
    match std::fs::canonicalize(file_path) {
        Ok(path) => {
            let metadata = std::fs::metadata(&path)?;
            Ok(ReplaceTarget {
                mode: mode_of(&metadata),
                path,
            })
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(ReplaceTarget {
            path: file_path.to_owned(),
            mode: None,
        }),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn mode_of(metadata: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(metadata.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn mode_of(_metadata: &std::fs::Metadata) -> Option<u32> {
    None
}

/// The temp file cannot be created because the directory refuses new entries.
fn directory_not_writable(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
    )
}

fn open_temp(temp_path: &Path) -> std::io::Result<File> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp_path)
    {
        Ok(file) => Ok(file),
        Err(error) if directory_not_writable(&error) => Err(std::io::Error::new(
            error.kind(),
            SessionStagingError {
                code: error.raw_os_error(),
            },
        )),
        Err(error) => Err(error),
    }
}

/// senpi `SessionStagingError`: the directory refuses the temp file a session rewrite needs
/// (EACCES/EPERM/EROFS), so the rewrite cannot be staged and the original stays byte-identical.
#[derive(Debug)]
pub struct SessionStagingError {
    pub code: Option<i32>,
}

impl std::fmt::Display for SessionStagingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Cannot stage a session rewrite. Reopen after restoring directory write access.",
        )
    }
}

impl std::error::Error for SessionStagingError {}

/// Whether a rewrite failed because the directory refused its temp file (senpi `SessionStagingError`).
pub fn is_staging_error(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<SessionStagingError>())
}

fn finish(file: File, path: &Path, capture: &mut Option<CaptureIdentity<'_>>) {
    match capture {
        Some(capture) => (*capture)(capture_and_close_file_identity(
            file,
            &path.to_string_lossy(),
        )),
        None => drop(file),
    }
}

fn write_durably(
    mut file: File,
    chunks: &[&[u8]],
    target: &ReplaceTarget,
    path: &Path,
    capture: &mut Option<CaptureIdentity<'_>>,
) -> std::io::Result<()> {
    let result = (|| {
        #[cfg(unix)]
        if let Some(mode) = target.mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = target;
        for chunk in chunks {
            file.write_all(chunk)?;
        }
        file.sync_all()
    })();
    finish(file, path, capture);
    result
}

/// Replace `to` with `from`.
///
/// `std::fs::rename` maps to `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)` on Windows, where the call
/// fails while any other process still has the destination open without `FILE_SHARE_DELETE`
/// (editors, antivirus, `tail`) or while a previous delete of it is still pending. Those are
/// transient: retry briefly instead of failing the whole session rewrite. The destination is never
/// deleted first, because a failed rename after a delete would leave no file at all.
fn rename_over(from: &Path, to: &Path) -> std::io::Result<()> {
    let attempts = if cfg!(windows) { 5 } else { 1 };
    let mut attempt = 0;
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) => {
                attempt += 1;
                let retryable = cfg!(windows)
                    && matches!(
                        error.kind(),
                        ErrorKind::PermissionDenied | ErrorKind::WouldBlock
                    );
                if !retryable || attempt >= attempts {
                    return Err(error);
                }
                std::thread::sleep(std::time::Duration::from_millis(10 * attempt));
            }
        }
    }
}

/// Directory fsync is not a supported operation everywhere; the rename itself already happened.
fn sync_directory(directory: &Path) -> std::io::Result<()> {
    let Ok(handle) = File::open(directory) else {
        return Ok(());
    };
    match handle.sync_all() {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::InvalidInput | ErrorKind::Unsupported | ErrorKind::IsADirectory
            ) || error.raw_os_error() == Some(95) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Replaces `file_path` with `chunks` atomically. `capture` receives the written descriptor's identity
/// before it closes (senpi#4272); it is delivered only once the replacement is in place. A directory that
/// refuses the temp file fails with [`SessionStagingError`] before the original is touched (senpi#8483).
pub fn replace_file_atomically(
    file_path: &Path,
    chunks: &[&[u8]],
    capture: Option<CaptureIdentity<'_>>,
) -> std::io::Result<()> {
    let mut identity: Option<Option<FileIdentity>> = None;
    let mut record = |value: Option<FileIdentity>| identity = Some(value);
    let mut captured: Option<CaptureIdentity<'_>> = if capture.is_some() {
        Some(&mut record as CaptureIdentity<'_>)
    } else {
        None
    };
    let target = resolve_target(file_path)?;
    let directory = target
        .path
        .parent()
        .map(Path::to_owned)
        .unwrap_or_else(|| PathBuf::from("."));
    let base = target
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp_path = directory.join(format!(".{base}.{}.tmp", uuid::Uuid::new_v4()));
    let temp = open_temp(&temp_path)?;
    let written = write_durably(temp, chunks, &target, file_path, &mut captured)
        .and_then(|()| rename_over(&temp_path, &target.path));
    if let Err(error) = written {
        // A temp file that cannot be removed is reported with the write error (upstream AggregateError).
        return match std::fs::remove_file(&temp_path) {
            Ok(()) => Err(error),
            Err(cleanup) if cleanup.kind() == ErrorKind::NotFound => Err(error),
            Err(cleanup) => Err(std::io::Error::new(
                error.kind(),
                format!(
                    "session file rewrite failed and its temporary file could not be removed: {error}; {cleanup}"
                ),
            )),
        };
    }
    if let (Some(capture), Some(identity)) = (capture, identity) {
        capture(identity);
    }
    sync_directory(&directory)
        .map_err(|cause| std::io::Error::new(cause.kind(), SessionReplaceCommitted { cause }))
}

/// Creates `file_path` with `chunks` only when no file exists there yet, refusing to overwrite
/// a file a peer recreated meanwhile (`ErrorKind::AlreadyExists`).
pub fn create_file_atomically_if_absent(
    file_path: &Path,
    chunks: &[&[u8]],
    capture: Option<CaptureIdentity<'_>>,
) -> std::io::Result<()> {
    if std::fs::symlink_metadata(file_path).is_ok() {
        return Err(std::io::Error::new(
            ErrorKind::AlreadyExists,
            format!("session file already exists: {}", file_path.display()),
        ));
    }
    let mut identity: Option<Option<FileIdentity>> = None;
    let mut record = |value: Option<FileIdentity>| identity = Some(value);
    let mut captured: Option<CaptureIdentity<'_>> = if capture.is_some() {
        Some(&mut record as CaptureIdentity<'_>)
    } else {
        None
    };
    let target = ReplaceTarget {
        path: file_path.to_owned(),
        mode: None,
    };
    let directory = target
        .path
        .parent()
        .map(Path::to_owned)
        .unwrap_or_else(|| PathBuf::from("."));
    let base = target
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp_path = directory.join(format!(".{base}.{}.tmp", uuid::Uuid::new_v4()));
    let Some(temp) = open_temp(&temp_path)? else {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target.path)?;
        write_durably(file, chunks, &target, file_path, &mut captured)?;
        if let (Some(capture), Some(identity)) = (capture, identity) {
            capture(identity);
        }
        return Ok(());
    };
    let written = write_durably(temp, chunks, &target, file_path, &mut captured).and_then(|()| {
        match std::fs::hard_link(&temp_path, &target.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Err(error),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::Unsupported | ErrorKind::PermissionDenied
                ) =>
            {
                let file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target.path)?;
                write_durably(file, chunks, &target, file_path, &mut captured)
            }
            Err(error) => Err(error),
        }
    });
    let cleanup = std::fs::remove_file(&temp_path);
    if let Err(error) = written {
        return match cleanup {
            Ok(()) => Err(error),
            Err(clean_err) if clean_err.kind() == ErrorKind::NotFound => Err(error),
            Err(clean_err) => Err(std::io::Error::new(
                error.kind(),
                format!(
                    "session file recreate failed and its temporary file could not be removed: {error}; {clean_err}"
                ),
            )),
        };
    }
    if let Err(clean_err) = cleanup
        && clean_err.kind() != ErrorKind::NotFound
    {
        return Err(clean_err);
    }
    if let (Some(capture), Some(identity)) = (capture, identity) {
        capture(identity);
    }
    sync_directory(&directory)
        .map_err(|cause| std::io::Error::new(cause.kind(), SessionReplaceCommitted { cause }))
}

/// Replacement is in place; only the directory fsync after rename failed (senpi `committed: true`).
#[derive(Debug, thiserror::Error)]
#[error("Session replacement committed but directory sync failed: {cause}")]
pub struct SessionReplaceCommitted {
    pub cause: std::io::Error,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_the_file_and_leaves_no_temp_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, "old\n").expect("write");
        replace_file_atomically(&path, &[b"a\n".as_slice(), [0xff, b'\n'].as_slice()], None)
            .expect("replace");
        assert_eq!(std::fs::read(&path).expect("read"), b"a\n\xff\n");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .expect("dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn hands_the_written_descriptor_identity_to_the_capture() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("s.jsonl");
        let mut seen = None;
        let mut capture = |identity: Option<FileIdentity>| seen = identity;
        replace_file_atomically(
            &path,
            &[b"x\n".as_slice()],
            Some(&mut capture as CaptureIdentity<'_>),
        )
        .expect("replace");
        let identity = seen.expect("identity");
        assert!(crate::session_file_identity::same_file(
            &File::open(&path).expect("open"),
            &identity
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_file_keeps_its_link_and_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real.jsonl");
        std::fs::write(&real, "old\n").expect("write");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let link = dir.path().join("link.jsonl");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        replace_file_atomically(&link, &[b"new\n".as_slice()], None).expect("replace");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("lstat")
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).expect("read"), "new\n");
        assert_eq!(
            std::fs::metadata(&real).expect("stat").permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn creates_a_missing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("new.jsonl");
        replace_file_atomically(&target, &[b"x\n".as_slice()], None).expect("replace");
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "x\n");
    }

    // senpi#8483: opening the original with `w` would destroy it before the first migration write.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_refuses_the_temp_file_leaves_the_original_byte_identical() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, "original\n").expect("write");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555))
            .expect("chmod");
        let refused = replace_file_atomically(&path, &[b"migrated\n".as_slice()], None);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
            .expect("restore");
        let error = refused.expect_err("staging is refused");
        assert!(is_staging_error(&error), "{error}");
        assert_eq!(
            error.to_string(),
            "Cannot stage a session rewrite. Reopen after restoring directory write access."
        );
        assert_eq!(std::fs::read(&path).expect("read"), b"original\n");
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("dir").count(),
            1,
            "no temp file is left beside the original"
        );
    }
}
