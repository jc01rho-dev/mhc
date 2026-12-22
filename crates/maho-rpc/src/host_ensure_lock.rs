//! The ensure lock of one endpoint (senpi `rpc/host-ensure-lock.ts`): the one lock every operation that
//! changes WHO serves a socket takes first (`ensureHost`, `handoffHost`, `host gc`). It is keyed by the
//! socket's transport address rather than by any agent directory, and on POSIX by the canonical spelling
//! of that address, so two installations or two spellings of one socket exclude each other.
use crate::host_endpoint_names::canonical_endpoint_path;
use crate::ownership_safe_lock::{
    LockError, LockRetries, OwnershipSafeLock, acquire_ownership_safe_lock,
};
use crate::socket_transport::resolve_socket_transport_address;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Per-connection acquisition budget. Each busy retry yields to the event loop.
const LOCK_BUSY_WAIT_MS: u64 = 100;

/// This OS user's id: the lock directory is one per user. Windows has no uid here and keeps `0`.
///
/// It is the EFFECTIVE uid, not the real uid: a directory this process creates is owned by its effective uid, so the
/// name and the ownership proof must both follow geteuid. Under sudo (euid != ruid) the real uid would refuse the very
/// directory this process just made.
fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        rustix::process::geteuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// The directory every endpoint lock lives in: one per OS user (senpi#6738). A single shared directory in the shared
/// temp dir was created by whichever user started an engine first, and every other user of the computer could then
/// not start one (EACCES).
fn host_lock_directory(base: &Path, uid: u32) -> PathBuf {
    base.join(format!("senpi-rpc-host-locks-{uid}"))
}

/// The endpoint lock every ensure of `socket` serializes on, without its `.lock` suffix. The root is per user; the
/// socket name inside it is unchanged, so existing single-user installs keep their lock files' names.
pub fn host_ensure_lock_target(socket: &str, platform: &str) -> PathBuf {
    host_lock_directory(&std::env::temp_dir(), current_uid())
        .join(create_socket_lock_name(socket, platform))
}

pub async fn acquire_host_ensure_lock(
    socket: &str,
    wait_ms: u64,
    platform: &str,
) -> Result<OwnershipSafeLock, LockError> {
    let target = host_ensure_lock_target(socket, platform);
    prepare_host_lock_directory_in(&std::env::temp_dir())?;
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&target)?;
    let mut lock_path = target.into_os_string();
    lock_path.push(".lock");
    acquire_ownership_safe_lock(&PathBuf::from(lock_path), host_ensure_lock_options(wait_ms)).await
}

/// The refusal of a lock directory that is not a private directory of this user (senpi#7872).
pub const HOST_LOCK_DIR_UNSAFE: &str = "host_lock_dir_unsafe";

#[cfg(unix)]
fn lock_dir_unsafe(directory: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!(
            "{HOST_LOCK_DIR_UNSAFE}: {} is not a private directory of this user",
            directory.display()
        ),
    )
}

/// Creates this user's lock directory under `base` 0700, or proves an existing one is a real directory of this user:
/// opened without following a symlink and checked through that handle, so nothing planted at the predictable name is
/// ever used or changed (senpi#7872). A loose mode is tightened through the same handle. Anything else is refused with
/// [`HOST_LOCK_DIR_UNSAFE`] instead of an unexplained start failure.
fn prepare_host_lock_directory_in(base: &Path) -> std::io::Result<PathBuf> {
    prepare_host_lock_directory_for(base, current_uid())
}

fn prepare_host_lock_directory_for(base: &Path, uid: u32) -> std::io::Result<PathBuf> {
    let directory = host_lock_directory(base, uid);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
        // Whatever this left at the predictable name is judged next, through a no-follow handle: a directory this run
        // made is accepted, and anything else - a regular file, a FIFO, a dangling symlink, another user's directory -
        // is refused with the same code instead of an unexplained start failure. The create's own error is therefore
        // not propagated: AlreadyExists for an existing directory is the ordinary case, and every other failure still
        // leaves the name to the proof below.
        match std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)
        {
            Ok(()) | Err(_) => {}
        }
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&directory)
            .map_err(|_| lock_dir_unsafe(&directory))?;
        let metadata = handle.metadata()?;
        if !metadata.is_dir() || metadata.uid() != uid {
            return Err(lock_dir_unsafe(&directory));
        }
        if metadata.mode() & 0o077 != 0 {
            handle.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(&directory)?;
    Ok(directory)
}

