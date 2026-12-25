//! Crash-safe file replacement.

use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// A durable step of [`write_atomically_with`], reported to the test hook before it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicStep {
    CreateTemp,
    Write,
    /// Only on Unix, and only when the permission of the result is set.
    SetMode,
    FsyncFile,
    Rename,
    FsyncDir,
}

/// Hook called before each step; returning an error makes the step fail with that error.
pub type AtomicHook<'a> = &'a dyn Fn(AtomicStep) -> io::Result<()>;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A temp path next to `path`, unique per call: `<name>.<pid>.<counter>.<random>.tmp`. The random part
/// keeps a file left by a crash out of the way when a later process gets the same pid (containers).
pub fn unique_temp_path(path: &Path) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let random = RandomState::new().build_hasher().finish();
    path.with_file_name(format!(
        "{name}.{}.{counter}.{random:016x}.tmp",
        std::process::id()
    ))
}

/// Replaces `path` with `bytes` so that the target holds either the old or the new content,
/// never a partial write.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomically_with(path, bytes, &|_| Ok(()))
}

/// [`write_atomically`] with a hook that can inject failures (tests).
pub fn write_atomically_with(path: &Path, bytes: &[u8], hook: AtomicHook<'_>) -> io::Result<()> {
    replace_through_temp(path, bytes, None, hook)
}

/// Replaces the content of `path` with `bytes`, like [`write_atomically`], for a file the user may
/// have linked or restricted: a symlink stays a link and its target is replaced, even when that
/// target does not exist yet.
///
/// `mode` is the Unix permission of the result; `None` keeps the permission of the replaced file.
/// When the result has such a permission (a given mode, or a replaced file), the temp file is
/// readable by its owner only until the content is complete. A new file with `None` follows the
/// umask from the start, like [`std::fs::write`], as upstream writes settings and trust; a file
/// with secrets goes through [`replace_private_file`]. A mount that refuses chmod (WSL drives,
/// some FUSE and network mounts) keeps the private permission, and the save succeeds. Windows
/// ignores `mode`.
pub fn replace_file(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    replace_file_with(path, bytes, mode, &|_| Ok(()))
}

/// [`replace_file`] with a hook that can inject failures (tests).
pub fn replace_file_with(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    hook: AtomicHook<'_>,
) -> io::Result<()> {
    let target = resolve_replace_target(path)?;
    let mode = match mode {
        Some(mode) => Some(mode),
        None => current_mode(&target)?,
    };
    replace_target(path, &target, bytes, mode, hook)
}

/// [`replace_file`] for a file with secrets: a file that does not exist yet is created with mode
/// 0600, whatever the umask, and an existing one keeps its permission.
pub fn replace_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let target = resolve_replace_target(path)?;
    let mode = current_mode(&target)?.unwrap_or(0o600);
    replace_target(path, &target, bytes, Some(mode), &|_| Ok(()))
}

/// Replaces `target`, the file that `path` names after its links.
fn replace_target(
    path: &Path,
    target: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    hook: AtomicHook<'_>,
) -> io::Result<()> {
    replace_through_temp(target, bytes, mode, hook).map_err(|error| {
        // The caller names `path`; behind a link the file that failed is another one. A sharing
        // violation stays as it is, because callers recognise it by its OS code.
        if !is_sharing_violation(&error) && std::fs::read_link(path).is_ok() {
            io::Error::new(error.kind(), format!("{}: {error}", target.display()))
        } else {
            error
        }
    })
}

/// The file behind `path`: the end of its symlinks, whether or not that file exists.
pub fn resolve_replace_target(path: &Path) -> io::Result<PathBuf> {
    match std::fs::canonicalize(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        resolved => return resolved,
    }
    let target = end_of_links(path)?;
    if target != path && !parent_dir(&target).is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "{} links to {}, whose folder does not exist",
                path.display(),
                target.display()
            ),
        ));
    }
    Ok(target)
}

/// Links followed by [`end_of_links`] before it gives up, as many as Linux follows.
const MAX_LINK_HOPS: usize = 40;

/// The first path in the chain of links from `path` that is not a link. A loop of links is already
/// an error of `canonicalize`, but another process can make one right after that call.
fn end_of_links(path: &Path) -> io::Result<PathBuf> {
    let mut target = path.to_path_buf();
    for _ in 0..=MAX_LINK_HOPS {
        match std::fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.is_symlink() => {
                target = parent_dir(&target).join(std::fs::read_link(&target)?);
            }
            Ok(_) => return Ok(target),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(target),
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(format!(
        "too many levels of symbolic links at {}",
        path.display()
    )))
}

