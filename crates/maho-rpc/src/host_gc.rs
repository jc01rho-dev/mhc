//! `host gc`: reclaims the endpoint directories of hosts that are PROVABLY gone, and nothing else (senpi `host-gc.ts`).
//!
//! An endpoint is removed only on three-part evidence evaluated inside its ensure lock: no generation pidfile
//! names a live process, no session-path claim has a live owner, and the socket (and every `.next-*` successor
//! bind) refuses the connection or does not exist. Anything else is kept with the reason. On win32 the pipe name
//! derives from the socket secret, so a missing or invalid secret keeps the endpoint as `credential_unavailable`
//! (senpi#4293) and never reaches the stale-engine judgement.
//!
//! `stale_engine` adds the one case where gc ends a RUNNING host (senpi #3268): an endpoint kept as
//! `live_generation` or `reachable` is judged by `host_stale_engine` inside the same lock, and a stale
//! older-engine host is stopped through `stop_host_with` and reported under `stopped`. Its directory is
//! collected by a later run, once the three-part evidence holds. Without the option nothing running is
//! ever judged, and a judged host that is not stale is kept with the `stale_*` reason that saved it.
//!
//! A directory nothing names (`socket: None`) has no lock to take; it is collected as `identity_unknown_expired` only
//! as a husk past its horizon with no running process on record (`host_gc_husk.rs`, senpi#7564), else kept as
//! `unknown_identity`.
use crate::host_endpoints::{EndpointKind, any_generation_live, list_host_endpoints};
use crate::host_stale_engine::{
    StaleEngineKeep, StaleEngineOptions, StaleEngineVerdict, judge_stale_engine,
};
use maho_core::engine_build_identity::{EngineBuildIdentity, engine_build_identity};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The budget a concurrent ensure's critical section gets before gc reports `locked`.
pub const GC_LOCK_WAIT_MS: u64 = 2_000;
/// A connect that neither succeeds nor fails within this budget counts as an answer.
pub const SOCKET_PROBE_TIMEOUT_MS: u64 = 2_000;
/// win32: the socket secret is missing or invalid, so the pipe it names cannot be proven silent and the endpoint is
/// kept without the stale-engine judgement (senpi#4293, sisyphuslabs/omo-desktop-app#4199).
pub const CREDENTIAL_UNAVAILABLE: &str = "credential_unavailable";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostGcEntry {
    pub socket: Option<String>,
    pub dir: PathBuf,
    pub reason: String,
    pub skipped: Vec<PathBuf>,
    pub error: Option<String>,
}
/// A running stale older-engine host this run stopped (`reason: "stale_old_engine"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostGcStopped {
    pub entry: HostGcEntry,
    pub pid: u32,
}
#[derive(Debug, Default, PartialEq, Eq)]
pub struct HostGcResult {
    pub removed: Vec<HostGcEntry>,
    /// Non-empty only when a run stopped a stale older-engine host (`stale_engine`).
    pub stopped: Vec<HostGcStopped>,
    pub kept: Vec<HostGcEntry>,
}
impl HostGcResult {
    /// The wire body: `{removed:[..],kept:[..]}` plus `stopped:[..]` only when a host was stopped; `skipped` only on
    /// a removal that left a directory, `error` only on `failed`.
    pub fn to_value(&self) -> serde_json::Value {
        let row = |entry: &HostGcEntry| {
            let mut value =
                serde_json::json!({"socket":entry.socket,"dir":entry.dir,"reason":entry.reason});
            if !entry.skipped.is_empty() {
                value["skipped"] = entry
                    .skipped
                    .iter()
                    .map(|path| serde_json::json!({"path":path,"type":"directory"}))
                    .collect();
            }
            if let Some(error) = &entry.error {
                value["error"] = error.clone().into();
            }
            value
        };
        let mut value = serde_json::json!({"removed":self.removed.iter().map(row).collect::<Vec<_>>(),"kept":self.kept.iter().map(row).collect::<Vec<_>>()});
        if !self.stopped.is_empty() {
            value["stopped"] = self
                .stopped
                .iter()
                .map(|stopped| {
                    let mut value = row(&stopped.entry);
                    value["pid"] = stopped.pid.into();
                    value
                })
                .collect();
        }
        value
    }
}
/// senpi `StaleEngineOptions`: whom a running host is judged against (this build when `client` is `None`), the
/// clock and the grace past the host's own idle window.
#[derive(Clone, Default)]
pub struct StaleEngineRequest {
    pub client: Option<EngineBuildIdentity>,
    pub now: Option<Arc<dyn Fn() -> f64 + Send + Sync>>,
    pub grace_ms: Option<f64>,
}
impl std::fmt::Debug for StaleEngineRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StaleEngineRequest")
            .field("client", &self.client)
            .field("now", &self.now.as_ref().map(|_| "<clock>"))
            .field("grace_ms", &self.grace_ms)
            .finish()
    }
}
impl StaleEngineRequest {
    /// `judgeStaleEngine(socket, agentDir, options.client ?? engineBuildIdentity(), options)`.
    pub async fn judge(&self, socket: &str, agent_dir: &Path) -> StaleEngineVerdict {
        let client = self
            .client
            .clone()
            .unwrap_or_else(|| engine_build_identity().clone());
        let now = self.now.clone().map(|now| {
            let boxed: Box<dyn Fn() -> f64 + Send + Sync> = Box::new(move || now());
            boxed
        });
        judge_stale_engine(
            socket,
            agent_dir,
            &client,
            StaleEngineOptions {
                now,
                grace_ms: self.grace_ms,
            },
        )
        .await
    }
}
/// The wire name of a keep reason (`stale_*`).
pub fn stale_keep_reason(keep: StaleEngineKeep) -> &'static str {
    match keep {
        StaleEngineKeep::StaleUnprovenOwner => "stale_unproven_owner",
        StaleEngineKeep::StaleUnreachable => "stale_unreachable",
        StaleEngineKeep::StaleNotOlder => "stale_not_older",
        StaleEngineKeep::StalePersistent => "stale_persistent",
        StaleEngineKeep::StaleSessions => "stale_sessions",
        StaleEngineKeep::StaleClaims => "stale_claims",
        StaleEngineKeep::StaleYoung => "stale_young",
        StaleEngineKeep::StaleClients => "stale_clients",
    }
}
#[derive(Debug, Default, Clone)]
pub struct HostGcOptions {
    /// Only endpoints of these kinds; every kind when `None`.
    pub kinds: Option<Vec<EndpointKind>>,
    /// Also stop running stale older-engine hosts; `Some(Default::default())` judges against this build.
    pub stale_engine: Option<StaleEngineRequest>,
    /// Keep a dead endpoint whose directory still names a session (`session_record`, senpi#2680): the terminal's
    /// registration sweep and the budgeted pass pass it, so a dead terminal keeps naming its session; an explicit
    /// `host gc` does not, and reclaims the endpoint on the same evidence.
    pub keep_dead_naming_sessions: bool,
}
/// One endpoint's verdict (senpi `gcEndpoint`'s outcome).
pub enum Judged {
    Removed {
        reason: &'static str,
        skipped: Vec<PathBuf>,
    },
    Kept(&'static str),
    Stopped {
        pid: u32,
    },
}
/// The stop's own reads, kept short so the endpoint's ensure lock is not held for their default budget each.
const STALE_STOP_TIMEOUT_MS: u64 = 2_000;

pub async fn gc_host_endpoints(agent_dir: &Path, options: &HostGcOptions) -> HostGcResult {
    // Dead launches' public key records go first (senpi `gcRpcPublicKeys`); a failure never blocks endpoint gc.
    #[cfg(unix)]
    {
        let dir = agent_dir.to_path_buf();
        let keys = tokio::task::spawn_blocking(move || {
            crate::rpc_public_key::gc_rpc_public_keys(&dir, Default::default())
        })
        .await;
        if let Ok(Err(error)) = keys {
            eprintln!("senpi rpc host gc: key records: {error}");
        }
    }
    let mut result = HostGcResult::default();
    let wanted = |kind: EndpointKind| {
        options
            .kinds
            .as_ref()
            .is_none_or(|kinds| kinds.contains(&kind))
    };
    if wanted(EndpointKind::RpcHost) {
        sweep_husk_leftovers_blocking(agent_dir).await;
    }
    if wanted(EndpointKind::RpcHost)
        && let Some(legacy) = legacy_flat_directory(agent_dir)
    {
        result.kept.push(HostGcEntry {
            socket: None,
            dir: legacy,
            reason: "legacy_layout".into(),
            skipped: Vec::new(),
            error: None,
        });
    }
    for endpoint in list_host_endpoints(agent_dir) {
        if !wanted(endpoint.endpoint_kind) {
            continue;
        }
        let entry = |reason: &str, skipped: Vec<PathBuf>, error: Option<String>| HostGcEntry {
            socket: endpoint.socket.clone(),
            dir: endpoint.dir.clone(),
            reason: reason.into(),
            skipped,
            error,
        };
        let Some(socket) = &endpoint.socket else {
            match crate::host_gc_husk::reap_husk_blocking(endpoint.dir.clone()).await {
                // An unnamed directory names no session, so the dead-naming keep never applies to it.
                Ok(true) => {
                    result
                        .removed
                        .push(entry("identity_unknown_expired", Vec::new(), None))
                }
                Ok(false) => result
                    .kept
                    .push(entry("unknown_identity", Vec::new(), None)),
                Err(error) => {
                    result
                        .kept
                        .push(entry("failed", Vec::new(), Some(error.to_string())))
                }
            }
            continue;
        };
        match gc_endpoint(
            socket,
            &endpoint.dir,
            options.stale_engine.as_ref(),
            options.keep_dead_naming_sessions,
        )
        .await
        {
            Ok(Judged::Removed { reason, skipped }) => {
                result.removed.push(entry(reason, skipped, None))
            }
            Ok(Judged::Stopped { pid }) => result.stopped.push(HostGcStopped {
                entry: entry("stale_old_engine", Vec::new(), None),
                pid,
            }),
            Ok(Judged::Kept(reason)) => result.kept.push(entry(reason, Vec::new(), None)),
            Err(error) => result
                .kept
                .push(entry("failed", Vec::new(), Some(error.to_string()))),
        }
    }
    result
}
/// [`sweep_husk_leftovers`] off the runtime's worker threads. Best effort like the sweep itself: a sweep that panicked
/// leaves its leftovers for the next pass.
pub async fn sweep_husk_leftovers_blocking(agent_dir: &Path) {
    let dir = agent_dir.to_path_buf();
    let _swept = tokio::task::spawn_blocking(move || sweep_husk_leftovers(&dir)).await;
}

/// The `.reap-*` trees a husk reaper left by dying mid-removal (`host_gc_husk.rs`), settled with the real clock and
/// process liveness.
pub fn sweep_husk_leftovers(agent_dir: &Path) {
    crate::host_gc_husk::sweep_reap_leftovers(
        &agent_dir.join("rpc-host-daemon"),
        &crate::host_gc_husk::HuskProbe {
            now: &std::time::SystemTime::now,
            pid_live: &crate::host_gc_husk::process_record_live,
        },
    );
}
/// One endpoint, judged and removed exactly as a full run does.
pub async fn gc_endpoint(
    socket: &str,
    dir: &Path,
    stale_engine: Option<&StaleEngineRequest>,
    keep_dead_naming_sessions: bool,
) -> std::io::Result<Judged> {
    let paths = crate::host_daemon_paths::host_daemon_directory_paths(dir);
    let retries = crate::ownership_safe_lock::LockRetries {
        retries: u32::try_from(GC_LOCK_WAIT_MS / 100).unwrap_or(20),
        ..Default::default()
    };
    let Ok(mut lock) =
        crate::ownership_safe_lock::acquire_ownership_safe_lock(&paths.lock_file, retries).await
    else {
        return Ok(Judged::Kept("locked"));
    };
    let judged =
        judge_and_remove(socket, dir, &paths, stale_engine, keep_dead_naming_sessions).await;
    // A removal deletes the directory holding the lock file; a release failure matters only when the endpoint stays.
    let released = lock.release();
    match (&judged, released) {
        (Ok(Judged::Removed { .. }), _) => judged,
        (_, Err(error)) => Err(std::io::Error::other(error)),
        _ => judged,
    }
}
/// senpi `endpointInUse`: why an endpoint is still in use, or how its socket proved silent.
enum EndpointEvidence {
    InUse(&'static str),
    Silent(&'static str),
}
async fn endpoint_in_use(
    socket: &str,
    paths: &crate::host_daemon_paths::HostDaemonPaths,
) -> EndpointEvidence {
    endpoint_in_use_by(socket, paths, |candidate| async move {
        socket_silence(&candidate).await
    })
    .await
}
/// `endpoint_in_use` with the socket probe injected: how each candidate socket (the public one and every `.next-*`
/// successor bind) proved silent, or `None` when it answered.
async fn endpoint_in_use_by<Probe, Fut>(
    socket: &str,
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    probe: Probe,
) -> EndpointEvidence
where
    Probe: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Option<&'static str>>,
{
    if any_generation_live(paths) {
        return EndpointEvidence::InUse("live_generation");
    }
    if crate::host_reservations::read_session_path_claims(&paths.reservations_dir)
        .iter()
        .any(|claim| crate::host_reservations::claim_owner_is_live(&claim.owner))
    {
        return EndpointEvidence::InUse("live_claim");
    }
    let Some(silence) = probe(socket.to_owned()).await else {
        return EndpointEvidence::InUse("reachable");
    };
    if silence == CREDENTIAL_UNAVAILABLE {
        return EndpointEvidence::InUse(CREDENTIAL_UNAVAILABLE);
    }
    // A successor mid-handoff listens on `<socket>.next-<gen>` before it registers anywhere.
    for successor in socket_siblings(socket)
        .into_iter()
        .filter(|name| name.starts_with(&format!("{}.next-", base_name(socket))))
    {
        let successor_socket = Path::new(socket)
            .with_file_name(successor)
            .to_string_lossy()
            .into_owned();
        match probe(successor_socket).await {
            None => return EndpointEvidence::InUse("reachable"),
            Some(CREDENTIAL_UNAVAILABLE) => {
                return EndpointEvidence::InUse(CREDENTIAL_UNAVAILABLE);
            }
            Some(_) => {}
        }
    }
    EndpointEvidence::Silent(silence)
}
async fn judge_and_remove(
    socket: &str,
    dir: &Path,
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    stale_engine: Option<&StaleEngineRequest>,
    keep_dead_naming_sessions: bool,
) -> std::io::Result<Judged> {
    judge_evidence(
        socket,
        dir,
        endpoint_in_use(socket, paths).await,
        stale_engine,
        keep_dead_naming_sessions,
    )
    .await
}
/// `judge_and_remove` once the evidence is in: a silent endpoint is removed, a live claim or an unreadable win32
/// secret keeps its endpoint without judging the engine, any other use is judged only when `stale_engine` asks.
async fn judge_evidence(
    socket: &str,
    dir: &Path,
    evidence: EndpointEvidence,
    stale_engine: Option<&StaleEngineRequest>,
    keep_dead_naming_sessions: bool,
) -> std::io::Result<Judged> {
    match evidence {
        EndpointEvidence::InUse(in_use) => match stale_engine {
            Some(request) if in_use != "live_claim" && in_use != CREDENTIAL_UNAVAILABLE => {
                stop_if_stale(socket, dir, in_use, request).await
            }
            _ => Ok(Judged::Kept(in_use)),
        },
        EndpointEvidence::Silent(_)
            if keep_dead_naming_sessions
                && crate::host_tui_session_record::read_tui_session_record(
                    &crate::host_daemon_paths::host_daemon_directory_paths(dir),
                )
                .is_some() =>
        {
            Ok(Judged::Kept("session_record"))
        }
        EndpointEvidence::Silent(silence) => {
            let skipped = remove_endpoint(socket, dir)?;
            Ok(Judged::Removed {
                reason: silence,
                skipped,
            })
        }
    }
}
/// senpi `stopIfStale`: a host that is no candidate at all (most run this very engine) keeps the evidence reason it
/// always had; a stale one is stopped through a stop that requires both reads to answer.
async fn stop_if_stale(
    socket: &str,
    dir: &Path,
    in_use: &'static str,
    request: &StaleEngineRequest,
) -> std::io::Result<Judged> {
    // `<agent dir>/rpc-host-daemon/<name>`.
    let agent_dir = dir.parent().and_then(Path::parent).unwrap_or(Path::new(""));
    match request.judge(socket, agent_dir).await {
        StaleEngineVerdict::Keep(
            StaleEngineKeep::StaleUnprovenOwner
            | StaleEngineKeep::StaleUnreachable
            | StaleEngineKeep::StaleNotOlder,
        ) => Ok(Judged::Kept(in_use)),
        StaleEngineVerdict::Keep(keep) => Ok(Judged::Kept(stale_keep_reason(keep))),
        StaleEngineVerdict::Stale { .. } => {
            let outcome = crate::host_stop::stop_host_with(crate::host_stop::StopHostOptions {
                socket: socket.into(),
                agent_dir: Some(agent_dir.into()),
                timeout_ms: Some(STALE_STOP_TIMEOUT_MS),
                require_answer: true,
                ..Default::default()
            })
            .await?;
            Ok(match outcome {
                crate::host_stop::StopHostOutcome::Stopped { pid } => Judged::Stopped { pid },
                // Only a host with work open is kept for its sessions; one whose owner or identity cannot be proven
                // is kept as unproven (senpi#7568).
                crate::host_stop::StopHostOutcome::Refuse {
                    reason: "sessions_live",
                }
                | crate::host_stop::StopHostOutcome::Drain(_) => Judged::Kept("stale_sessions"),
                crate::host_stop::StopHostOutcome::Refuse { .. } => {
                    Judged::Kept("stale_unproven_owner")
                }
            })
        }
    }
}
fn base_name(socket: &str) -> String {
    Path::new(socket)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}
/// Every entry beside `socket` that belongs to it: `<name>.next-*` successor binds and `<name>.shield-*`.
pub fn socket_siblings(socket: &str) -> Vec<String> {
    let name = base_name(socket);
    let Some(parent) = Path::new(socket).parent() else {
        return Vec::new();
    };
    std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|entry| {
            entry.starts_with(&format!("{name}.next-"))
                || entry.starts_with(&format!("{name}.shield-"))
        })
        .collect()
}
/// How the socket proved silent, or `None` when it did not: only a refused connect to a real socket entry and an
/// absent entry prove nobody listens; a connect that succeeds, times out or fails any other way is an answer.
#[cfg(unix)]
async fn socket_silence(socket: &str) -> Option<&'static str> {
    use std::os::unix::fs::FileTypeExt;
    let attempt = tokio::time::timeout(
        std::time::Duration::from_millis(SOCKET_PROBE_TIMEOUT_MS),
        tokio::net::UnixStream::connect(socket),
    )
    .await;
    match attempt {
        Err(_) | Ok(Ok(_)) => None,
        Ok(Err(error)) => match error.kind() {
            std::io::ErrorKind::NotFound => Some("socket_absent"),
            std::io::ErrorKind::ConnectionRefused => match std::fs::symlink_metadata(socket) {
                Ok(metadata) => metadata.file_type().is_socket().then_some("socket_refused"),
                Err(error) => {
                    (error.kind() == std::io::ErrorKind::NotFound).then_some("socket_absent")
                }
            },
            _ => None,
        },
    }
}
#[cfg(not(unix))]
async fn socket_silence(socket: &str) -> Option<&'static str> {
    win32_socket_silence(socket)
}
/// senpi `socketSilence` on win32: the pipe name includes the socket secret, so without a readable one nothing proves
/// the pipe silent (a live host may still serve it under the key whose file was lost), and the endpoint is kept as
/// `credential_unavailable`. A readable secret answers `None`: this host has no named-pipe probe yet, so the pipe is
/// assumed to have answered, which keeps the endpoint as `reachable`.
#[cfg(any(not(unix), test))]
fn win32_socket_silence(socket: &str) -> Option<&'static str> {
    let secret = crate::socket_transport::socket_secret_path(socket)
        .ok()
        .and_then(|path| crate::socket_transport::read_socket_secret(Path::new(&path)).ok());
    secret.is_none().then_some(CREDENTIAL_UNAVAILABLE)
}
/// Siblings first (a directory is not a socket's leftover and stays, reported), then the socket, the endpoint directory LAST.
fn remove_endpoint(socket: &str, dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut skipped = Vec::new();
    let parent = Path::new(socket).parent().unwrap_or(Path::new(""));
    for sibling in socket_siblings(socket) {
        let path = parent.join(sibling);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => skipped.push(path),
            Ok(_) => std::fs::remove_file(&path)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    match std::fs::remove_file(socket) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::remove_dir_all(dir)?;
    Ok(skipped)
}
/// The flat daemon directory when it holds state but no layout-2 marker: a legacy host's, never touched.
fn legacy_flat_directory(agent_dir: &Path) -> Option<PathBuf> {
    let flat = agent_dir.join("rpc-host-daemon");
    let marker = crate::host_daemon_state::parse_json(
        crate::host_daemon_state::read_file_or_undefined(&flat.join("layout.json"))
            .ok()
            .flatten()
            .as_deref(),
    );
    if marker.and_then(|marker| marker.get("layout").and_then(serde_json::Value::as_u64))
        == Some(u64::from(crate::host_daemon_paths::HOST_DAEMON_LAYOUT))
    {
        return None;
    }
    flat.join("host.pid").exists().then_some(flat)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    fn endpoint(temp: &Path, socket: &str) -> crate::host_daemon_paths::HostDaemonPaths {
        let paths = crate::host_daemon_paths::create_host_daemon_paths(socket, temp);
        crate::host_daemon_paths::create_daemon_directories(&paths).expect("daemon directories");
        std::fs::write(
            &paths.endpoint_file,
            serde_json::json!({"socket":socket}).to_string(),
        )
        .expect("endpoint file");
        paths
    }
    #[tokio::test]
    async fn a_silent_endpoint_with_no_live_generation_is_removed_directory_last() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("gone.sock").to_string_lossy().into_owned();
        let paths = endpoint(temp.path(), &socket);
        let result = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        assert_eq!(result.kept, vec![]);
        assert_eq!(result.removed.len(), 1);
        assert_eq!(result.removed[0].reason, "socket_absent");
        assert!(!paths.dir.exists());
    }
    #[tokio::test]
    async fn a_listening_socket_keeps_its_endpoint_as_reachable() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("live.sock");
        let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let paths = endpoint(temp.path(), &socket.to_string_lossy());
        let result = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        assert!(result.removed.is_empty());
        assert_eq!(result.kept[0].reason, "reachable");
        assert!(paths.dir.exists());
    }
    #[tokio::test]
    async fn a_live_generation_is_kept_and_an_unnamed_directory_is_unknown_identity() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("busy.sock").to_string_lossy().into_owned();
        let paths = endpoint(temp.path(), &socket);
        let generation = crate::host_daemon_paths::generation_paths(&paths, "g");
        crate::host_daemon_paths::create_generation_directory(&generation).unwrap();
        std::fs::write(
            &generation.pid_file,
            serde_json::json!({"pid":std::process::id(),"processStartTime":null}).to_string(),
        )
        .unwrap();
        let unnamed = temp.path().join("rpc-host-daemon").join("0123456789abcdef");
        std::fs::create_dir_all(&unnamed).unwrap();
        let result = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        let reasons = result
            .kept
            .iter()
            .map(|entry| entry.reason.as_str())
            .collect::<Vec<_>>();
        assert!(
            reasons.contains(&"live_generation") && reasons.contains(&"unknown_identity"),
            "{reasons:?}"
        );
        assert!(unnamed.exists() && paths.dir.exists());
    }
    // senpi#7564: a directory nothing names whose whole tree is past the horizon, recording no running process, is
    // removed as `identity_unknown_expired`; a fresh one stays `unknown_identity`.
    #[tokio::test]
    async fn an_expired_unnamed_directory_is_removed_and_a_fresh_one_kept() {
        let temp = tempfile::tempdir().unwrap();
        let flat = temp.path().join("rpc-host-daemon");
        let husk = flat.join("0123456789abcdef");
        let fresh = flat.join("fedcba9876543210");
        std::fs::create_dir_all(husk.join("generations")).unwrap();
        std::fs::create_dir_all(&fresh).unwrap();
        // `list_host_endpoints` lists nothing before the layout marker exists.
        std::fs::write(
            flat.join("layout.json"),
            serde_json::json!({"layout": crate::host_daemon_paths::HOST_DAEMON_LAYOUT}).to_string(),
        )
        .unwrap();
        std::fs::write(husk.join("crashes.jsonl"), "{}\n").unwrap();
        let old = std::time::SystemTime::now()
            - std::time::Duration::from_millis(crate::host_gc_husk::HUSK_HORIZON_MS + 60_000);
        for path in [
            husk.join("crashes.jsonl"),
            husk.join("generations"),
            husk.clone(),
        ] {
            std::fs::File::open(&path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let result = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        assert_eq!(
            result
                .removed
                .iter()
                .map(|entry| (entry.dir.clone(), entry.reason.as_str()))
                .collect::<Vec<_>>(),
            vec![(husk.clone(), "identity_unknown_expired")]
        );
        assert!(!husk.exists());
        assert!(fresh.exists());
        assert_eq!(result.kept[0].reason, "unknown_identity");
    }
    #[tokio::test]
    async fn kinds_narrow_a_run_and_other_endpoints_are_not_judged() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("gone.sock").to_string_lossy().into_owned();
        let paths = endpoint(temp.path(), &socket);
        let result = gc_host_endpoints(
            temp.path(),
            &HostGcOptions {
                kinds: Some(vec![EndpointKind::Tui]),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(result, HostGcResult::default());
        assert!(paths.dir.exists());
    }

    /// A fake older-engine host: the listener is inherited by a `sleep` child that owns the registration, so
    /// the public-client count reads the child's descriptors (the listener alone) and a stop signals the child,
    /// never this test process. This process serves the socket.
    #[cfg(target_os = "linux")]
    struct FakeHost {
        child: std::process::Child,
        socket: String,
        paths: crate::host_daemon_paths::HostDaemonPaths,
    }
    #[cfg(target_os = "linux")]
    impl Drop for FakeHost {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
    #[cfg(target_os = "linux")]
    async fn fake_host(temp: &Path) -> FakeHost {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let socket = temp.join("h.sock").to_string_lossy().into_owned();
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
        rustix::io::fcntl_setfd(&listener, rustix::io::FdFlags::empty()).expect("inheritable");
        let child = std::process::Command::new("sleep")
            .arg("1000")
            .spawn()
            .expect("sleep");
        rustix::io::fcntl_setfd(&listener, rustix::io::FdFlags::CLOEXEC).expect("cloexec");
        listener.set_nonblocking(true).expect("nonblocking");
        let listener = tokio::net::UnixListener::from_std(listener).expect("tokio listener");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = tokio::io::BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: serde_json::Value = serde_json::from_str(&line).expect("json");
                        let data = match request["type"].as_str() {
                            Some("get_protocol_info") => {
                                serde_json::json!({"serverVersion":"old","capabilities":[],"instanceId":"g1","engineVersion":"2000.1.1","engineOrdinal":[2000,1,1,0,0]})
                            }
                            _ => serde_json::json!({"sessions":[]}),
                        };
                        let reply = serde_json::json!({"id":request["id"],"type":"response","success":true,"data":data});
                        if write
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        let paths = endpoint(temp, &socket);
        crate::host_daemon_registration::write_host_registration(
            &paths,
            &crate::host_daemon_registration::HostRegistration {
                pid: child.id(),
                process_start_time: crate::host_reservations::read_process_start_time(child.id()),
                socket: socket.clone(),
                instance_id: "g1".into(),
                generation: 1.0,
                launch_profile_id: "profile".into(),
                build: None,
            },
        )
        .expect("registration");
        FakeHost {
            child,
            socket,
            paths,
        }
    }
    #[cfg(target_os = "linux")]
    fn judged_against(version: &str, grace_ms: f64) -> StaleEngineRequest {
        StaleEngineRequest {
            client: Some(
                maho_core::engine_build_identity::engine_build_identity_from(
                    &maho_core::engine_build_identity::EngineBuildInput {
                        version: version.into(),
                        ..Default::default()
                    },
                ),
            ),
            now: Some(Arc::new(|| 1.0e15)),
            grace_ms: Some(grace_ms),
        }
    }
    /// senpi #3268: an older-engine host with no session, reservation or client past its idle window is reported
    /// `stale_old_engine` by `status --all` and stopped by `gc`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_stale_older_engine_host_is_reported_and_stopped() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut host = fake_host(temp.path()).await;
        let request = judged_against("2999.1.1", 0.0);
        let rows = crate::host_status_all::read_all_host_status_with(
            temp.path(),
            true,
            Some(2_000),
            &request,
        )
        .await
        .expect("status");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["alive"], true, "{}", rows[0]);
        assert_eq!(rows[0]["stale_old_engine"], true);
        let result = gc_host_endpoints(
            temp.path(),
            &HostGcOptions {
                stale_engine: Some(request),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(result.kept, vec![], "{:?}", result.kept);
        assert_eq!(result.stopped.len(), 1);
        assert_eq!(result.stopped[0].pid, host.child.id());
        assert_eq!(result.stopped[0].entry.reason, "stale_old_engine");
        assert_eq!(result.to_value()["stopped"][0]["pid"], host.child.id());
        let status = host.child.wait().expect("wait");
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        assert!(
            host.paths.dir.exists(),
            "a stop never removes the directory"
        );
    }
    /// The same engine is no candidate (kept with its evidence reason); a host inside its idle window plus the
    /// grace is kept as `stale_young`; without the option nothing running is judged.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn hosts_that_are_not_stale_keep_their_reason() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut host = fake_host(temp.path()).await;
        for (request, reason) in [
            (judged_against("2000.1.1", 0.0), "live_generation"),
            (judged_against("2999.1.1", 1.0e16), "stale_young"),
        ] {
            let rows = crate::host_status_all::read_all_host_status_with(
                temp.path(),
                true,
                Some(2_000),
                &request,
            )
            .await
            .expect("status");
            assert_eq!(rows[0]["stale_old_engine"], false);
            let result = gc_host_endpoints(
                temp.path(),
                &HostGcOptions {
                    stale_engine: Some(request),
                    ..Default::default()
                },
            )
            .await;
            assert!(result.stopped.is_empty());
            assert_eq!(result.kept.len(), 1);
            assert_eq!(result.kept[0].reason, reason);
            assert!(result.to_value().get("stopped").is_none());
        }
        let plain = gc_host_endpoints(temp.path(), &HostGcOptions::default()).await;
        assert_eq!(plain.kept[0].reason, "live_generation");
        assert!(
            host.child.try_wait().expect("try_wait").is_none(),
            "the host still runs"
        );
        assert_eq!(host.socket, plain.kept[0].socket.clone().expect("socket"));
    }
}

/// senpi#4293 (sisyphuslabs/omo-desktop-app#4199, design test 7): on win32 the pipe name derives from the socket
/// secret, so an unreadable or invalid secret proves nothing about whether a host still serves the pipe and gc keeps
/// the endpoint. The win32 probe and the evidence rule are platform independent, so every host runs these.
#[cfg(test)]
mod credential_tests {
    use super::*;

    fn dead_endpoint(temp: &Path) -> (String, crate::host_daemon_paths::HostDaemonPaths) {
        let socket = temp.join("gone.sock").to_string_lossy().into_owned();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(&socket, temp);
        crate::host_daemon_paths::create_daemon_directories(&paths).expect("daemon directories");
        (socket, paths)
    }

    async fn win32_probe(candidate: String) -> Option<&'static str> {
        win32_socket_silence(&candidate)
    }

    fn in_use(evidence: EndpointEvidence) -> Option<&'static str> {
        match evidence {
            EndpointEvidence::InUse(reason) => Some(reason),
            EndpointEvidence::Silent(_) => None,
        }
    }

    // Guards `if silence == CREDENTIAL_UNAVAILABLE` in `endpoint_in_use_by`: without it an unreadable secret reads as
    // silence and a live win32 host's endpoint directory is deleted.
    #[tokio::test]
    async fn an_otherwise_dead_endpoint_whose_secret_cannot_be_read_is_kept() {
        for (label, content) in [
            ("missing", None),
            ("empty", Some(Vec::new())),
            ("short", Some(vec![1u8; 8])),
            ("long", Some(vec![1u8; 33])),
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            let (socket, paths) = dead_endpoint(temp.path());
            if let Some(bytes) = content {
                let secret =
                    crate::socket_transport::socket_secret_path(&socket).expect("secret path");
                std::fs::write(secret, bytes).expect("secret file");
            }
            let evidence = endpoint_in_use_by(&socket, &paths, win32_probe).await;
            assert_eq!(in_use(evidence), Some("credential_unavailable"), "{label}");
        }
    }

    #[tokio::test]
    async fn a_readable_secret_answers_reachable_because_the_pipe_is_not_probed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (socket, paths) = dead_endpoint(temp.path());
        let secret = crate::socket_transport::socket_secret_path(&socket).expect("secret path");
        crate::socket_transport::create_socket_secret(Path::new(&secret)).expect("secret");
        let evidence = endpoint_in_use_by(&socket, &paths, win32_probe).await;
        assert_eq!(in_use(evidence), Some("reachable"));
    }

    // Guards the successor loop: a `.next-*` bind whose secret cannot be read keeps the endpoint as well, and one
    // that answers keeps it as reachable, while silent successors leave the endpoint silent.
    #[tokio::test]
    async fn a_successor_bind_is_judged_the_same_way() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (socket, paths) = dead_endpoint(temp.path());
        std::fs::write(format!("{socket}.next-g1"), "").expect("successor entry");
        let by_successor = |successor: Option<&'static str>| {
            move |candidate: String| async move {
                if candidate.ends_with(".next-g1") {
                    successor
                } else {
                    Some("socket_absent")
                }
            }
        };
        let unreadable =
            endpoint_in_use_by(&socket, &paths, by_successor(Some(CREDENTIAL_UNAVAILABLE))).await;
        assert_eq!(in_use(unreadable), Some("credential_unavailable"));
        let answering = endpoint_in_use_by(&socket, &paths, by_successor(None)).await;
        assert_eq!(in_use(answering), Some("reachable"));
        let silent =
            endpoint_in_use_by(&socket, &paths, by_successor(Some("socket_refused"))).await;
        assert!(matches!(silent, EndpointEvidence::Silent("socket_absent")));
    }

    // Guards `in_use != CREDENTIAL_UNAVAILABLE` in `judge_evidence`: an endpoint kept for its unreadable secret is
    // never handed to the stale-engine judgement, which could stop a host whose pipe was never probed.
    #[tokio::test]
    async fn an_unreadable_secret_and_a_live_claim_are_kept_without_judging_the_engine() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (socket, _paths) = dead_endpoint(temp.path());
        let request = StaleEngineRequest::default();
        for reason in [CREDENTIAL_UNAVAILABLE, "live_claim"] {
            let judged = judge_evidence(
                &socket,
                temp.path(),
                EndpointEvidence::InUse(reason),
                Some(&request),
                false,
            )
            .await;
            assert!(matches!(judged, Ok(Judged::Kept(kept)) if kept == reason));
        }
    }
}
