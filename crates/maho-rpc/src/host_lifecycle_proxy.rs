//! The supervisor's PUBLIC socket proxy (senpi `host-lifecycle-proxy.ts`): every client reaches the host through it.
//! The proxy is sealed-hop aware (senpi#3795): the internal side is connected with the supervisor's memory-only key,
//! and a POSIX public connection is filtered by its `RpcPublicEndpoint` before admission. Draining peers can still
//! probe and receive typed open refusals without a child hop.
#[cfg(unix)]
use crate::host_admission::{HopFailure, HostAdmission};
#[cfg(unix)]
use crate::host_client_occupancy::{ClientSeat, PublicClients};
#[cfg(unix)]
use crate::internal_channel::{InternalChannelError, connect_internal_connection};
#[cfg(unix)]
use crate::rpc_public_key::RpcPublicEndpoint;
#[cfg(unix)]
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};

/// Either side of a hop once admitted: a sealed record stream, a filtered public view, or a raw socket.
pub trait HopStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> HopStream for T {}
pub type BoxedHop = Box<dyn HopStream>;

/// One sealed readiness probe: the internal handshake and the ready reply together, on one monotonic timer
/// (senpi#3816 review). A child that accepts the hop and stays silent that long is not a working host.
pub const INTERNAL_READINESS_PROBE_MS: u64 = 10_000;

const ACCEPT_RETRY_MIN: std::time::Duration = std::time::Duration::from_millis(50);
const ACCEPT_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(1);
/// Failures in a row that blame the listener itself, after which it is given up.
const BROKEN_LISTENER_FAILURES: u32 = 5;

/// What a listener does after a failed accept. A process out of descriptors or a client that gave up costs that one
/// connection, never the host, so the next try only waits a little longer each time. The wait survives a `select!` that
/// drops the accept.
#[derive(Default)]
pub(crate) struct AcceptRetry {
    wait: std::time::Duration,
    until: Option<tokio::time::Instant>,
    broken: u32,
}

impl AcceptRetry {
    /// Settles when the listener may accept again.
    pub(crate) async fn ready(&self) {
        if let Some(until) = self.until {
            tokio::time::sleep_until(until).await;
        }
    }

    /// The accepted connection, or `None` after a failure worth another try; an error ends the listener.
    pub(crate) fn settle<T>(&mut self, accepted: std::io::Result<T>) -> std::io::Result<Option<T>> {
        let error = match accepted {
            Ok(connection) => {
                *self = Self::default();
                return Ok(Some(connection));
            }
            Err(error) => error,
        };
        self.broken = if listener_is_broken(&error) {
            self.broken + 1
        } else {
            0
        };
        if self.broken >= BROKEN_LISTENER_FAILURES {
            return Err(error);
        }
        crate::host_supervisor_log::write_stderr_line(&format!(
            "senpi rpc socket listener: accept failed, trying again: {error}"
        ));
        self.wait = (self.wait * 2).clamp(ACCEPT_RETRY_MIN, ACCEPT_RETRY_MAX);
        self.until = Some(tokio::time::Instant::now() + self.wait);
        Ok(None)
    }
}

/// Whether an accept failed because its descriptor or handle is no listener (any more).
fn listener_is_broken(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    let codes = [libc::EBADF, libc::EINVAL, libc::ENOTSOCK];
    // ERROR_INVALID_HANDLE
    #[cfg(not(unix))]
    let codes = [6];
    error
        .raw_os_error()
        .is_some_and(|code| codes.contains(&code))
}

#[cfg(unix)]
#[derive(Clone)]
pub struct PublicProxyOptions {
    pub internal_socket: std::path::PathBuf,
    pub internal_key: Option<[u8; 32]>,
    pub public_endpoint: Option<Arc<RpcPublicEndpoint>>,
    pub require_token: bool,
    /// Shared authority for stopping, protocol replies and new-session admission.
    pub admission: Arc<HostAdmission>,
    /// Keep one already-authenticated engine hop ready for the next public client (senpi#7055, opted in by the
    /// supervisor).
    pub spare_hop: bool,
}

/// senpi `HopFailure` from a failed internal handshake (senpi#7168): a `host_busy` answer keeps its `retry_after_ms` so
/// the public client is told to retry instead of that the host is gone.
#[cfg(unix)]
fn hop_failure(error: InternalChannelError) -> HopFailure {
    HopFailure {
        detail: error.0.to_owned(),
        retry_after_ms: error.retry_after_ms(),
    }
}