#[cfg(unix)]
fn current_mode(path: &Path) -> io::Result<Option<u32>> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata.permissions().mode() & 0o7777)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn current_mode(_path: &Path) -> io::Result<Option<u32>> {
    Ok(None)
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn replace_through_temp(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    hook: AtomicHook<'_>,
) -> io::Result<()> {
    let temp = unique_temp_path(path);
    let result = write_temp_and_rename(path, &temp, bytes, mode, hook);
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn write_temp_and_rename(
    path: &Path,
    temp: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    hook: AtomicHook<'_>,
) -> io::Result<()> {
    hook(AtomicStep::CreateTemp)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if mode.is_some() {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(temp)?;
    hook(AtomicStep::Write)?;
    file.write_all(bytes)?;
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        tolerate_refusal(
            hook(AtomicStep::SetMode)
                .and_then(|()| file.set_permissions(std::fs::Permissions::from_mode(mode))),
        )?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    tolerate_refusal(hook(AtomicStep::FsyncFile).and_then(|()| file.sync_all()))?;
    drop(file);
    hook(AtomicStep::Rename)?;
    rename_over(temp, path)?;
    #[cfg(not(windows))]
    tolerate_refusal(hook(AtomicStep::FsyncDir).and_then(|()| sync_dir(parent_dir(path))))?;
    Ok(())
}

#[cfg(not(windows))]
fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Waits between the attempts of [`rename_over`], 910 ms in total.
const RENAME_RETRY_DELAYS_MS: [u64; 8] = [10, 20, 40, 80, 160, 200, 200, 200];

/// Whether `error` is a Windows failure that ends by itself when another process (editor,
/// antivirus) closes the file. A real permission problem gives the same code 5, so retries must be
/// bounded and end in the original error.
pub fn is_sharing_violation(error: &io::Error) -> bool {
    cfg!(windows) && has_sharing_code(error)
}

/// ERROR_ACCESS_DENIED (also a pending delete), ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION.
/// `io::ErrorKind` has no name for the last two.
fn has_sharing_code(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

/// Renames `from` to `to` and replaces `to`.
///
/// `std::fs::rename` already replaces the target on Windows, so the only recoverable failures are
/// those of [`is_sharing_violation`]. They are retried for about one second; the destination is
/// never deleted first, because a failed rename after the delete would leave no file at all.
///
/// Not for a rename that claims a file: there a failure means that another process won.
pub fn rename_over(from: &Path, to: &Path) -> io::Result<()> {
    rename_over_with(
        cfg!(windows),
        || std::fs::rename(from, to),
        std::thread::sleep,
    )
}

/// The retry rule of [`rename_over`] with a given platform, rename and sleep (tests).
pub fn rename_over_with(
    windows: bool,
    mut rename: impl FnMut() -> io::Result<()>,
    mut sleep: impl FnMut(Duration),
) -> io::Result<()> {
    for delay in RENAME_RETRY_DELAYS_MS {
        match rename() {
            Err(error) if windows && has_sharing_code(&error) => {
                sleep(Duration::from_millis(delay));
            }
            done => return done,
        }
    }
    rename()
}

/// Some filesystems cannot fsync or chmod; those failure kinds are not fatal.
pub fn tolerate_refusal(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::Unsupported
                    | io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

/// Creates `path` exclusively (fails if it exists), writes `bytes` and syncs it.
pub fn write_exclusive(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file: File = OpenOptions::new().write(true).create_new(true).open(path)?;
    let result = file
        .write_all(bytes)
        .and_then(|()| tolerate_refusal(file.sync_all()));
    if result.is_err() {
        drop(file);
        let _ = std::fs::remove_file(path);
    }
    result
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn following_links_stops_at_a_loop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        symlink("b", &a).expect("link");
        symlink("a", &b).expect("link");
        let error = end_of_links(&a).expect_err("loop");
        assert!(error.to_string().contains("too many levels"), "{error}");
        std::fs::remove_file(&b).expect("remove");
        assert_eq!(end_of_links(&a).expect("dangling"), b);
    }
}
