//! Port of senpi packages/coding-agent/src/modes/interactive/session-control-registry.ts (v2026.10.27-2).
//!
//! Where a terminal's control socket lives and how it appears in the one endpoint registry
//! (`<agentDir>/rpc-host-daemon/<16hex>/`, kind `tui`).
//!
//! Registration runs under the endpoint's ensure lock (the lock `host gc` takes) and writes the
//! generation record BEFORE `endpoint.json`: a reader that can see the endpoint can always see a
//! live generation behind it, so the endpoint is never judged `dead` while it is being registered.
//! The directory is named by a socket built from a fresh instance id, so it never holds an earlier
//! generation. A TUI endpoint has nothing to reattach to, so a clean exit removes its whole directory.
//! The same locked step writes the session record (`tui-session.json`, senpi#2680).
use maho_rpc::host_daemon_paths::{
    HostDaemonPaths, create_daemon_directories_as, create_host_daemon_paths,
};
use maho_rpc::host_endpoints::EndpointKind;
use maho_rpc::socket_ownership::MAX_SOCKET_PATH_BYTES;
use maho_rpc::socket_transport::socket_secret_path;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[cfg(unix)]
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
/// FreeBSD `EMLINK` (63) for a symlinked final component; Linux reports `ELOOP`.
#[cfg(unix)]
const BSD_EMLINK: i32 = 63;
const REGISTRY_LOCK_WAIT_MS: u64 = 5_000;
/// senpi `process.platform` for the lock address.
const PLATFORM: &str = if cfg!(windows) { "win32" } else { "linux" };

/// `<agentDir>/rpc/tui/t-<16hex>.sock`, or - when the agent directory is too deep for `sun_path` -
/// the same name directly in `<tmpdir>/senpi-rpc-<sha256(agentDir)[:8]>/`, or in
/// `/tmp/senpi-rpc-<8hex>/` when even that is too long. The directory holds only TUI sockets and
/// their secrets, so it has no `tui/` level: every byte it saves keeps the socket inside an owned
/// temp root a little longer (senpi#3758). The fallback root is predictable, so it is used only
/// when it is a real directory owned by this user with no group or other access; anything else
/// fails the registration instead of binding into it. The trust decision never follows a symlink:
/// the final component is opened with O_NOFOLLOW and judged by fstat on that descriptor, and its
/// mode is never changed through the path, so a name another local user planted in a shared temp
/// directory is refused (senpi row 57). On win32 the path is only the logical address (the
/// listener binds a named pipe hashed from it), so it never moves (senpi#4267).
pub fn resolve_tui_socket(agent_dir: &str, instance_id: &str) -> Result<String, String> {
    resolve_tui_socket_in(agent_dir, instance_id, &std::env::temp_dir())
}

fn resolve_tui_socket_in(
    agent_dir: &str,
    instance_id: &str,
    temp_root: &Path,
) -> Result<String, String> {
    let name = maho_rpc::tui_socket::tui_socket_name(instance_id);
    let primary = Path::new(agent_dir).join("rpc").join("tui").join(&name);
    let primary_text = primary.to_string_lossy().into_owned();
    if cfg!(windows) || primary_text.len() <= MAX_SOCKET_PATH_BYTES {
        if let Some(parent) = primary.parent() {
            make_private_directory(parent)?;
        }
        return Ok(primary_text);
    }
    let digest = Sha256::digest(agent_dir.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let fallback_name = format!("senpi-rpc-{}", digest.get(..8).unwrap_or(&digest));
    let scoped_root = temp_root.join(&fallback_name);
    // Test launchers supply a short owned TMPDIR. A normal user's long macOS temp path still needs
    // the original short system fallback to fit sun_path. The byte length must be judged on the
    // resolved root: a scoped root under a symlinked temp dir (macOS /var -> /private/var) spells
    // longer once resolved, and binding the unresolved spelling would refuse a private root whose
    // resolved path does not fit.
    let root = if std::fs::canonicalize(&scoped_root)
        .unwrap_or_else(|_| scoped_root.clone())
        .join(&name)
        .to_string_lossy()
        .len()
        <= MAX_SOCKET_PATH_BYTES
    {
        scoped_root
    } else {
        PathBuf::from("/tmp").join(&fallback_name)
    };
    ensure_owned_fallback_root(&root)?;
    let fallback = root.join(&name).to_string_lossy().into_owned();
    if fallback.len() > MAX_SOCKET_PATH_BYTES {
        return Err(format!(
            "socket path {fallback} exceeds {MAX_SOCKET_PATH_BYTES} bytes"
        ));
    }
    Ok(fallback)
}

fn make_private_directory(directory: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(PRIVATE_DIRECTORY_MODE)
            .create(directory)
            .map_err(|error| error.to_string())?;
        std::fs::set_permissions(
            directory,
            std::fs::Permissions::from_mode(PRIVATE_DIRECTORY_MODE),
        )
        .map_err(|error| error.to_string())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(directory).map_err(|error| error.to_string())
    }
}

