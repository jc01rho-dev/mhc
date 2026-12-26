//! Keeps a supervised host's private hop reachable (senpi `host-internal-hop-guard.ts`, senpi#7452). The supervisor
//! reaches its host child only through the hop's socket NAME; once that name or its directory is gone, the child
//! keeps serving the connections it already has while every new client is refused, and nothing ends the generation.
//! The guard re-checks the entry on an interval: an absent entry is re-bound at the same path (the private 0700
//! directory recreated, its `.owner` naming the supervisor again); an entry it cannot re-bind, or one another socket
//! took, is reported as lost so the host drains and its supervisor ends with it instead of staying half alive.
//!
//! A bare host has no supervisor behind its hop, so there is nothing to keep: the caller arms the guard only for a
//! supervised POSIX host listening in its scratch directory.
use crate::host_lifecycle::InternalHopOwner;
use crate::socket_ownership::{EndpointOwnership, SocketFileIdentity, classify_endpoint_ownership};
use std::path::Path;
use std::sync::Arc;

/// How often the hop entry is re-checked.
pub const INTERNAL_HOP_GUARD_INTERVAL_MS: u64 = 5_000;

/// What one guard check decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HopCheck {
    Held,
    /// The entry was gone and is bound again at the same path.
    Rebound(Option<SocketFileIdentity>),
    /// The entry could not be kept: the host must drain so the supervisor can be replaced.
    Lost(String),
}

/// Recreates a vanished hop directory (`senpi recreatePrivateDirectory`): non-recursive, like the original - a
/// vanished parent is not ours to recreate, so the check reports the loss instead. The recreated directory must be
/// this user's private 0700 directory before the `.owner` names the supervisor in it.
pub fn recreate_private_hop_directory(
    dir: &Path,
    owner: Option<&InternalHopOwner>,
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    #[cfg(not(unix))]
    {
        match std::fs::create_dir(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    assert_private_hop_directory(dir)?;
    match owner {
        Some(owner) => crate::host_lifecycle::write_internal_hop_owner(
            dir,
            InternalHopOwner {
                pid: owner.pid,
                process_start_time: owner.process_start_time.clone(),
            },
        ),
        None => Ok(()),
    }
}

fn assert_private_hop_directory(dir: &Path) -> std::io::Result<()> {
    let stat = std::fs::symlink_metadata(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !stat.is_dir()
            || stat.uid() != rustix::process::getuid().as_raw()
            || stat.mode() & 0o077 != 0
        {
            return Err(std::io::Error::other(format!(
                "{} is not this user's private directory",
                dir.display()
            )));
        }
    }
    #[cfg(not(unix))]
    if !stat.is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is not this user's private directory",
            dir.display()
        )));
    }
    Ok(())
}

/// The periodic check of one supervised host's hop entry (senpi `guardInternalHop`).
pub struct InternalHopGuard {
    socket_path: String,
    identity: Option<SocketFileIdentity>,
    owner: Option<InternalHopOwner>,
    platform: String,
}

/// The guard's stop handle and its task: stopping drops the interval, then the task ends.
pub type InternalHopGuardHandle = (Arc<dyn Fn() + Send + Sync>, tokio::task::JoinHandle<()>);

impl InternalHopGuard {
    pub fn new(
        socket_path: String,
        identity: Option<SocketFileIdentity>,
        owner: Option<InternalHopOwner>,
    ) -> Self {
        Self {
            socket_path,
            identity,
            owner,
            platform: std::env::consts::OS.to_owned(),
        }
    }

    /// The supervisor the recreated directory's `.owner` names, from this host's watchdog configuration
    /// (senpi `options.owner`, its ppid and start time).
    pub fn owner_from_watchdog(
        config: &crate::host_watchdog::HostWatchdogConfig,
    ) -> Option<InternalHopOwner> {
        config.ppid.map(|pid| InternalHopOwner {
            pid: pid as u32,
            process_start_time: config.process_start_time.clone(),
        })
    }