pub fn host_ensure_lock_options(wait_ms: u64) -> LockRetries {
    LockRetries {
        retries: wait_ms.div_ceil(LOCK_BUSY_WAIT_MS) as u32,
        min_timeout: Duration::from_millis(20),
        max_timeout: Duration::from_millis(LOCK_BUSY_WAIT_MS),
    }
}

fn create_socket_lock_name(socket: &str, platform: &str) -> String {
    hex::encode(Sha256::digest(
        socket_lock_address(socket, platform).as_bytes(),
    ))[..32]
        .to_owned()
}

/// One address per PHYSICAL socket: the canonical endpoint path on POSIX; named pipes and abstract
/// sockets have no directory to resolve.
fn socket_lock_address(socket: &str, platform: &str) -> String {
    if platform == "win32" || socket.starts_with('\0') {
        return resolve_socket_transport_address(socket, platform, None)
            .unwrap_or_else(|_| socket.to_owned());
    }
    canonical_endpoint_path(socket, platform)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_spellings_of_one_socket_share_one_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plain = dir.path().join("h.sock").to_string_lossy().into_owned();
        let dotted = format!("{}/./h.sock", dir.path().display());
        assert_eq!(
            host_ensure_lock_target(&plain, "linux"),
            host_ensure_lock_target(&dotted, "linux")
        );
        let name = host_ensure_lock_target(&plain, "linux");
        assert_eq!(name.file_name().map(|name| name.len()), Some(32));
    }

    #[test]
    fn retries_cover_the_wait_in_busy_slices() {
        let options = host_ensure_lock_options(2_050);
        assert_eq!(options.retries, 21);
        assert_eq!(options.max_timeout, Duration::from_millis(100));
    }

    // senpi#6738: each OS user gets its own lock root, `senpi-rpc-host-locks-<uid>`.
    #[test]
    fn the_lock_root_is_per_user() {
        let target = host_ensure_lock_target("/tmp/x.sock", "linux");
        let root = target.parent().expect("lock root");
        assert_eq!(root.parent(), Some(std::env::temp_dir().as_path()));
        assert_eq!(
            root.file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            Some(format!("senpi-rpc-host-locks-{}", current_uid()))
        );
        assert_ne!(
            host_lock_directory(Path::new("/t"), 1000),
            host_lock_directory(Path::new("/t"), 1001)
        );
    }

    // senpi#7872: the lock directory is a 0700 directory of this user, tightened when it was left loose.
    #[cfg(unix)]
    #[test]
    fn the_lock_directory_is_private_and_a_loose_one_is_tightened() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let base = tempfile::tempdir().expect("tempdir");
        let directory = host_lock_directory(base.path(), current_uid());
        std::fs::create_dir(&directory).expect("mkdir");
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o777))
            .expect("loosen");

        assert_eq!(
            prepare_host_lock_directory_in(base.path()).expect("prepared"),
            directory
        );

        let metadata = std::fs::metadata(&directory).expect("stat");
        assert_eq!(metadata.mode() & 0o777, 0o700);
        assert_eq!(metadata.uid(), current_uid());
        // A directory that did not exist is created private.
        let fresh = tempfile::tempdir().expect("tempdir");
        let created = prepare_host_lock_directory_in(fresh.path()).expect("created");
        assert_eq!(
            std::fs::metadata(created).expect("stat").mode() & 0o777,
            0o700
        );
    }

    // senpi#7872: a symlink planted at the lock directory's name is refused, and nothing is written through it.
    #[cfg(unix)]
    #[test]
    fn a_symlink_planted_at_the_lock_directory_is_refused() {
        let base = tempfile::tempdir().expect("tempdir");
        let elsewhere = base.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).expect("mkdir");
        let directory = host_lock_directory(base.path(), current_uid());
        std::os::unix::fs::symlink(&elsewhere, &directory).expect("symlink");

        let refused = prepare_host_lock_directory_in(base.path()).expect_err("refused");

        assert!(refused.to_string().starts_with(HOST_LOCK_DIR_UNSAFE));
        assert!(
            std::fs::symlink_metadata(&directory)
                .expect("lstat")
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_dir(&elsewhere).expect("list").count(), 0);
    }

    // senpi#7872: whatever non-directory sits at the name - a regular file, a FIFO, a dangling symlink - is refused
    // with the same code, and nothing is written through it.
    #[cfg(unix)]
    #[test]
    #[allow(unsafe_code)]
    fn a_non_directory_planted_at_the_lock_directory_is_refused() {
        let base = tempfile::tempdir().expect("tempdir");
        let directory = host_lock_directory(base.path(), current_uid());
        std::fs::write(&directory, "planted").expect("plant file");

        let refused = prepare_host_lock_directory_in(base.path()).expect_err("refused");

        assert!(refused.to_string().starts_with(HOST_LOCK_DIR_UNSAFE));
        assert_eq!(
            std::fs::read_to_string(&directory).expect("read"),
            "planted"
        );

        let base = tempfile::tempdir().expect("tempdir");
        let directory = host_lock_directory(base.path(), current_uid());
        let c_path =
            std::ffi::CString::new(directory.as_os_str().as_encoded_bytes()).expect("c path");
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0); // SAFETY: c_path is a live CString.
        let refused = prepare_host_lock_directory_in(base.path()).expect_err("refused");
        assert!(refused.to_string().starts_with(HOST_LOCK_DIR_UNSAFE));

        let base = tempfile::tempdir().expect("tempdir");
        let directory = host_lock_directory(base.path(), current_uid());
        std::os::unix::fs::symlink(base.path().join("nowhere"), &directory).expect("symlink");
        let refused = prepare_host_lock_directory_in(base.path()).expect_err("refused");
        assert!(refused.to_string().starts_with(HOST_LOCK_DIR_UNSAFE));
        assert!(!base.path().join("nowhere").exists());
    }

    // senpi#6738/#7872: the directory is named for, and its ownership is judged against, the EFFECTIVE uid - a
    // directory created by a process whose euid differs from its ruid (sudo) is owned by the euid, and must be
    // accepted, while the ruid's own directory (a different name) is a different user's.
    #[cfg(unix)]
    #[test]
    fn the_lock_directory_follows_the_effective_uid() {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(current_uid(), rustix::process::geteuid().as_raw());
        let base = tempfile::tempdir().expect("tempdir");
        let effective = rustix::process::geteuid().as_raw();
        let real = rustix::process::getuid().as_raw();
        let created = prepare_host_lock_directory_for(base.path(), effective).expect("prepared");
        assert_eq!(created, host_lock_directory(base.path(), effective));
        let metadata = std::fs::metadata(&created).expect("stat");
        assert_eq!(metadata.uid(), effective);
        assert_eq!(metadata.mode() & 0o777, 0o700);
        if real != effective {
            // The ruid's directory is a different name, and this process (whose euid differs) would own whatever it
            // created there, so the ownership proof against the ruid refuses it.
            let refused = prepare_host_lock_directory_for(base.path(), real)
                .expect_err("a directory this process owns is not the ruid user's");
            assert!(refused.to_string().starts_with(HOST_LOCK_DIR_UNSAFE));
        }
    }

    #[tokio::test]
    async fn the_lock_is_acquired_and_released() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir
            .path()
            .join("lock-test.sock")
            .to_string_lossy()
            .into_owned();
        let mut lock = acquire_host_ensure_lock(&socket, 200, "linux")
            .await
            .expect("lock");
        lock.release().expect("release");
    }
}