/// Opens the internal side of one public client: `None` while stopping, the sealed stream when a key is set.
#[cfg(unix)]
async fn open_internal(options: &PublicProxyOptions) -> Result<Option<BoxedHop>, HopFailure> {
    if options.admission.stopping() {
        return Ok(None);
    }
    let internal = tokio::net::UnixStream::connect(&options.internal_socket)
        .await
        .map_err(|error| HopFailure {
            detail: error.to_string(),
            retry_after_ms: None,
        })?;
    Ok(Some(match options.internal_key {
        // The proxy forwarding a public connection passes no deadline: a host whose loop stalls still serves the
        // connections made meanwhile.
        Some(key) => Box::new(
            connect_internal_connection(internal, &key, None)
                .await
                .map_err(hop_failure)?,
        ) as BoxedHop,
        None => Box::new(internal) as BoxedHop,
    }))
}

/// Opens one engine hop through the same internal handshake a client hop uses (the spare's opener).
#[cfg(unix)]
async fn open_sealed_hop(options: &PublicProxyOptions) -> std::io::Result<BoxedHop> {
    let internal = tokio::net::UnixStream::connect(&options.internal_socket).await?;
    let key = options
        .internal_key
        .expect("a spare exists only with an internal key");
    Ok(Box::new(
        connect_internal_connection(internal, &key, None)
            .await
            .map_err(|error| std::io::Error::other(error.0))?,
    ) as BoxedHop)
}

/// One accepted public client (senpi `createPublicProxy`'s connection handler).
#[cfg(unix)]
pub async fn proxy_public_client_with_spare(
    client: tokio::net::UnixStream,
    seat: ClientSeat,
    options: PublicProxyOptions,
    spare: Option<Arc<crate::host_spare_hop::SpareHop>>,
) -> std::io::Result<()> {
    // A ready spare is already authenticated: the challenge costs one engine turn, not three (senpi#7055).
    let spare_hop = match spare {
        Some(spare) if !options.admission.stopping() => spare.take().await,
        _ => None,
    };
    let hop = match spare_hop {
        Some(hop) => Ok(Some(hop)),
        None => open_internal(&options).await,
    };
    let client: BoxedHop = match &options.public_endpoint {
        // The supervisor gives every public filter the challenge budget (senpi#7055): a challenge the engine
        // has not answered within 1.5 s is refused typed, never left to the client's silent timeout.
        Some(endpoint) => Box::new(crate::rpc_public_auth::public_rpc_stream_with_budget(
            client,
            endpoint.clone(),
            options.require_token,
            Some(crate::socket_transport::CHALLENGE_BUDGET_MS),
        )),
        None => Box::new(client),
    };
    match hop {
        Ok(hop) => {
            if hop.is_some()
                && let Some(refused) = options.admission.hop_succeeded()
            {
                crate::host_supervisor_log::supervisor_log(&format!(
                    "connections to the host succeed again after {refused} failed"
                ));
            }
            // Classified by the released frames, never by bytes the public filter refused.
            crate::host_admission_proxy::proxy_with_admission(
                seat.observe(client),
                hop,
                options.admission.clone(),
            )
            .await;
        }
        // The client never reached the host: say why, on stderr once per outage and to the client on every request,
        // instead of a bare reset (senpi#7388). A host that answered `host_busy` is alive: its clients are told to
        // retry, not that it is gone (senpi#7168).
        Err(failure) => {
            // Such a client can never reach the host, so nothing it sends is occupancy (senpi#7425).
            drop(seat);
            let answer = if failure.retry_after_ms.is_some() {
                "host_busy"
            } else {
                "host_unavailable"
            };
            if options.admission.hop_failed() {
                crate::host_supervisor_log::supervisor_log(&format!(
                    "connection to the host failed: {}; refusing clients with {answer} until it succeeds again",
                    failure.detail
                ));
            }
            crate::host_admission_proxy::proxy_with_hop_failure(
                client,
                options.admission.clone(),
                failure,
            )
            .await;
        }
    }
    Ok(())
}

/// Disposes the spare hop when the proxy loop ends, on every path.
#[cfg(unix)]
struct DisposeSpareOnDrop(Option<Arc<crate::host_spare_hop::SpareHop>>);

#[cfg(unix)]
impl Drop for DisposeSpareOnDrop {
    fn drop(&mut self) {
        if let Some(spare) = &self.0 {
            spare.dispose();
        }
    }
}