fn ensure_owned_fallback_root(directory: &Path) -> Result<(), String> {
    let unsafe_root = || {
        format!(
            "alt_root_unsafe: {} is not a private directory of this user",
            directory.display()
        )
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
        if let Err(error) = std::fs::DirBuilder::new()
            .mode(PRIVATE_DIRECTORY_MODE)
            .create(directory)
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error.to_string());
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(directory)
            .map_err(|error| match error.raw_os_error() {
                Some(code)
                    if code == libc::ELOOP || code == BSD_EMLINK || code == libc::ENOTDIR =>
                {
                    unsafe_root()
                }
                _ => error.to_string(),
            })?;
        let stat = file.metadata().map_err(|error| error.to_string())?;
        let owned_by_us = stat.uid() == rustix::process::getuid().as_raw();
        if !stat.is_dir() || !owned_by_us || stat.mode() & 0o077 != 0 {
            return Err(unsafe_root());
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
        // Without O_NOFOLLOW, at least refuse a symlinked final component (gate LOW-c).
        let link = std::fs::symlink_metadata(directory).map_err(|error| error.to_string())?;
        if link.file_type().is_symlink() {
            return Err(unsafe_root());
        }
        let stat = std::fs::metadata(directory).map_err(|error| error.to_string())?;
        if !stat.is_dir() {
            return Err(unsafe_root());
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct TuiRegistryEntry {
    pub paths: HostDaemonPaths,
    pub socket: String,
}

pub async fn register_tui_endpoint(
    agent_dir: &str,
    socket: &str,
    instance_id: &str,
    session: Option<&maho_rpc::host_tui_session_record::TuiEndpointSession>,
) -> Result<TuiRegistryEntry, String> {
    let paths = create_host_daemon_paths(socket, Path::new(agent_dir));
    let mut lock = maho_rpc::host_ensure_lock::acquire_host_ensure_lock(
        socket,
        REGISTRY_LOCK_WAIT_MS,
        PLATFORM,
    )
    .await
    .map_err(|error| error.to_string())?;
    let written = (|| {
        maho_rpc::host_daemon_registration::write_host_registration(
            &paths,
            &maho_rpc::host_daemon_registration::HostRegistration {
                pid: std::process::id(),
                process_start_time: maho_rpc::host_daemon_registration::this_process_start_time(),
                socket: socket.to_owned(),
                instance_id: instance_id.to_owned(),
                generation: 0.0,
                launch_profile_id: "tui".into(),
                build: Some(maho_rpc::host_daemon_registration::RegisteredBuild::this_engine()),
            },
        )
        .map_err(|error| error.to_string())?;
        create_daemon_directories_as(&paths, Some(EndpointKind::Tui))
            .map_err(|error| error.to_string())?;
        // The same locked step records the session the terminal holds: after an unclean exit it is the only thing
        // that names it, read by `host status --all` under a pid + processStartTime guard (senpi#2680).
        match session {
            Some(session) => maho_rpc::host_tui_session_record::write_tui_session_record(
                &paths,
                session,
                std::process::id(),
                maho_rpc::host_daemon_registration::this_process_start_time().as_deref(),
            )
            .map_err(|error| error.to_string()),
            None => Ok(()),
        }
    })();
    let released = lock.release().map_err(|error| error.to_string());
    written?;
    released?;
    Ok(TuiRegistryEntry {
        paths,
        socket: socket.to_owned(),
    })
}

pub async fn unregister_tui_endpoint(entry: &TuiRegistryEntry) {
    let lock = maho_rpc::host_ensure_lock::acquire_host_ensure_lock(
        &entry.socket,
        REGISTRY_LOCK_WAIT_MS,
        PLATFORM,
    )
    .await
    .ok();
    unregister_tui_endpoint_sync(entry);
    if let Some(mut lock) = lock {
        drop(lock.release());
    }
}

pub fn unregister_tui_endpoint_sync(entry: &TuiRegistryEntry) {
    remove_file_if_present(Path::new(&entry.socket));
    if let Ok(secret) = socket_secret_path(&entry.socket) {
        remove_file_if_present(Path::new(&secret));
    }
    drop(std::fs::remove_dir_all(&entry.paths.dir));
}

fn remove_file_if_present(path: &Path) {
    drop(std::fs::remove_file(path));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// senpi#2680 "writes the session record when a terminal registers its endpoint": the record names the session
    /// the terminal holds, under its own pid and process start.
    #[tokio::test]
    async fn registration_writes_the_session_record_under_this_process() {
        let directory = tempfile::tempdir_in("/tmp").expect("directory");
        let agent_dir = directory.path().to_string_lossy().into_owned();
        let socket = resolve_tui_socket(&agent_dir, "record").expect("socket");
        let session = maho_rpc::host_tui_session_record::TuiEndpointSession {
            id: "s-live".into(),
            path: Some("/sessions/s-live.jsonl".into()),
            name: None,
            cwd: Some(agent_dir.clone()),
        };
        let entry = register_tui_endpoint(&agent_dir, &socket, "record", Some(&session))
            .await
            .expect("registered");
        let record = maho_rpc::host_tui_session_record::read_tui_session_record(&entry.paths)
            .expect("record written");
        assert_eq!(record.session, session);
        assert_eq!(record.pid, std::process::id());
        assert_eq!(
            record.process_start_time,
            maho_rpc::host_daemon_registration::this_process_start_time()
        );
        unregister_tui_endpoint(&entry).await;
        assert!(!entry.paths.tui_session_file.exists());
    }

    #[test]
    fn a_short_agent_dir_keeps_the_socket_under_rpc_tui_with_a_private_directory() {
        let directory = tempfile::tempdir_in("/tmp").expect("directory");
        let agent_dir = directory.path().to_string_lossy().into_owned();
        let socket = resolve_tui_socket(&agent_dir, "instance").expect("socket");
        let expected = Path::new(&agent_dir)
            .join("rpc")
            .join("tui")
            .join(maho_rpc::tui_socket::tui_socket_name("instance"));
        assert_eq!(socket, expected.to_string_lossy());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(expected.parent().expect("parent"))
                .expect("stat")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_long_tmpdir_fallback_stays_in_the_owned_root_without_the_tui_level() {
        // Remaining LOW: resolve-level fallback root (senpi ffefe42a5c/edca995d07).
        // Drive the resolve path itself with a short owned temp root (injected seam);
        // the socket must land directly in senpi-rpc-<8hex>/ with no tui/ segment.
        let base = tempfile::tempdir_in("/tmp").expect("base");
        let root = base.path().join("r");
        std::fs::create_dir(&root).expect("root");
        let agent_dir = root.join("deep-".repeat(40)).to_string_lossy().into_owned();
        let socket = resolve_tui_socket_in(&agent_dir, "instance", &root).expect("resolve");
        let expected_root = fallback_root_for(&root, &agent_dir);
        assert!(
            socket.starts_with(&format!("{}/", expected_root.to_string_lossy())),
            "socket under owned root: {socket} root={expected_root:?}"
        );
        assert!(
            !socket.contains("/tui/"),
            "no tui/ level in fallback socket: {socket}"
        );
        let name = maho_rpc::tui_socket::tui_socket_name("instance");
        assert!(socket.ends_with(&name), "socket name preserved: {socket}");
    }

    #[cfg(unix)]
    fn fallback_root_for(root: &Path, agent_dir: &str) -> std::path::PathBuf {
        let digest = Sha256::digest(agent_dir.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        root.join(format!("senpi-rpc-{}", digest.get(..8).unwrap_or(&digest)))
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_fallback_root_is_refused_and_its_target_mode_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir_in("/tmp").expect("base");
        let root = base.path().join("r");
        std::fs::create_dir(&root).expect("root");
        let agent_dir = root.join("deep-".repeat(40)).to_string_lossy().into_owned();
        let target = base.path().join("target");
        std::fs::create_dir(&target).expect("target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let fallback = fallback_root_for(&root, &agent_dir);
        std::os::unix::fs::symlink(&target, &fallback).expect("symlink");
        let error = ensure_owned_fallback_root(&fallback).expect_err("planted symlink must refuse");
        assert!(error.contains("alt_root_unsafe"), "{error}");
        let mode = std::fs::metadata(&target)
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[cfg(unix)]
    #[test]
    fn a_world_accessible_fallback_root_is_refused_and_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir_in("/tmp").expect("base");
        let root = base.path().join("r");
        std::fs::create_dir(&root).expect("root");
        let agent_dir = root.join("deep-".repeat(40)).to_string_lossy().into_owned();
        let shared = fallback_root_for(&root, &agent_dir);
        std::fs::create_dir(&shared).expect("shared");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        let error = ensure_owned_fallback_root(&shared).expect_err("shared root must refuse");
        assert!(error.contains("alt_root_unsafe"), "{error}");
        let mode = std::fs::metadata(&shared)
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o777);
    }
}