    /// One check: `bind` re-binds the (absent) entry at the same path. An entry another socket took, or one that
    /// cannot be re-bound, is `Lost`.
    pub async fn check(
        &mut self,
        bind: impl AsyncFnOnce() -> std::io::Result<Option<SocketFileIdentity>>,
    ) -> HopCheck {
        match classify_endpoint_ownership(&self.socket_path, self.identity, &self.platform) {
            EndpointOwnership::Replaced => HopCheck::Lost(format!(
                "hop entry {} was taken by another socket",
                self.socket_path
            )),
            EndpointOwnership::Absent => {
                let parent = Path::new(&self.socket_path)
                    .parent()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_default();
                if let Err(error) = recreate_private_hop_directory(&parent, self.owner.as_ref()) {
                    return HopCheck::Lost(format!(
                        "hop {} could not be re-bound: {error}",
                        self.socket_path
                    ));
                }
                match bind().await {
                    Ok(identity) => {
                        self.identity = identity;
                        HopCheck::Rebound(identity)
                    }
                    Err(error) => HopCheck::Lost(format!(
                        "hop {} could not be re-bound: {error}",
                        self.socket_path
                    )),
                }
            }
            _ => HopCheck::Held,
        }
    }

    /// senpi `guardInternalHop`: checks the entry every [`INTERNAL_HOP_GUARD_INTERVAL_MS`]. `bind` is called with
    /// no entry present: it binds a fresh listener at the guard's path and answers its identity. A rebound entry is
    /// announced through `on_rebound`; a loss goes through `on_lost` and stops the guard. The returned closure
    /// stops it.
    pub fn start(
        self,
        bind: Arc<
            dyn Fn() -> futures::future::BoxFuture<
                    'static,
                    std::io::Result<Option<SocketFileIdentity>>,
                > + Send
                + Sync,
        >,
        on_rebound: Arc<dyn Fn(Option<SocketFileIdentity>) + Send + Sync>,
        on_lost: Arc<dyn Fn(String) + Send + Sync>,
    ) -> InternalHopGuardHandle {
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stopped.clone();
        let task = tokio::spawn(async move {
            let mut guard = self;
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(
                INTERNAL_HOP_GUARD_INTERVAL_MS,
            ));
            // The first tick completes at once; the entry was just bound, so skip it.
            ticker.tick().await;
            loop {
                let bind_once = || bind();
                match guard.check(bind_once).await {
                    HopCheck::Held => {}
                    HopCheck::Rebound(identity) => on_rebound(identity),
                    HopCheck::Lost(reason) => {
                        on_lost(reason);
                        return;
                    }
                }
                if flag.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                ticker.tick().await;
            }
        });
        (
            Arc::new(move || stopped.store(true, std::sync::atomic::Ordering::SeqCst)),
            task,
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    /// A temp dir under the short root: the served hop binds a Unix socket whose path must fit
    /// `sun_path` even when TMPDIR is the long macOS per-user temp dir.
    fn short_tempdir() -> tempfile::TempDir {
        tempfile::tempdir_in("/tmp").expect("short temp dir")
    }

    /// senpi rpc-internal-hop-guard.test.ts `servedHop`: a hop directory with one listener on `host.sock`.
    async fn served_hop(root: &Path) -> (String, Vec<tokio::net::UnixListener>) {
        let dir = root.join("senpi-rpc-host-internal-7452g");
        std::fs::create_dir_all(&dir).expect("create hop directory");
        let socket = dir.join("host.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind hop listener");
        (socket.to_string_lossy().into_owned(), vec![listener])
    }

    async fn greeting(socket: &str) -> String {
        let mut client = tokio::net::UnixStream::connect(socket)
            .await
            .expect("connect hop client");
        let mut text = String::new();
        use tokio::io::AsyncReadExt as _;
        client
            .read_to_string(&mut text)
            .await
            .expect("read hop greeting");
        text
    }

    fn greeting_listener(listener: tokio::net::UnixListener) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Ok((mut peer, _)) = listener.accept().await {
                let _ = peer.write_all(b"served\n").await;
            }
        })
    }

    /// senpi#7452 "re-binds the same path, in a fresh private directory owned by the supervisor, after the directory
    /// is removed".
    #[tokio::test]
    async fn a_vanished_hop_is_rebound_in_a_fresh_private_directory_named_by_the_supervisor() {
        let temp = short_tempdir();
        let (socket, listeners) = served_hop(temp.path()).await;
        let dir = Path::new(&socket)
            .parent()
            .expect("socket parent")
            .to_path_buf();
        let identity = crate::socket_ownership::stat_socket_identity(Path::new(&socket))
            .expect("socket identity");
        let mut guard = InternalHopGuard::new(
            socket.clone(),
            identity,
            Some(InternalHopOwner {
                pid: 4242,
                process_start_time: Some("Mon Jan  1 00:00:00 2001 UTC".into()),
            }),
        );
        let held = listeners
            .into_iter()
            .map(greeting_listener)
            .collect::<Vec<_>>();
        std::fs::remove_dir_all(&dir).expect("remove hop directory");
        let socket_for_bind = socket.clone();
        let rebound = guard
            .check(async move || {
                let listener = tokio::net::UnixListener::bind(&socket_for_bind)?;
                drop(greeting_listener(listener));
                crate::socket_ownership::stat_socket_identity(Path::new(&socket_for_bind))
            })
            .await;
        assert!(matches!(rebound, HopCheck::Rebound(Some(_))));
        assert_eq!(greeting(&socket).await, "served\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dir)
                    .expect("hop dir metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        let owner: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(".owner")).expect("owner file"))
                .expect("owner json");
        assert_eq!(owner["pid"], 4242);
        assert_eq!(owner["processStartTime"], "Mon Jan  1 00:00:00 2001 UTC");
        for task in held {
            task.abort();
        }
    }

    /// senpi#7452 "reports the loss instead of staying silent when the hop cannot be re-bound": the whole parent
    /// goes too, so the private directory cannot be recreated in place.
    #[tokio::test]
    async fn a_hop_whose_parent_is_gone_is_reported_lost() {
        let temp = short_tempdir();
        let root = temp.path().join("hop-parent");
        std::fs::create_dir_all(&root).expect("create hop parent");
        let (socket, listeners) = served_hop(&root).await;
        let identity = crate::socket_ownership::stat_socket_identity(Path::new(&socket))
            .expect("socket identity");
        let mut guard = InternalHopGuard::new(socket, identity, None);
        let held = listeners
            .into_iter()
            .map(greeting_listener)
            .collect::<Vec<_>>();
        std::fs::remove_dir_all(&root).expect("remove hop parent");
        let outcome = guard
            .check(|| async {
                Err::<Option<SocketFileIdentity>, std::io::Error>(std::io::Error::other(
                    "unreached",
                ))
            })
            .await;
        assert!(
            matches!(outcome, HopCheck::Lost(ref reason) if reason.contains("could not be re-bound")),
            "{outcome:?}"
        );
        for task in held {
            task.abort();
        }
    }

    /// senpi#7452 "leaves a healthy hop alone".
    #[tokio::test]
    async fn a_healthy_hop_is_left_alone() {
        let temp = short_tempdir();
        let (socket, listeners) = served_hop(temp.path()).await;
        let identity = crate::socket_ownership::stat_socket_identity(Path::new(&socket))
            .expect("socket identity");
        let mut guard = InternalHopGuard::new(socket, identity, None);
        let held = listeners
            .into_iter()
            .map(greeting_listener)
            .collect::<Vec<_>>();
        let bind = || async { panic!("a held hop is never re-bound") };
        assert_eq!(guard.check(bind).await, HopCheck::Held);
        assert_eq!(guard.check(bind).await, HopCheck::Held);
        for task in held {
            task.abort();
        }
    }
}