/// senpi `createPublicProxy` + its listener: accepts until draining, then waits for the clients it holds.
#[cfg(unix)]
pub async fn run_public_proxy(
    listener: tokio::net::UnixListener,
    options: PublicProxyOptions,
    mut draining: tokio::sync::watch::Receiver<bool>,
    public_clients: Arc<PublicClients>,
) -> std::io::Result<()> {
    // The supervisor keeps one spare authenticated engine hop for the next public client (senpi#7055).
    let spare = (options.spare_hop && options.internal_key.is_some()).then(|| {
        let opener_options = options.clone();
        crate::host_spare_hop::SpareHop::new(move || {
            let opener_options = opener_options.clone();
            Box::pin(async move { open_sealed_hop(&opener_options).await })
        })
    });
    // The spare goes with this loop however it ends (an accept error returns early).
    let _spare_guard = DisposeSpareOnDrop(spare.clone());
    let mut clients = tokio::task::JoinSet::new();
    let address = listener
        .local_addr()
        .ok()
        .and_then(|address| address.as_pathname().map(|path| path.display().to_string()))
        .unwrap_or_default();
    let mut retry = AcceptRetry::default();
    loop {
        if *draining.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = draining.changed() => { if changed.is_err() || *draining.borrow() { break; } },
            result = clients.join_next(), if !clients.is_empty() => { let _ = result; },
            accepted = async { retry.ready().await; listener.accept().await } => {
                // The listener ends with this loop: one given up outside a drain is a listener lost (senpi#7354).
                let accepted = retry.settle(accepted).inspect_err(|error| {
                    crate::host_listener_log::log_listener_loss(&address, Some(error), *draining.borrow());
                })?;
                let Some((client, _)) = accepted else { continue };
                if *draining.borrow() { break; }
                clients.spawn(proxy_public_client_with_spare(
                    client,
                    public_clients.admit(),
                    options.clone(),
                    spare.clone(),
                ));
            }
        }
    }
    if let Some(spare) = &spare {
        spare.dispose();
    }
    drop(listener);
    while clients.join_next().await.is_some() {}
    Ok(())
}

/// A live server answers on `socket_path`, so no second one starts there: `evidence` says how that was seen.
#[cfg(any(unix, windows))]
pub(crate) fn address_in_use(socket_path: &str, evidence: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        format!(
            "{socket_path}: address already in use by a live server ({evidence}). Listen on another address, or end that server first; a shared host ends with `{} host stop --socket \"{socket_path}\"`.",
            maho_core::config::app_command()
        ),
    )
}

/// A path that holds something other than a socket: no server is there, so none is to be stopped.
#[cfg(unix)]
fn not_a_socket(socket_path: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        format!(
            "{socket_path}: the entry is not a socket, so it is left alone. Listen on another address, or remove it first."
        ),
    )
}

/// senpi `prepareSocketPath`: makes `socket_path` bindable without ever removing a live listener's entry. A path the
/// kernel would truncate is refused; a dead socket entry is unlinked only while it is still the entry probed dead.
#[cfg(unix)]
pub async fn prepare_socket_path(socket_path: &str) -> std::io::Result<()> {
    prepare_socket_path_with(
        socket_path,
        async |socket: &str| {
            crate::socket_ownership::socket_entry_listener_state(
                socket,
                std::env::consts::OS,
                crate::socket_ownership::lsof_socket_holders,
            )
            .await
        },
        async || {},
    )
    .await
}

