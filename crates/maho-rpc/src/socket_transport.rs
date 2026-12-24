use std::{io, path::Path};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
pub const SOCKET_SECRET_BYTES: usize = maho_socket_secret::SOCKET_SECRET_BYTES;
pub const SOCKET_SECRET_SUFFIX: &str = ".secret";
pub const SOCKET_SECRET_FILE_ENV: &str = maho_tools::env_scrub::SOCKET_SECRET_FILE_ENV;
pub const SOCKET_HANDSHAKE_TIMEOUT_MS: u64 = 2000;

/// The supervisor's bound on its engine answering a client's challenge (senpi#7055). The supervisor's loop stays
/// idle while the engine's is busy, so this fires on time and the client hears a typed `host_overloaded` before
/// its own handshake deadline, never a silent timeout.
pub const CHALLENGE_BUDGET_MS: u64 = SOCKET_HANDSHAKE_TIMEOUT_MS - 500;

/// A pre-auth deadline that judges the client's lateness, not this process's (senpi `preAuthDeadline`, omo#15004).
/// After a stall (a starved runtime on a loaded host) due timers can run before the sockets are read, so a frame the
/// client sent in time may still be unread when an ordinary timer fires. A fire later than half a window past its due
/// time therefore grants the client a fresh window instead of expiring it; an on-time fire expires as before. The
/// returned future settles when the deadline expired; dropping it cancels the deadline.
pub async fn pre_auth_deadline(window: std::time::Duration) {
    loop {
        let due = tokio::time::Instant::now() + window;
        tokio::time::sleep_until(due).await;
        if tokio::time::Instant::now().saturating_duration_since(due) <= window / 2 {
            return;
        }
    }
}
pub const WINDOWS_PIPE_PREFIX: &str = "\\\\.\\pipe\\senpi-rpc-";
/// `path.win32.normalize` for the forms this transport accepts: separators unified, `.`/`..`
/// resolved, and a drive or UNC prefix preserved.
fn normalize_win32(path: &str) -> String {
    let path = path.replace('/', "\\");
    let (prefix, rest) = if path.len() >= 2 && path.as_bytes()[1] == b':' {
        (path[..2].to_owned(), path[2..].to_owned())
    } else if path.starts_with("\\\\") {
        let trimmed = path.trim_start_matches('\\');
        let mut parts = trimmed.splitn(3, '\\');
        let server = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        (
            format!("\\\\{server}\\{share}"),
            format!("\\{}", parts.next().unwrap_or_default()),
        )
    } else {
        (String::new(), path.clone())
    };
    let mut segments: Vec<&str> = Vec::new();
    for segment in rest.split('\\') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let joined = segments.join("\\");
    if prefix.is_empty() {
        joined
    } else if joined.is_empty() {
        format!("{prefix}\\")
    } else {
        format!("{prefix}\\{joined}")
    }
}
/// The transport address a logical socket path resolves to: the path itself off Windows, a
/// secret-derived named pipe on Windows. Mirrors senpi's `resolveSocketTransportAddress`.
pub fn resolve_socket_transport_address(
    socket_path: &str,
    platform: &str,
    secret: Option<&[u8]>,
) -> Result<String, String> {
    if platform != "win32" {
        return Ok(socket_path.into());
    }
    if socket_path.to_lowercase().starts_with("\\\\.\\pipe\\") {
        return Ok(socket_path.into());
    }
    let bytes = socket_path.as_bytes();
    let drive_qualified = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    // senpi `/^\\\\[^/]/`: two backslashes and then a character that is not a slash.
    let unc = bytes.len() >= 3 && bytes.starts_with(b"\\\\") && bytes[2] != b'/';
    if !drive_qualified && !unc {
        return Err(format!(
            "Windows RPC socket path must be drive-qualified or UNC: {socket_path}"
        ));
    }
    let mut identity = normalize_win32(socket_path).to_lowercase().into_bytes();
    if let Some(secret) = secret {
        identity.extend_from_slice(secret);
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(&identity)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!(
        "{WINDOWS_PIPE_PREFIX}{}",
        digest.get(..32).unwrap_or(&digest)
    ))
}
pub fn socket_secret_path(logical_path: &str) -> Result<String, String> {
    if logical_path.to_lowercase().starts_with("\\\\.\\pipe\\") {
        return Err(format!(
            "Windows RPC named-pipe addresses need a logical filesystem path for their secret: {logical_path}"
        ));
    }
    Ok(format!("{logical_path}{SOCKET_SECRET_SUFFIX}"))
}
pub fn read_socket_secret(path: &Path) -> io::Result<[u8; SOCKET_SECRET_BYTES]> {
    std::fs::read(path)?.try_into().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid RPC socket secret: {}", path.display()),
        )
    })
}
/// senpi `createSocketSecret`: creates the secret unless one is already there. A valid regular file already at the
/// path, or one published by a concurrent creator, is returned unchanged; an invalid one or a symlink is refused, never
/// replaced or written through (`maho-socket-secret`, sisyphuslabs/omo-desktop-app#4199 design 4.3).
pub fn create_socket_secret(path: &Path) -> io::Result<[u8; SOCKET_SECRET_BYTES]> {
    maho_socket_secret::create_socket_secret(path)
}
/// senpi `ensureSocketSecret`: a valid secret is reused as it is, and anything else is provisioned under the
/// per-secret lock (design 4.2 and 4.4), so two contenders never both repair one entry and a symlink or another
/// non-regular entry is refused instead of followed.
pub async fn ensure_socket_secret(path: &Path) -> io::Result<[u8; SOCKET_SECRET_BYTES]> {
    // The first read is only a hint: a contender may publish or repair before the lock is held.
    if let Some(secret) = maho_socket_secret::read_valid_socket_secret(path)? {
        return Ok(secret);
    }
    maho_socket_secret::prepare_socket_secret_parent(path)?;
    let lock_path = maho_socket_secret::socket_secret_lock_path(path)?;
    let mut lock = crate::ownership_safe_lock::acquire_ownership_safe_lock(
        &lock_path,
        crate::ownership_safe_lock::LockRetries::default(),
    )
    .await
    .map_err(|error| io::Error::other(error.to_string()))?;
    let provisioned = maho_socket_secret::provision_socket_secret_locked(path);
    let released = lock
        .release()
        .map_err(|error| io::Error::other(error.to_string()));
    let secret = provisioned?;
    released?;
    Ok(secret)
}
pub async fn authenticate_socket(
    socket: &mut (impl AsyncRead + Unpin),
    secret: &[u8],
) -> io::Result<()> {
    let mut received = vec![0; secret.len()];
    tokio::select! {
        read = socket.read_exact(&mut received) => { read?; }
        () = pre_auth_deadline(std::time::Duration::from_millis(SOCKET_HANDSHAKE_TIMEOUT_MS)) => {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "RPC socket handshake timed out"));
        }
    }
    if bool::from(received.ct_eq(secret)) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "RPC socket authentication failed",
        ))
    }
}
pub async fn send_socket_handshake(
    socket: &mut (impl AsyncWrite + Unpin),
    secret: &[u8],
) -> io::Result<()> {
    socket.write_all(secret).await
}
#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: std::time::Duration =
        std::time::Duration::from_millis(SOCKET_HANDSHAKE_TIMEOUT_MS);
    /// The host's loop was starved this long: the clock moved on while no timer ran.
    const STALL: std::time::Duration =
        std::time::Duration::from_millis(5 * SOCKET_HANDSHAKE_TIMEOUT_MS);
    const PAST: std::time::Duration = std::time::Duration::from_millis(1);

    /// senpi#7717 rpc-preauth-deadline-starved.test.ts: a deadline that fires on time expires; one that fires a stall
    /// late grants a fresh window, and expires once that window passes on time.
    #[tokio::test]
    async fn a_late_fire_grants_a_fresh_window_and_an_on_time_fire_expires() {
        tokio::time::pause();
        let mut on_time = Box::pin(pre_auth_deadline(WINDOW));
        assert!(futures::poll!(&mut on_time).is_pending());
        // The timer rounds a deadline up to the next millisecond, so on time means within `PAST` of the window.
        tokio::time::advance(WINDOW + PAST).await;
        assert!(futures::poll!(&mut on_time).is_ready());

        let mut starved = Box::pin(pre_auth_deadline(WINDOW));
        assert!(futures::poll!(&mut starved).is_pending());
        tokio::time::advance(STALL + WINDOW + PAST).await;
        assert!(futures::poll!(&mut starved).is_pending());
        tokio::time::advance(WINDOW + PAST).await;
        assert!(futures::poll!(&mut starved).is_ready());
    }

    /// senpi#7717 "socket secret: a secret that arrived during the stall authenticates the connection".
    #[tokio::test]
    async fn a_secret_that_arrived_during_a_stall_authenticates() {
        tokio::time::pause();
        let (mut client, mut server) = tokio::io::duplex(64);
        let secret = [7u8; 32];
        let mut authenticated =
            Box::pin(async move { authenticate_socket(&mut server, &secret).await });
        assert!(futures::poll!(&mut authenticated).is_pending());
        client.write_all(&secret).await.unwrap();
        tokio::time::advance(STALL + WINDOW + PAST).await;
        let futures::task::Poll::Ready(result) = futures::poll!(&mut authenticated) else {
            panic!("the secret that arrived in time is read");
        };
        result.unwrap();
    }

    /// senpi#7717 "socket secret: a client still silent a full window after the stall is disconnected".
    #[tokio::test]
    async fn a_client_still_silent_a_window_after_the_stall_times_out() {
        tokio::time::pause();
        let (_client, mut server) = tokio::io::duplex(64);
        let mut authenticated =
            Box::pin(async move { authenticate_socket(&mut server, &[7u8; 32]).await });
        assert!(futures::poll!(&mut authenticated).is_pending());
        tokio::time::advance(STALL + WINDOW + PAST).await;
        assert!(futures::poll!(&mut authenticated).is_pending());
        tokio::time::advance(WINDOW + PAST).await;
        let futures::task::Poll::Ready(result) = futures::poll!(&mut authenticated) else {
            panic!("the deadline expired");
        };
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
    /// senpi's UNC form needs a character after the two backslashes, and that character is not a slash.
    #[test]
    fn a_bare_or_slashed_unc_prefix_is_refused() {
        assert!(resolve_socket_transport_address("\\\\", "win32", None).is_err());
        assert!(resolve_socket_transport_address("\\\\/x", "win32", None).is_err());
        assert!(resolve_socket_transport_address("\\\\server\\share\\s", "win32", None).is_ok());
    }
    #[test]
    fn transport_address_passes_through_off_windows_and_validates_win32_paths() {
        assert_eq!(
            resolve_socket_transport_address("/tmp/rpc.sock", "linux", None).unwrap(),
            "/tmp/rpc.sock"
        );
        assert_eq!(
            resolve_socket_transport_address("\\\\.\\pipe\\senpi-rpc-abc", "win32", None).unwrap(),
            "\\\\.\\pipe\\senpi-rpc-abc"
        );
        assert!(resolve_socket_transport_address("relative\\socket", "win32", None).is_err());
        let name =
            resolve_socket_transport_address("C:/Agent Dir/rpc.sock", "win32", Some(&[7; 32]))
                .unwrap();
        assert!(name.starts_with(WINDOWS_PIPE_PREFIX));
        assert_eq!(name.len(), WINDOWS_PIPE_PREFIX.len() + 32);
        let same = resolve_socket_transport_address(
            "C:\\Agent Dir\\.\\..\\Agent Dir\\rpc.sock",
            "win32",
            Some(&[7; 32]),
        )
        .unwrap();
        assert_eq!(name, same);
        assert_ne!(
            name,
            resolve_socket_transport_address("C:/Agent Dir/rpc.sock", "win32", Some(&[8; 32]))
                .unwrap()
        );
    }
    #[test]
    fn win32_pipe_name_is_the_sha256_of_the_normalized_lowercase_path_and_aliases_collapse() {
        use sha2::{Digest, Sha256};
        let logical = "C:\\Users\\demo\\.omo\\rpc\\rpc.sock";
        let expected: String = Sha256::digest(logical.to_lowercase().as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            resolve_socket_transport_address(logical, "win32", None).unwrap(),
            format!("{WINDOWS_PIPE_PREFIX}{}", &expected[..32])
        );
        assert_eq!(
            resolve_socket_transport_address("C:/Users/demo/rpc.sock", "win32", None).unwrap(),
            resolve_socket_transport_address("c:\\users\\demo\\rpc.sock", "win32", None).unwrap()
        );
        assert_eq!(
            resolve_socket_transport_address(logical, "win32", None).unwrap(),
            resolve_socket_transport_address(logical, "win32", None).unwrap()
        );
    }
    #[test]
    fn win32_rejects_relative_and_root_relative_paths_and_accepts_drive_and_unc() {
        for bad in ["rpc.sock", "\\foo", "/foo"] {
            assert!(
                resolve_socket_transport_address(bad, "win32", None)
                    .unwrap_err()
                    .contains("drive-qualified or UNC"),
                "{bad}"
            );
        }
        for good in ["C:\\foo", "\\\\server\\share\\foo"] {
            assert!(
                resolve_socket_transport_address(good, "win32", None)
                    .unwrap()
                    .starts_with(WINDOWS_PIPE_PREFIX),
                "{good}"
            );
        }
        assert_eq!(
            resolve_socket_transport_address("/tmp/senpi/rpc.sock", "linux", None).unwrap(),
            "/tmp/senpi/rpc.sock"
        );
        assert_eq!(
            resolve_socket_transport_address("\0senpi-rpc", "linux", None).unwrap(),
            "\0senpi-rpc"
        );
    }
    #[test]
    fn different_secrets_derive_different_pipes_for_one_logical_path() {
        let path = "C:\\Users\\demo\\rpc.sock";
        assert_ne!(
            resolve_socket_transport_address(path, "win32", Some(&[1; 32])).unwrap(),
            resolve_socket_transport_address(path, "win32", Some(&[2; 32])).unwrap()
        );
    }
    #[test]
    fn a_pipe_address_has_no_secret_file_and_a_logical_path_does() {
        assert!(socket_secret_path("\\\\.\\pipe\\existing").is_err());
        assert_eq!(
            socket_secret_path("/tmp/rpc.sock").unwrap(),
            "/tmp/rpc.sock.secret"
        );
    }
    #[test]
    fn a_created_secret_round_trips_through_the_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rpc.sock.secret");
        let secret = create_socket_secret(&path).unwrap();
        assert_eq!(read_socket_secret(&path).unwrap(), secret);
    }
    #[tokio::test]
    async fn existing_secret_is_reused_and_bad_length_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rpc.secret");
        let secret = ensure_socket_secret(&path).await.unwrap();
        assert_eq!(ensure_socket_secret(&path).await.unwrap(), secret);
        std::fs::write(&path, [0]).unwrap();
        assert_eq!(ensure_socket_secret(&path).await.unwrap().len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    #[tokio::test]
    async fn handshake_leaves_protocol_bytes_unconsumed() {
        let (mut client, mut server) = tokio::io::duplex(64);
        let secret = [7; 32];
        send_socket_handshake(&mut client, &secret).await.unwrap();
        client.write_all(b"{}\n").await.unwrap();
        authenticate_socket(&mut server, &secret).await.unwrap();
        let mut line = [0; 3];
        server.read_exact(&mut line).await.unwrap();
        assert_eq!(&line, b"{}\n");
    }
    #[tokio::test]
    async fn wrong_secret_is_rejected() {
        let (mut client, mut server) = tokio::io::duplex(64);
        send_socket_handshake(&mut client, &[1; 32]).await.unwrap();
        assert_eq!(
            authenticate_socket(&mut server, &[2; 32])
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