/// [`prepare_socket_path`] with its test seams (senpi `PrepareSocketPathHooks`): `listener_state` replaces the
/// listener probe; `after_stale_probe` runs after the entry was probed dead and before it is unlinked.
#[cfg(unix)]
pub async fn prepare_socket_path_with(
    socket_path: &str,
    listener_state: impl AsyncFnOnce(&str) -> crate::socket_ownership::ListenerState,
    after_stale_probe: impl AsyncFnOnce(),
) -> std::io::Result<()> {
    use crate::socket_ownership::{ListenerVerdict, MAX_SOCKET_PATH_BYTES};
    if socket_path.starts_with('\0') {
        return Ok(());
    }
    // A path the kernel would truncate binds a DIFFERENT endpoint than the one every client was told about.
    if socket_path.len() > MAX_SOCKET_PATH_BYTES {
        return Err(std::io::Error::other(format!(
            "{socket_path}: socket path is {} bytes, over the {MAX_SOCKET_PATH_BYTES}-byte limit.",
            socket_path.len()
        )));
    }
    if let Some(parent) = std::path::Path::new(socket_path).parent() {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    use std::os::unix::fs::FileTypeExt;
    // Held before anything is read, so that every look and the removal mean the one entry. Whether it could be held
    // matters only for a removal.
    let pinned = crate::pinned_entry::PinnedEntry::new(std::path::Path::new(socket_path));
    let kind = match &pinned {
        Ok(Some(entry)) => entry.metadata(),
        Ok(None) => return Ok(()),
        Err(_) => std::fs::symlink_metadata(socket_path),
    };
    // Linux refuses a connect to a regular file too; never remove what is not a socket. A symlink is not one either:
    // a socket bound at its target would be the one removed.
    match kind {
        Ok(entry) if entry.file_type().is_socket() => {}
        Ok(_) => return Err(not_a_socket(socket_path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    let state = listener_state(socket_path).await;
    match state.verdict {
        ListenerVerdict::Gone => return Ok(()),
        ListenerVerdict::Live => return Err(address_in_use(socket_path, &state.evidence)),
        ListenerVerdict::Dead => {}
    }
    after_stale_probe().await;
    let Some(pinned) = pinned? else {
        // One bound after the pin was refused was not probed.
        return Err(address_in_use(
            socket_path,
            "the entry changed after it was probed",
        ));
    };
    match pinned.remove()? {
        crate::pinned_entry::PinnedEntryState::Replaced => Err(address_in_use(
            socket_path,
            "the entry changed after it was probed",
        )),
        _ => Ok(()),
    }
}

/// senpi `listen` (POSIX): binds the public entry and makes it private to this user (0600).
#[cfg(unix)]
pub fn listen(socket_path: &str) -> std::io::Result<tokio::net::UnixListener> {
    let listener = tokio::net::UnixListener::bind(socket_path)?;
    if !socket_path.starts_with('\0') {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(listener)
}

/// What one readiness probe found (senpi `canConnect`).
#[derive(Debug, Clone, PartialEq)]
pub enum ReadinessProbe {
    /// The ready reply's `data`.
    Ready(serde_json::Value),
    /// Not listening yet: retried until the overall deadline.
    Refused,
    /// Accepted the hop and answered nothing within the probe bound.
    Silent,
    /// Answered but could not prove the key (`host_identity_unproven` / `auth_failed`): it will not start proving it.
    Unproven(&'static str),
}

/// One sealed readiness probe over the internal hop.
#[cfg(unix)]
pub async fn probe_internal_listener(
    socket_path: &std::path::Path,
    internal_key: &[u8; 32],
    probe_ms: u64,
) -> ReadinessProbe {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let Ok(socket) = tokio::net::UnixStream::connect(socket_path).await else {
        return ReadinessProbe::Refused;
    };
    let exchange = async {
        let mut stream = match connect_internal_connection(socket, internal_key, None).await {
            Ok(stream) => stream,
            Err(error) if matches!(error.0, "host_identity_unproven" | "auth_failed") => {
                return ReadinessProbe::Unproven(error.0);
            }
            Err(_) => return ReadinessProbe::Refused,
        };
        if stream
            .write_all(
                b"{\"id\":\"internal-ready\",\"type\":\"get_protocol_info\",\"observe\":true}\n",
            )
            .await
            .and(stream.flush().await)
            .is_err()
        {
            return ReadinessProbe::Refused;
        }
        let mut lines = tokio::io::BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(response) = serde_json::from_str::<serde_json::Value>(&line) else {
                return ReadinessProbe::Refused;
            };
            if response["id"] == "internal-ready" {
                return if response["success"] == true {
                    ReadinessProbe::Ready(response["data"].clone())
                } else {
                    ReadinessProbe::Refused
                };
            }
        }
        ReadinessProbe::Refused
    };
    // The connection was accepted: expiring now means the child is silent.
    tokio::time::timeout(std::time::Duration::from_millis(probe_ms), exchange)
        .await
        .unwrap_or(ReadinessProbe::Silent)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::{Map, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    const KEY: [u8; 32] = [7; 32];

    /// A listener that bound the path and went away: the entry stays, and connecting to it is refused.
    fn stale_entry(path: &std::path::Path) {
        drop(std::os::unix::net::UnixListener::bind(path).expect("bind"));
    }

    fn pinned(
        verdict: crate::socket_ownership::ListenerVerdict,
    ) -> crate::socket_ownership::ListenerState {
        crate::socket_ownership::ListenerState {
            verdict,
            evidence: format!("pinned {verdict:?}"),
        }
    }

    async fn prepare(path: &std::path::Path) -> std::io::Result<()> {
        prepare_socket_path(path.to_str().expect("utf8")).await
    }

    #[tokio::test]
    async fn removes_an_entry_nobody_listens_behind() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        stale_entry(&path);
        prepare(&path).await.expect("prepared");
        assert!(!path.exists());
        // A missing entry (and its missing parent) is prepared, not refused.
        prepare(&dir.path().join("new").join("rpc.sock"))
            .await
            .expect("absent");
        assert!(dir.path().join("new").is_dir());
    }

    #[tokio::test]
    async fn acts_on_each_listener_verdict_live_keeps_dead_removes_gone_leaves() {
        use crate::socket_ownership::ListenerVerdict;
        let dir = tempfile::tempdir().expect("dir");
        let live = dir.path().join("live.sock");
        stale_entry(&live);
        let error = prepare_socket_path_with(
            live.to_str().expect("utf8"),
            async |_: &str| pinned(ListenerVerdict::Live),
            async || {},
        )
        .await
        .expect_err("live");
        assert!(error.to_string().contains("pinned Live"));
        assert!(live.exists());
        let dead = dir.path().join("dead.sock");
        stale_entry(&dead);
        prepare_socket_path_with(
            dead.to_str().expect("utf8"),
            async |_: &str| pinned(ListenerVerdict::Dead),
            async || {},
        )
        .await
        .expect("dead");
        assert!(!dead.exists());
        let gone = dir.path().join("gone.sock");
        stale_entry(&gone);
        prepare_socket_path_with(
            gone.to_str().expect("utf8"),
            async |_: &str| pinned(ListenerVerdict::Gone),
            async || {},
        )
        .await
        .expect("gone");
        assert!(gone.exists());
    }

    /// A socket bound at a symlink's target is a live listener; the link is never taken for the entry to clear.
    #[tokio::test]
    async fn refuses_a_symlink_so_a_listener_at_its_target_keeps_its_name() {
        let dir = tempfile::tempdir().expect("dir");
        let target = dir.path().join("target.sock");
        let _listener = tokio::net::UnixListener::bind(&target).expect("bind");
        let path = dir.path().join("rpc.sock");
        std::os::unix::fs::symlink(&target, &path).expect("symlink");
        let error = prepare(&path).await.expect_err("symlink");
        assert!(error.to_string().contains("not a socket"), "{error}");
        assert!(path.symlink_metadata().is_ok());
        assert!(tokio::net::UnixStream::connect(&target).await.is_ok());
    }

    #[tokio::test]
    async fn refuses_a_path_a_live_listener_holds_and_keeps_it() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        let _listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let error = prepare(&path).await.expect_err("live");
        assert!(error.to_string().contains("accepting connections"));
        assert!(tokio::net::UnixStream::connect(&path).await.is_ok());
    }

    // `libc::listen` re-arms the bound listener with a backlog of one; nothing else in the test is unsafe.
    #[allow(unsafe_code)]
    #[tokio::test]
    async fn keeps_a_live_listener_whose_backlog_is_full() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        // A live listener with a backlog of one that never accepts (re-listening lowers the backlog in place).
        let stuck = std::os::unix::net::UnixListener::bind(&path).expect("bind");
        // SAFETY: `stuck` owns this listening descriptor for the whole call.
        assert_eq!(unsafe { libc::listen(stuck.as_raw_fd(), 1) }, 0);
        // Connect until the backlog is full: Linux answers EAGAIN, macOS and the BSDs refuse.
        let mut clients = Vec::new();
        let full = loop {
            assert!(clients.len() < 64, "the backlog never filled");
            match tokio::net::UnixStream::connect(&path).await {
                Ok(client) => clients.push(client),
                Err(error) => break error,
            }
        };
        assert_ne!(full.kind(), std::io::ErrorKind::NotFound);
        let error = prepare(&path).await.expect_err("live");
        assert!(
            error
                .to_string()
                .contains("address already in use by a live server")
        );
        assert!(path.symlink_metadata().is_ok());
        drop(clients);
        drop(stuck);
    }

    #[tokio::test]
    async fn keeps_an_entry_it_may_not_connect_to() {
        use std::os::unix::fs::PermissionsExt;
        if rustix::process::getuid().is_root() {
            return;
        }
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        let _listener = tokio::net::UnixListener::bind(&path).expect("bind");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let error = prepare(&path).await.expect_err("eacces").to_string();
        assert!(
            error.contains("address already in use by a live server"),
            "{error}"
        );
        // The refusal names the command that ends a shared host on this path.
        let stop = format!(
            "`{} host stop --socket \"{}\"`",
            maho_core::config::app_command(),
            path.display()
        );
        assert!(error.contains(&stop), "{error}");
        assert!(path.symlink_metadata().is_ok());
    }

    #[tokio::test]
    async fn never_removes_an_entry_that_is_not_a_socket() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        std::fs::write(&path, "not a socket").expect("write");
        let error = prepare(&path).await.expect_err("regular file").to_string();
        assert!(error.contains("not a socket"), "{error}");
        // No server is there, so none is to be stopped.
        assert!(!error.contains("host stop"), "{error}");
        assert!(path.exists());
    }

    #[tokio::test]
    async fn never_removes_a_listener_that_bound_the_path_after_the_stale_probe() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        stale_entry(&path);
        let rebound = std::sync::Mutex::new(None);
        let error = prepare_socket_path_with(
            path.to_str().expect("utf8"),
            async |socket: &str| {
                crate::socket_ownership::socket_entry_listener_state(
                    socket,
                    "linux",
                    crate::socket_ownership::lsof_socket_holders,
                )
                .await
            },
            async || {
                std::fs::remove_file(&path).expect("unlink");
                *rebound.lock().expect("lock") =
                    Some(std::os::unix::net::UnixListener::bind(&path).expect("rebind"));
            },
        )
        .await
        .expect_err("changed");
        assert!(
            error
                .to_string()
                .contains("the entry changed after it was probed")
        );
        assert!(tokio::net::UnixStream::connect(&path).await.is_ok());
    }

    #[tokio::test]
    async fn never_removes_a_different_dead_entry_that_replaced_the_probed_one() {
        use crate::socket_ownership::ListenerVerdict;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        stale_entry(&path);
        let error = prepare_socket_path_with(
            path.to_str().expect("utf8"),
            async |_: &str| pinned(ListenerVerdict::Dead),
            async || {
                std::fs::remove_file(&path).expect("unlink");
                stale_entry(&path);
            },
        )
        .await
        .expect_err("changed");
        assert!(
            error
                .to_string()
                .contains("the entry changed after it was probed")
        );
        assert!(path.symlink_metadata().is_ok());
    }

    #[tokio::test]
    async fn treats_an_entry_another_process_removed_after_the_probe_as_done() {
        use crate::socket_ownership::ListenerVerdict;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        stale_entry(&path);
        prepare_socket_path_with(
            path.to_str().expect("utf8"),
            async |_: &str| pinned(ListenerVerdict::Dead),
            async || std::fs::remove_file(&path).expect("unlink"),
        )
        .await
        .expect("vanished");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn refuses_a_path_the_kernel_would_truncate_and_listens_privately() {
        use std::os::unix::fs::PermissionsExt;
        let long = format!("/tmp/{}", "x".repeat(120));
        let error = prepare_socket_path(&long).await.expect_err("too long");
        assert!(error.to_string().contains("-byte limit"));
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rpc.sock");
        let _listener = listen(path.to_str().expect("utf8")).expect("listen");
        assert_eq!(
            std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777,
            0o600
        );
    }

    /// One public client on a proxy whose hop fails: its reply to an open, as one JSON value.
    async fn open_through(options: &PublicProxyOptions, id: &str) -> serde_json::Value {
        let (mut client, accepted) = tokio::net::UnixStream::pair().expect("pair");
        let proxy = tokio::spawn(proxy_public_client_with_spare(
            accepted,
            PublicClients::new(None).0.admit(),
            options.clone(),
            None,
        ));
        client
            .write_all(
                format!("{{\"id\":\"{id}\",\"type\":\"open_session\",\"cwd\":\"/\"}}\n").as_bytes(),
            )
            .await
            .expect("write");
        let mut line = String::new();
        tokio::io::BufReader::new(&mut client)
            .read_line(&mut line)
            .await
            .expect("reply");
        drop(client);
        proxy.await.expect("proxy").expect("proxied");
        serde_json::from_str(&line).expect("json reply")
    }

    // senpi#7388: a client whose hop to the host fails (a keyed hop whose handshake the host drops, or a keyless hop
    // nothing listens behind) is refused `host_unavailable` naming the cause instead of a bare reset, every client of
    // the outage alike, and the outage is counted once so the supervisor logs it once.
    #[tokio::test]
    async fn a_failed_hop_refuses_every_client_with_host_unavailable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let internal = dir.path().join("i.sock");
        let dropping = tokio::net::UnixListener::bind(&internal).expect("bind");
        let host = tokio::spawn(async move {
            while let Ok((peer, _)) = dropping.accept().await {
                drop(peer);
            }
        });
        for (internal_socket, internal_key) in [
            (internal.clone(), Some([7u8; 32])),
            (dir.path().join("nobody.sock"), None),
        ] {
            let admission = Arc::new(HostAdmission::new(serde_json::Map::new()));
            let options = PublicProxyOptions {
                internal_socket,
                internal_key,
                public_endpoint: None,
                require_token: false,
                admission: admission.clone(),
                spare_hop: false,
            };
            for id in ["open-1", "open-2"] {
                let reply = open_through(&options, id).await;
                assert_eq!(reply["id"], id);
                assert_eq!(reply["command"], "open_session");
                assert_eq!(reply["success"], false);
                assert_eq!(reply["errorCode"], "host_unavailable");
                assert_eq!(reply["errorData"]["reason"], "internal_connection_failed");
            }
            // Both refusals belong to one outage: the first one opened it, and a hop that connects ends it.
            assert!(!admission.hop_failed());
            assert_eq!(admission.hop_succeeded(), Some(3));
        }
        host.abort();
    }

    #[tokio::test]
    async fn a_sealed_host_is_ready_and_a_wrong_key_is_unproven() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("host.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let Ok(stream) = crate::internal_channel::accept_internal_connection(
                        socket,
                        &KEY,
                        Map::new(),
                    )
                    .await
                    else {
                        return;
                    };
                    let (read, mut write) = tokio::io::split(stream);
                    let mut lines = tokio::io::BufReader::new(read).lines();
                    if let Ok(Some(_)) = lines.next_line().await {
                        let _ = write
                            .write_all(b"{\"id\":\"internal-ready\",\"type\":\"response\",\"success\":true,\"data\":{\"instanceId\":\"i\"}}\n")
                            .await;
                        let _ = write.flush().await;
                    }
                });
            }
        });
        assert_eq!(
            probe_internal_listener(&path, &KEY, 5000).await,
            ReadinessProbe::Ready(json!({"instanceId":"i"}))
        );
        assert_eq!(
            probe_internal_listener(&path, &[8; 32], 5000).await,
            ReadinessProbe::Unproven("host_identity_unproven")
        );
        assert_eq!(
            probe_internal_listener(&dir.path().join("absent"), &KEY, 5000).await,
            ReadinessProbe::Refused
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_child_that_accepts_and_never_answers_is_silent() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("host.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let held = tokio::spawn(async move { listener.accept().await.map(|(socket, _)| socket) });
        assert_eq!(
            probe_internal_listener(&path, &KEY, 1000).await,
            ReadinessProbe::Silent
        );
        drop(held);
    }

    #[tokio::test]
    async fn a_relay_cannot_inject_commands_after_authentication() {
        // senpi: a substituted socket relay cannot inject list_sessions after authentication; the hop is lost.
        let (client, host) = tokio::net::UnixStream::pair().expect("pair");
        let server = tokio::spawn(async move {
            crate::internal_channel::accept_internal_connection(host, &KEY, Map::new()).await
        });
        let client = connect_internal_connection(client, &KEY, Some(5000))
            .await
            .expect("client");
        let stream = server.await.expect("join").expect("server");
        let mut raw = client.into_inner_for_test();
        raw.write_all(b"{\"id\":\"forged\",\"type\":\"list_sessions\"}\n")
            .await
            .expect("inject");
        let mut lines = tokio::io::BufReader::new(stream).lines();
        assert!(lines.next_line().await.is_err());
    }

    /// senpi#7425 (rpc-stopping-proxy.test.ts "occupancy of a refused connection"): a client whose hop to the host
    /// cannot be opened can never reach the host, so it does not count toward the supervisor's idle occupancy; a
    /// client whose hop works does, for as long as it stays connected.
    #[tokio::test]
    async fn a_client_the_host_cannot_be_reached_for_is_not_occupancy() {
        use tokio::io::AsyncReadExt as _;
        for host_listens in [false, true] {
            let temp = tempfile::tempdir().expect("tempdir");
            let internal_path = temp.path().join("i.sock");
            let public_path = temp.path().join("p.sock");
            let internal = host_listens
                .then(|| tokio::net::UnixListener::bind(&internal_path).expect("internal"));
            let (_drain_tx, draining) = tokio::sync::watch::channel(false);
            let (public_clients, mut counts) = PublicClients::new(None);
            let proxy = tokio::spawn(run_public_proxy(
                listen(&public_path.to_string_lossy()).expect("public"),
                PublicProxyOptions {
                    internal_socket: internal_path.clone(),
                    internal_key: None,
                    public_endpoint: None,
                    require_token: false,
                    admission: Arc::new(HostAdmission::new(Map::new())),
                    spare_hop: false,
                },
                draining,
                public_clients,
            ));
            let mut client = tokio::net::UnixStream::connect(&public_path)
                .await
                .expect("connect");
            client
                .write_all(b"{\"id\":\"open-1\",\"type\":\"open_session\",\"cwd\":\"/\"}\n")
                .await
                .expect("write");
            let bound = std::time::Duration::from_secs(30);
            if let Some(internal) = internal {
                // The hop reached the host: the client holds the supervisor while it stays connected.
                let (_hop, _) = tokio::time::timeout(bound, internal.accept())
                    .await
                    .expect("hop opened")
                    .expect("accept");
                tokio::time::timeout(bound, counts.wait_for(|counts| counts.attached == 1))
                    .await
                    .expect("counted")
                    .expect("proxy alive");
            } else {
                // Its seat goes with the failed hop, before anything it sent could attach it.
                let refused =
                    *tokio::time::timeout(bound, counts.wait_for(|counts| counts.arrivals == 1))
                        .await
                        .expect("released")
                        .expect("proxy alive");
                assert_eq!((refused.attached, refused.unclassified), (0, 0));
                // The proxy ends the refused client; it stays uncounted while this side still holds its socket.
                let mut rest = Vec::new();
                tokio::time::timeout(bound, client.read_to_end(&mut rest))
                    .await
                    .expect("refused client ended")
                    .expect("read");
                assert_eq!(*counts.borrow(), refused);
            }
            proxy.abort();
        }
    }
}

#[cfg(test)]
mod accept_retry_tests {
    use super::*;
    use std::time::Duration;

    fn failure(code: i32) -> std::io::Result<&'static str> {
        Err(std::io::Error::from_raw_os_error(code))
    }

    /// EMFILE on every system the listener runs on.
    const TOO_MANY_OPEN: i32 = 24;
    #[cfg(unix)]
    const NOT_A_LISTENER: i32 = libc::EBADF;
    #[cfg(not(unix))]
    const NOT_A_LISTENER: i32 = 6;

    #[tokio::test(start_paused = true)]
    async fn a_failed_accept_waits_longer_each_time_and_a_connection_resets_the_wait() {
        let mut retry = AcceptRetry::default();
        let mut waits = Vec::new();
        for _ in 0..7 {
            assert_eq!(retry.settle(failure(TOO_MANY_OPEN)).expect("goes on"), None);
            let start = tokio::time::Instant::now();
            retry.ready().await;
            waits.push(start.elapsed());
        }
        assert_eq!(
            waits,
            [50, 100, 200, 400, 800, 1000, 1000].map(Duration::from_millis)
        );
        assert_eq!(
            retry.settle(Ok("stream")).expect("connection"),
            Some("stream")
        );
        let start = tokio::time::Instant::now();
        retry.ready().await;
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_listener_that_stays_broken_is_given_up() {
        let mut retry = AcceptRetry::default();
        for _ in 0..BROKEN_LISTENER_FAILURES - 1 {
            assert!(retry.settle(failure(NOT_A_LISTENER)).is_ok());
        }
        // Another kind of failure shows the listener itself still works.
        assert!(retry.settle(failure(TOO_MANY_OPEN)).is_ok());
        for _ in 0..BROKEN_LISTENER_FAILURES - 1 {
            assert!(retry.settle(failure(NOT_A_LISTENER)).is_ok());
        }
        assert!(retry.settle(failure(NOT_A_LISTENER)).is_err());
    }
}
