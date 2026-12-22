//! The thread tools' client for every endpoint an agent directory holds.
//!
//! Upstream counterpart: `thread/live-surface.ts`. The wire client is the `RpcTransport` seam: this
//! module owns the surface logic (which endpoint is dialed, which session a command names, which
//! refusal a reply means), and the transport owns the socket.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::adapter::{
    BoxFuture, EndpointLiveness, GatewayEndpointPort, GatewayEndpointRef, ReleaseSessionReply,
};
use super::address_book::{AddressBookHost, DiskSession, HostListSessions, read_disk_session};
use super::attachment_fence::{FenceOutcome, RpcTransport, fenced_command};
use super::endpoint_controls::{
    LEGACY_TUI_COMMANDS as TUI_READ_COMMANDS, accepted_controls, control_commands,
    tui_commands_from,
};
use super::endpoint_registry::{
    EndpointKind as RegistryEndpointKind, RegistryEndpoint, control_socket_secret_path,
};
use super::gateway_replies::{release_reply, wake_reply};
use super::host_view::{SessionCommandPort, ThreadHost, ThreadHostSession, ThreadHostView};
use super::local_read_failure::is_host_timeout;
use super::store_ops::parse_rfc3339_millis;
use super::thread_state::holder_version;
use super::tui_turn::{TUI_TURN_TTL_MS, read_tui_turn};
use super::types::GatewayEndpointKind;

pub const REQUEST_TIMEOUT_MS: u64 = 60_000;
/// Budget for one endpoint's `list_sessions` while enumerating: one hung shard must not stall every call.
pub const ENDPOINT_LIST_TIMEOUT_MS: u64 = 10_000;
/// A terminal answers from the user's own process: a suspended or busy one costs a listing at most this long.
pub const TUI_REQUEST_TIMEOUT_MS: u64 = 1_500;
/// How long one `host status --all` enumeration is reused before the engine is asked again.
pub const HOST_ENDPOINTS_CACHE_TTL_MS: i64 = 5_000;
pub const HOST_STATUS_ALL_ARGS: [&str; 5] =
    ["host", "status", "--all", "--include-workers", "--json"];

/// The commands any terminal control endpoint answers, an older one included.
pub const LEGACY_TUI_COMMANDS: [&str; 5] = [
    "list_sessions",
    "get_messages",
    "get_state",
    "get_protocol_info",
    "release_session",
];

/// One endpoint row of `host status --all --include-workers --json`, reduced to what addressing reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEndpointReport {
    pub socket: Option<String>,
    pub reachable: bool,
    pub session_paths: Vec<String>,
    pub endpoint_kind: Option<GatewayEndpointKind>,
    pub alive: Option<bool>,
    pub reason: Option<String>,
}

fn strings_at(rows: Option<&Value>, field: &str) -> Vec<String> {
    rows.and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get(field)?.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn owner_session_path(owner: Option<&Value>) -> Vec<String> {
    owner
        .and_then(|owner| owner.get("session"))
        .and_then(|session| session.get("path"))
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(|path| vec![path.to_owned()])
        .unwrap_or_default()
}

/// Reads the one JSON line `host status --all` prints; anything without an `endpoints` array cannot enumerate.
pub fn parse_host_status_all(stdout: &str) -> Option<Vec<HostEndpointReport>> {
    let line = stdout
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())?;
    let parsed: Value = serde_json::from_str(line).ok()?;
    let endpoints = parsed.get("endpoints")?.as_array()?;
    Some(
        endpoints
            .iter()
            .filter_map(|endpoint| {
                endpoint.as_object()?;
                let mut session_paths = strings_at(endpoint.get("session_rows"), "session_path");
                session_paths.extend(strings_at(endpoint.get("claims"), "session_path"));
                session_paths.extend(owner_session_path(endpoint.get("owner")));
                session_paths.sort();
                session_paths.dedup();
                Some(HostEndpointReport {
                    socket: endpoint
                        .get("socket")
                        .and_then(Value::as_str)
                        .filter(|socket| !socket.is_empty())
                        .map(str::to_owned),
                    reachable: endpoint
                        .get("reachable")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    session_paths,
                    endpoint_kind: match endpoint.get("endpoint_kind").and_then(Value::as_str) {
                        Some("tui") => Some(GatewayEndpointKind::Tui),
                        Some("rpc_host") => Some(GatewayEndpointKind::RpcHost),
                        _ => None,
                    },
                    alive: endpoint.get("alive").and_then(Value::as_bool),
                    reason: endpoint
                        .get("reason")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                })
            })
            .collect(),
    )
}

/// The frame a command's `data`, or the failure its reply names.
pub fn data_record(frame: &Value, command: &str) -> Result<Map<String, Value>, String> {
    let success = frame.get("success").and_then(Value::as_bool);
    let error = frame.get("error").and_then(Value::as_str);
    if success == Some(false)
        && command == "set_thinking_level"
        && error.is_some_and(|error| {
            error.starts_with("Thinking level ")
                && error.ends_with(" is not supported by the active model.")
        })
    {
        return Err(format!(
            "thinking_level_unsupported:{}",
            error.unwrap_or_default()
        ));
    }
    if success == Some(false) && error == Some("unsupported") {
        return Err(format!("unsupported:{command}"));
    }
    // An engine from before senpi's archived flag answers set_session_archived as a command it does not know.
    if success == Some(false)
        && command == "set_session_archived"
        && (frame.get("errorCode").and_then(Value::as_str) == Some("unknown_command")
            || error.is_some_and(|error| {
                error == "unknown_command" || error.starts_with("Unknown command:")
            }))
    {
        return Err(format!("unsupported:{command}"));
    }
    if success == Some(true)
        && frame.get("data").is_none()
        && matches!(
            command,
            "set_session_name" | "set_thinking_level" | "set_session_archived"
        )
    {
        return Ok(Map::new());
    }
    if success == Some(false) && matches!(command, "get_entries" | "get_messages") {
        let raw_code = frame
            .get("errorCode")
            .and_then(Value::as_str)
            .or(error)
            .unwrap_or_default();
        if command == "get_entries"
            && matches!(raw_code, "unknown_command" | "unknown_type" | "unsupported")
        {
            return Err("unsupported:get_entries".to_owned());
        }
        let safe_code = if raw_code == "thread RPC request timed out" {
            "request_timeout"
        } else if !raw_code.is_empty()
            && raw_code
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            raw_code
        } else {
            ""
        };
        return Err(format!(
            "local_read_failure:{safe_code}:Thread transcript RPC refused"
        ));
    }
    match frame.get("data").and_then(Value::as_object) {
        Some(data) if success == Some(true) => Ok(data.clone()),
        _ => Err(format!(
            "thread RPC request failed: {}",
            frame
                .get("error")
                .map_or_else(|| frame.to_string(), Value::to_string)
        )),
    }
}

/// The verdict of one endpoint's liveness.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndpointVerdict {
    pub alive: Option<bool>,
    pub reason: Option<String>,
}

/// What the surface knows about one endpoint, as the last enumeration said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KnownEndpoint {
    pub socket: String,
    pub paths: Vec<String>,
    /// Registry directories whose `reservations/` claims are read when the endpoint does not answer.
    pub claim_dirs: Vec<String>,
    pub kind: Option<GatewayEndpointKind>,
    pub verdict: EndpointVerdict,
}

/// One answered enumeration: the endpoints it found and the instant its cache window closes.
/// Shared by every surface over one agent dir through the injected map, so a session that a
/// delivery just created reuses the listing another session took inside the window (#12989).
pub struct SharedEnumeration {
    expires_at: i64,
    result: Vec<KnownEndpoint>,
}

/// The surface's view over one agent dir: it enumerates every endpoint once per cache window and
/// shares that enumeration with every surface over the same agent dir.
pub struct LiveThreadSurface {
    legacy: String,
    transport: Arc<dyn RpcTransport>,
    status_all: Arc<dyn Fn() -> Option<Vec<HostEndpointReport>> + Send + Sync>,
    registry: Arc<dyn Fn() -> Vec<RegistryEndpoint> + Send + Sync>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    enumerations: Arc<Mutex<BTreeMap<String, SharedEnumeration>>>,
    kinds: Mutex<BTreeMap<String, GatewayEndpointKind>>,
    on_tui_failure: Arc<dyn Fn(&str) + Send + Sync>,
    tui_failures: Arc<Mutex<BTreeMap<String, String>>>,
}

pub struct LiveThreadSurfaceOptions {
    pub socket: String,
    pub transport: Arc<dyn RpcTransport>,
    /// Replaces the engine CLI enumeration; a test answers it without spawning anything.
    pub status_all: Option<Arc<dyn Fn() -> Option<Vec<HostEndpointReport>> + Send + Sync>>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// Shared enumeration map; surfaces agreeing on agent dir + legacy socket share one entry.
    pub enumerations: Option<Arc<Mutex<BTreeMap<String, SharedEnumeration>>>>,
    pub registry: Option<Arc<dyn Fn() -> Vec<RegistryEndpoint> + Send + Sync>>,
}

/// The thread tools' client: it never starts or replaces a host.
impl LiveThreadSurface {
    pub fn new(options: LiveThreadSurfaceOptions) -> Self {
        let now = options.now.unwrap_or_else(|| {
            Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis() as i64)
                    .unwrap_or(0)
            })
        });
        let enumerations = options
            .enumerations
            .unwrap_or_else(|| Arc::new(Mutex::new(BTreeMap::new())));
        Self {
            legacy: options.socket,
            transport: options.transport,
            status_all: options.status_all.unwrap_or_else(|| Arc::new(|| None)),
            // The registry is read only when a caller supplies its reader (the engine side reads
            // this device's agent dir); a surface built without one lists the report alone.
            registry: options.registry.unwrap_or_else(|| Arc::new(Vec::new)),
            now,
            enumerations,
            kinds: Mutex::new(BTreeMap::new()),
            on_tui_failure: Arc::new(maho_ext_api::diagnostic),
            tui_failures: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    pub fn with_on_tui_failure(mut self, callback: Arc<dyn Fn(&str) + Send + Sync>) -> Self {
        self.on_tui_failure = callback;
        self
    }

    pub fn socket(&self) -> &str {
        &self.legacy
    }

    fn kind_of(&self, socket: &str) -> GatewayEndpointKind {
        self.kinds
            .lock()
            .ok()
            .and_then(|kinds| kinds.get(socket).copied())
            .unwrap_or(GatewayEndpointKind::RpcHost)
    }

    fn set_kind(&self, socket: &str, kind: GatewayEndpointKind) {
        if let Ok(mut kinds) = self.kinds.lock() {
            kinds.insert(socket.to_owned(), kind);
        }
    }

    /// Build the list of known endpoints from the status-all report and the on-disk registry: the
    /// report says what the engine sees, and the registry adds every endpoint that bound a socket
    /// even when the engine does not report it — the host shards and terminals `listView` must list.
    /// A registry directory also holds the session claims read from disk when its endpoint does not
    /// answer (#13452).
    fn enumerate_endpoints(
        &self,
        reports: Option<Vec<HostEndpointReport>>,
        recorded: Vec<RegistryEndpoint>,
    ) -> Vec<KnownEndpoint> {
        let mut found: Vec<KnownEndpoint> = reports
            .unwrap_or_default()
            .into_iter()
            .filter_map(|report| {
                Some(KnownEndpoint {
                    socket: report.socket?,
                    paths: report.session_paths,
                    claim_dirs: Vec::new(),
                    kind: report.endpoint_kind,
                    verdict: EndpointVerdict {
                        alive: report.alive,
                        reason: report.reason,
                    },
                })
            })
            .collect();

        for entry in recorded {
            let Some(socket) = entry.socket else {
                continue;
            };
            match found.iter().position(|known| known.socket == socket) {
                Some(index) => found[index].claim_dirs.push(entry.dir),
                None => found.push(KnownEndpoint {
                    socket,
                    paths: Vec::new(),
                    claim_dirs: vec![entry.dir],
                    kind: Some(match entry.endpoint_kind {
                        RegistryEndpointKind::Tui => GatewayEndpointKind::Tui,
                        RegistryEndpointKind::RpcHost => GatewayEndpointKind::RpcHost,
                    }),
                    verdict: EndpointVerdict::default(),
                }),
            }
        }
        for endpoint in &mut found {
            endpoint.claim_dirs.sort();
            endpoint.claim_dirs.dedup();
        }

        // The legacy endpoint is always listed first; a report that already names it keeps its
        // session files, kind and liveness verdict.
        let mut rest: Vec<KnownEndpoint> = Vec::with_capacity(found.len());
        let mut legacy: Option<KnownEndpoint> = None;
        for endpoint in found {
            if legacy.is_none() && endpoint.socket == self.legacy {
                legacy = Some(endpoint);
            } else {
                rest.push(endpoint);
            }
        }
        let mut result = Vec::with_capacity(rest.len() + 1);
        result.push(legacy.unwrap_or_else(|| KnownEndpoint {
            socket: self.legacy.clone(),
            ..KnownEndpoint::default()
        }));
        result.extend(rest);
        result
    }

    /// The shared enumeration: an entry still inside its cache window is returned as it was
    /// recorded, so surfaces over one agent dir ask the engine and the registry once per window
    /// (#12989). A stale or absent entry is enumerated here; the enumeration is synchronous
    /// (the registry read and the `host status --all` callback), so no caller ever observes a
    /// half-finished one.
    pub fn known_endpoints(&self) -> Vec<KnownEndpoint> {
        // The legacy socket names the agent dir a surface enumerates (one process serves one agent
        // dir), so surfaces over the same dir share one entry in the injected map (#12989).
        let key = self.legacy.clone();
        let current = (self.now)();
        if let Some(cached) = self
            .enumerations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .filter(|entry| entry.expires_at > current)
        {
            return cached.result.clone();
        }
        let reports = (self.status_all)();
        let recorded = (self.registry)();
        let found = self.enumerate_endpoints(reports, recorded);
        {
            // A socket this enumeration no longer reports has retired: its remembered kind is dropped
            // so a later socket on the same path is classified by what it is now (#17223). The legacy
            // socket keeps its kind whether or not this enumeration named it.
            let mut kinds = self
                .kinds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for endpoint in &found {
                if let Some(kind) = &endpoint.kind {
                    kinds.insert(endpoint.socket.clone(), *kind);
                }
            }
            let active: BTreeSet<String> = found
                .iter()
                .map(|endpoint| endpoint.socket.clone())
                .collect();
            kinds.retain(|socket, _| socket == &self.legacy || active.contains(socket));
        }
        {
            // The enumeration map is shared process-wide, one key per agent dir: expired keys are swept
            // before the refreshed one is written so the map does not grow with every dir ever listed (#17223).
            let mut enumerations = self
                .enumerations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            enumerations.retain(|candidate, entry| candidate == &key || entry.expires_at > current);
            enumerations.insert(
                key,
                SharedEnumeration {
                    expires_at: current + HOST_ENDPOINTS_CACHE_TTL_MS,
                    result: found.clone(),
                },
            );
        }
        found
    }

    pub fn call(
        &self,
        socket: &str,
        command: Value,
        durable_session_id: Option<&str>,
    ) -> BoxFuture<Result<Value, String>> {
        self.transport
            .request(socket, command, durable_session_id.map(str::to_owned))
    }

    /// One request under the attachment fence, with a terminal's secret and command set honored.
    fn fenced(
        &self,
        socket: &str,
        command: Value,
        durable_session_id: Option<&str>,
    ) -> BoxFuture<Result<Value, String>> {
        let socket = socket.to_owned();
        let kind = self.kind_of(&socket);
        let transport = self.transport.clone();
        let durable = durable_session_id.map(str::to_owned);
        let capabilities: std::collections::BTreeSet<String> = [
            "attach_session",
            "release_attachment",
            "release_caller_aware",
        ]
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
        Box::pin(async move {
            if kind == GatewayEndpointKind::Tui {
                let command_type = command
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if !LEGACY_TUI_COMMANDS.contains(&command_type.as_str()) {
                    return Err(format!("unsupported:{command_type}"));
                }
                return transport.request(&socket, command, None).await;
            }
            let send_command = command.clone();
            let send_transport = transport.clone();
            let send_socket = socket.clone();
            let send = move || send_transport.request(&send_socket, send_command.clone(), None);
            match fenced_command(
                transport.as_ref(),
                &socket,
                command,
                &capabilities,
                durable.as_deref(),
                &send,
            )
            .await?
            {
                FenceOutcome::Ran(frame) | FenceOutcome::Refused(frame) => Ok(frame),
                FenceOutcome::Failed(error) => Err(error),
            }
        })
    }

    fn call_on(
        &self,
        socket: &str,
        command: &str,
        data: Value,
        durable_session_id: Option<&str>,
    ) -> BoxFuture<Result<Value, String>> {
        let mut frame = data;
        if let Some(object) = frame.as_object_mut() {
            object.insert("type".into(), Value::String(command.to_owned()));
        }
        let command_name = command.to_owned();
        let pending = self.fenced(socket, frame, durable_session_id);
        Box::pin(async move {
            let frame = pending.await?;
            let data = data_record(&frame, &command_name)?;
            Ok(Value::Object(data))
        })
    }

    /// The routing id of a host session, looked up in that host's own listing when the endpoint has none.
    pub fn routing_id_of(
        &self,
        endpoint: &GatewayEndpointRef,
    ) -> BoxFuture<Result<Option<String>, String>> {
        if let Some(routing_id) = &endpoint.routing_id {
            let routing_id = routing_id.clone();
            return Box::pin(async move { Ok(Some(routing_id)) });
        }
        let socket = endpoint.socket.clone();
        let durable_id = endpoint.durable_session_id.clone();
        let listing = self.call_on(
            &socket,
            "list_sessions",
            serde_json::json!({ "observe": true }),
            None,
        );
        Box::pin(async move {
            let data = listing.await?;
            let sessions = data
                .get("sessions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(sessions.into_iter().find_map(|session| {
                let durable = session.get("durableSessionId").and_then(Value::as_str);
                let status = session.get("status").and_then(Value::as_str);
                (durable == Some(durable_id.as_str()) && status != Some("closed"))
                    .then(|| {
                        session
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .flatten()
            }))
        })
    }

    /// The gateway's sender port. A delivery is announced with `wake` only, never `prompt`.
    pub fn gateway(&self) -> GatewayEndpointPort {
        let surface = Arc::new(SurfaceHandle {
            transport: self.transport.clone(),
        });
        let wake_surface = surface.clone();
        let release_surface = surface.clone();
        let liveness_surface = surface;
        GatewayEndpointPort {
            wake: Arc::new(move |endpoint, delivery_ids| {
                let surface = wake_surface.clone();
                Box::pin(async move {
                    let session_id = if endpoint.kind == GatewayEndpointKind::RpcHost {
                        surface.routing_id_of(&endpoint).await.ok().flatten()
                    } else {
                        None
                    };
                    if endpoint.kind == GatewayEndpointKind::RpcHost && session_id.is_none() {
                        return super::adapter::GatewayWakeReply::unroutable_no_live_session();
                    }
                    let mut command =
                        serde_json::json!({ "type": "wake", "delivery_ids": delivery_ids });
                    if let Some(session_id) = session_id
                        && let Some(object) = command.as_object_mut()
                    {
                        object.insert("sessionId".into(), Value::String(session_id));
                    }
                    match surface
                        .fenced(
                            &endpoint.socket,
                            command,
                            Some(&endpoint.durable_session_id),
                        )
                        .await
                    {
                        Ok(frame) => wake_reply(&frame),
                        Err(_) => super::adapter::GatewayWakeReply::unroutable_no_live_session(),
                    }
                })
            }),
            release_session: Some(Arc::new(move |endpoint, request| {
                let surface = release_surface.clone();
                Box::pin(async move {
                    if endpoint.kind != GatewayEndpointKind::RpcHost {
                        return ReleaseSessionReply::Failure {
                            error: "unsupported".to_owned(),
                            error_data: None,
                        };
                    }
                    let session_id = match surface.routing_id_of(&endpoint).await {
                        Ok(Some(session_id)) => session_id,
                        _ => {
                            return ReleaseSessionReply::Failure {
                                error: "unknown_session".to_owned(),
                                error_data: None,
                            };
                        }
                    };
                    let command = serde_json::json!({ "type": "release_session", "sessionId": session_id, "reason": request.reason, "interrupt": request.interrupt, "force": request.force });
                    match surface
                        .fenced(
                            &endpoint.socket,
                            command,
                            Some(&endpoint.durable_session_id),
                        )
                        .await
                    {
                        Ok(frame) => release_reply(&frame),
                        Err(error) => ReleaseSessionReply::Failure {
                            error,
                            error_data: None,
                        },
                    }
                })
            })),
            classify_liveness: Some(Arc::new(move |endpoint| {
                let surface = liveness_surface.clone();
                Box::pin(async move {
                    match surface
                        .call_on(
                            &endpoint.socket,
                            "get_protocol_info",
                            serde_json::json!({ "observe": true }),
                            None,
                        )
                        .await
                    {
                        Ok(_) => EndpointLiveness::Routable,
                        Err(error) if error.starts_with("device_unavailable:") => {
                            EndpointLiveness::Dead
                        }
                        Err(_) => EndpointLiveness::LiveUnresponsive,
                    }
                })
            })),
        }
    }

    /// The owner of one durable id, listed exactly as a listing lists it.
    pub fn list_target(
        &self,
        durable_id: &str,
        endpoint: &GatewayEndpointRef,
    ) -> BoxFuture<Result<Vec<Value>, String>> {
        self.set_kind(&endpoint.socket, endpoint.kind);
        let socket = endpoint.socket.clone();
        let durable_id = durable_id.to_owned();
        let listing = self.call_on(
            &socket,
            "list_sessions",
            serde_json::json!({ "observe": true }),
            None,
        );
        Box::pin(async move {
            let data = listing.await?;
            let sessions = data
                .get("sessions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(sessions
                .into_iter()
                .filter(|session| {
                    let durable = session
                        .get("durableSessionId")
                        .and_then(Value::as_str)
                        .or_else(|| session.get("sessionId").and_then(Value::as_str));
                    durable == Some(durable_id.as_str())
                        && session.get("status").and_then(Value::as_str) != Some("closed")
                })
                .collect())
        })
    }

    /// Opens a thread on the legacy endpoint and reads the session list back, so the reply carries the
    /// durable id and the name the address book keys entries by.
    pub fn open_session(
        &self,
        params: Value,
        name: Option<&str>,
    ) -> BoxFuture<Result<Value, String>> {
        let socket = self.legacy.clone();
        let name = name.map(str::to_owned);
        let transport = self.transport.clone();
        Box::pin(async move {
            let mut command = params;
            if let Some(object) = command.as_object_mut() {
                object.insert("type".into(), Value::String("open_session".into()));
                object.insert("retain_on_disconnect".into(), Value::Bool(true));
            }
            // Upstream `requestFrame` sends `set_session_name` on the connection `open_session`
            // opened, so the host has attached the caller by the time the naming command arrives.
            let name = name.filter(|name| !name.trim().is_empty());
            let name_for_closure = name.clone();
            let transport_for_closure = transport.clone();
            let socket_for_closure = socket.clone();
            let frame = transport
                .clone()
                .conversation(
                    &socket,
                    command,
                    None,
                    Arc::new(move |reply, request| {
                        let name = name_for_closure.clone();
                        let transport_for_naming = transport_for_closure.clone();
                        let socket_for_naming = socket_for_closure.clone();
                        Box::pin(async move {
                            let Some(name) = name else {
                                return Ok(());
                            };
                            let opened = match data_record(&reply, "open_session") {
                                Ok(opened) => opened,
                                Err(_) => return Ok(()),
                            };
                            let routing_id = opened
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let naming = request(serde_json::json!({
                                "type": "set_session_name",
                                "sessionId": routing_id,
                                "name": name,
                            }))
                            .await;
                            if naming.is_err() {
                                let _ = transport_for_naming
                                    .request(
                                        &socket_for_naming,
                                        serde_json::json!({
                                            "type": "set_session_name",
                                            "sessionId": routing_id,
                                            "name": name,
                                        }),
                                        None,
                                    )
                                    .await;
                            }
                            Ok(())
                        })
                    }),
                )
                .await?;
            let mut opened = data_record(&frame, "open_session")?;
            let routing_id = opened
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let listing = transport
                .clone()
                .request(
                    &socket,
                    serde_json::json!({ "type": "list_sessions", "observe": true }),
                    None,
                )
                .await?;
            let listed = data_record(&listing, "list_sessions")?;
            let sessions = listed
                .get("sessions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if let Some(session) = sessions.into_iter().find(|session| {
                session.get("sessionId").and_then(Value::as_str) == Some(routing_id.as_str())
            }) && let Some(object) = session.as_object()
            {
                for (key, value) in object {
                    opened.insert(key.clone(), value.clone());
                }
            }
            opened.insert("sessionId".into(), Value::String(routing_id));
            opened.insert("socket".into(), Value::String(socket));
            opened.insert("endpoint_kind".into(), Value::String("rpc_host".into()));
            Ok(Value::Object(opened))
        })
    }
}

/// One endpoint's part of a host view.
struct ListedEndpoint {
    socket: String,
    failed: bool,
    sessions: Vec<ThreadHostSession>,
    host: AddressBookHost,
    disk: Vec<DiskSession>,
}

#[derive(Clone)]
struct ListEndpointContext {
    transport: Arc<dyn RpcTransport>,
    legacy: String,
    now_ms: i64,
    tui_failures: Arc<Mutex<BTreeMap<String, String>>>,
    on_tui_failure: Arc<dyn Fn(&str) + Send + Sync>,
}

fn warn_tui_failure_once(
    tui_failures: &Mutex<BTreeMap<String, String>>,
    on_tui_failure: &(dyn Fn(&str) + Send + Sync),
    socket: &str,
    reason: &str,
) {
    let should_warn = {
        let mut recorded = tui_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if recorded.get(socket).map(String::as_str) == Some(reason) {
            false
        } else {
            recorded.insert(socket.to_owned(), reason.to_owned());
            true
        }
    };
    if !should_warn {
        return;
    }
    let mut hasher = Sha256::new();
    hasher.update(socket.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    let host_hash = &hex[..16];
    let verdict = if reason == "live_unresponsive" {
        "host_not_answering"
    } else {
        reason
    };
    let message = format!(
        "thread tui: host={host_hash} verdict={verdict} reason={reason} probe_ms={TUI_REQUEST_TIMEOUT_MS} turn_ttl_ms={TUI_TURN_TTL_MS}"
    );
    on_tui_failure(&message);
}

/// One endpoint's observing `list_sessions`; a terminal also says which session controls it takes. A dead endpoint is
/// an address-book host carrying its failure, plus the sessions its report still claims, read from their files.
async fn list_endpoint(
    ctx: ListEndpointContext,
    endpoint: KnownEndpoint,
    kind: GatewayEndpointKind,
) -> ListedEndpoint {
    let legacy = endpoint.socket == ctx.legacy;
    let degraded = |error: String, alive: Option<bool>, reason: Option<String>| {
        // A session held by a terminal or a task-host shard can be absent from `list_sessions`: its
        // file is the record of its threads when the endpoint does not answer. Complete the disk list
        // with the claims its registry directory still holds (#13452).
        let mut disk_paths = endpoint.paths.clone();
        for dir in &endpoint.claim_dirs {
            disk_paths.extend(crate::thread::endpoint_registry::claimed_session_paths(dir));
        }
        disk_paths.sort();
        disk_paths.dedup();
        ListedEndpoint {
            socket: endpoint.socket.clone(),
            failed: true,
            sessions: Vec::new(),
            host: AddressBookHost {
                socket: endpoint.socket.clone(),
                list_sessions: Some(HostListSessions::failed(error)),
                endpoint_kind: Some(kind),
                alive,
                reason,
                legacy,
            },
            disk: disk_paths
                .iter()
                .filter_map(|path| {
                    read_disk_session(std::path::Path::new(path), Some(endpoint.socket.as_str()))
                })
                .collect(),
        }
    };

    let data = if kind == GatewayEndpointKind::Tui {
        // A negative engine probe is already a full socket attempt. Only the independent turn
        // proof can supersede a timeout, never an explicit dead verdict.
        let probed = endpoint.verdict.alive == Some(false);
        if probed && endpoint.verdict.reason.as_deref() == Some("dead") {
            warn_tui_failure_once(
                ctx.tui_failures.as_ref(),
                ctx.on_tui_failure.as_ref(),
                &endpoint.socket,
                "dead",
            );
            return degraded("dead".to_owned(), Some(false), Some("dead".to_owned()));
        }
        let listing = if probed {
            None
        } else {
            match ctx
                .transport
                .request(
                    &endpoint.socket,
                    serde_json::json!({ "type": "list_sessions", "observe": true }),
                    None,
                )
                .await
                .and_then(|frame| data_record(&frame, "list_sessions"))
            {
                Ok(data) => Some(data),
                Err(err) if is_host_timeout(&err) => None,
                Err(err) => {
                    let reason = endpoint.verdict.reason.as_deref();
                    if let Some(reason) = reason {
                        warn_tui_failure_once(
                            ctx.tui_failures.as_ref(),
                            ctx.on_tui_failure.as_ref(),
                            &endpoint.socket,
                            reason,
                        );
                    }
                    return degraded(err, Some(false), reason.map(str::to_owned));
                }
            }
        };
        match listing {
            Some(data) => data,
            None => {
                if let Some(mut session) = read_tui_turn(&endpoint.socket, ctx.now_ms, |sock| {
                    std::fs::read(control_socket_secret_path(sock)).ok()
                }) {
                    if session.durable_session_id.is_none() {
                        session.durable_session_id = Some(session.session_id.clone());
                    }
                    session.controls = accepted_controls(GatewayEndpointKind::Tui, None);
                    ctx.tui_failures
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&endpoint.socket);
                    let host_sessions = vec![session.host_session()];
                    return ListedEndpoint {
                        socket: endpoint.socket.clone(),
                        failed: false,
                        host: AddressBookHost {
                            socket: endpoint.socket.clone(),
                            list_sessions: Some(HostListSessions::ok(host_sessions)),
                            endpoint_kind: Some(kind),
                            alive: Some(true),
                            reason: None,
                            legacy,
                        },
                        sessions: vec![session],
                        disk: Vec::new(),
                    };
                }
                let reason = endpoint
                    .verdict
                    .reason
                    .as_deref()
                    .unwrap_or("live_unresponsive");
                warn_tui_failure_once(
                    ctx.tui_failures.as_ref(),
                    ctx.on_tui_failure.as_ref(),
                    &endpoint.socket,
                    reason,
                );
                return degraded(
                    "thread RPC request timed out".to_owned(),
                    Some(false),
                    Some(reason.to_owned()),
                );
            }
        }
    } else {
        match ctx
            .transport
            .request(
                &endpoint.socket,
                serde_json::json!({ "type": "list_sessions", "observe": true }),
                None,
            )
            .await
            .and_then(|frame| data_record(&frame, "list_sessions"))
        {
            Ok(data) => data,
            Err(error) => {
                return degraded(
                    error,
                    endpoint.verdict.alive,
                    endpoint.verdict.reason.clone(),
                );
            }
        }
    };

    let protocol = ctx
        .transport
        .request(
            &endpoint.socket,
            serde_json::json!({ "type": "get_protocol_info", "observe": true }),
            None,
        )
        .await
        .and_then(|frame| data_record(&frame, "get_protocol_info"))
        .ok()
        .map(Value::Object);
    // omo-relay-spec #314: the engine's own version when the key is present, the legacy serverVersion only when it is
    // absent; either one only when it is a holder version.
    let engine_version = protocol.as_ref().and_then(|info| {
        holder_version(
            info.get("engineVersion")
                .or_else(|| info.get("serverVersion")),
        )
    });
    let controls = if kind == GatewayEndpointKind::Tui {
        accepted_controls(kind, Some(&tui_commands_from(protocol.as_ref())))
    } else {
        accepted_controls(kind, None)
    };
    let sessions: Vec<ThreadHostSession> = data
        .get("sessions")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    ThreadHostSession::from_listing(row, &endpoint.socket, kind, &controls)
                })
                .map(|mut session| {
                    if engine_version.is_some() {
                        session.engine_version = engine_version.clone();
                    }
                    if kind == GatewayEndpointKind::Tui && session.durable_session_id.is_none() {
                        session.durable_session_id = Some(session.session_id.clone());
                    }
                    session
                })
                .collect()
        })
        .unwrap_or_default();
    if kind == GatewayEndpointKind::Tui {
        ctx.tui_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&endpoint.socket);
    }
    // A host lists its parked sessions as `dormant: true` rows: it keeps only a wake handle for them,
    // so they are not live engine sessions and come back as disk sessions instead (#16767).
    let (parked, live): (Vec<ThreadHostSession>, Vec<ThreadHostSession>) =
        sessions.into_iter().partition(|session| session.dormant);
    let disk = parked_files(&parked, &endpoint.socket);
    ListedEndpoint {
        socket: endpoint.socket.clone(),
        failed: false,
        host: AddressBookHost {
            socket: endpoint.socket.clone(),
            list_sessions: Some(HostListSessions::ok(
                live.iter().map(ThreadHostSession::host_session).collect(),
            )),
            endpoint_kind: Some(kind),
            alive: Some(true),
            reason: None,
            legacy,
        },
        sessions: live,
        disk,
    }
}

/// The parked sessions a host lists as `dormant: true` rows, as disk sessions (#16767). A row that carries
/// its durable id and a valid creation time is built from the row; otherwise the session file is read, and
/// kept only when its durable id matches the row's (or the row names none).
fn parked_files(sessions: &[ThreadHostSession], socket: &str) -> Vec<DiskSession> {
    let mut disk = Vec::new();
    for session in sessions {
        if !session.dormant {
            continue;
        }
        let Some(path) = session
            .session_path
            .as_deref()
            .filter(|path| !path.is_empty())
        else {
            continue;
        };
        let durable_id = session
            .durable_session_id
            .as_deref()
            .filter(|id| !id.is_empty());
        if let (Some(durable_id), Some(created_at), Some(updated_at)) = (
            durable_id,
            session.created_at.as_deref().filter(|at| !at.is_empty()),
            session.updated_at.as_deref().filter(|at| !at.is_empty()),
        ) && let (Some(created), Some(updated)) = (
            parse_rfc3339_millis(created_at),
            parse_rfc3339_millis(updated_at),
        ) && created <= updated
        {
            disk.push(DiskSession {
                durable_id: durable_id.to_owned(),
                name: session.name.clone(),
                cwd: session.cwd.clone(),
                created_at: created_at.to_owned(),
                updated_at: Some(updated_at.to_owned()),
                session_path: path.to_owned(),
                source_host: Some(socket.to_owned()),
                first_user_text: None,
                archived: session.archived,
            });
            continue;
        }
        if let Some(stored) = read_disk_session(std::path::Path::new(path), Some(socket))
            && durable_id.is_none_or(|durable_id| durable_id == stored.durable_id)
        {
            disk.push(stored);
        }
    }
    disk
}

/// The command channel to the endpoint that listed one session. A host session's records go under the attachment
/// fence; a terminal takes only the commands its session controls name, and any other is `unsupported:<command>`
/// before anything is sent.
struct LiveSessionPort {
    transport: Arc<dyn RpcTransport>,
    socket: String,
    kind: GatewayEndpointKind,
    durable_session_id: String,
    terminal_commands: std::collections::BTreeSet<String>,
}

impl SessionCommandPort for LiveSessionPort {
    fn send(&self, command: Value) -> BoxFuture<Result<Value, String>> {
        if self.kind == GatewayEndpointKind::Tui {
            let command_type = command
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if !self.terminal_commands.contains(&command_type) {
                return Box::pin(async move { Err(format!("unsupported:{command_type}")) });
            }
            return self.transport.request(&self.socket, command, None);
        }
        SurfaceHandle {
            transport: self.transport.clone(),
        }
        .fenced(
            &self.socket,
            command,
            Some(self.durable_session_id.as_str()),
        )
    }
}

impl ThreadHost for LiveThreadSurface {
    /// Every known endpoint listed at once. When no endpoint answers, the first failure (the legacy endpoint first) is
    /// the view's failure, `device_unavailable:<socket>`.
    fn list_view(&self) -> BoxFuture<Result<ThreadHostView, String>> {
        let endpoints = self.known_endpoints();
        let kinds: Vec<GatewayEndpointKind> = endpoints
            .iter()
            .map(|endpoint| {
                if let Some(kind) = endpoint.kind {
                    self.set_kind(&endpoint.socket, kind);
                }
                endpoint
                    .kind
                    .unwrap_or_else(|| self.kind_of(&endpoint.socket))
            })
            .collect();
        let active_sockets: BTreeSet<String> = endpoints
            .iter()
            .map(|endpoint| endpoint.socket.clone())
            .collect();
        let ctx = ListEndpointContext {
            transport: self.transport.clone(),
            legacy: self.legacy.clone(),
            now_ms: (self.now)(),
            tui_failures: self.tui_failures.clone(),
            on_tui_failure: self.on_tui_failure.clone(),
        };
        Box::pin(async move {
            let listed = futures::future::join_all(
                endpoints
                    .into_iter()
                    .zip(kinds)
                    .map(|(endpoint, kind)| list_endpoint(ctx.clone(), endpoint, kind)),
            )
            .await;
            ctx.tui_failures
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|socket, _| active_sockets.contains(socket));
            if let Some(first) = listed.first()
                && listed.iter().all(|endpoint| endpoint.failed)
            {
                return Err(format!("device_unavailable:{}", first.socket));
            }
            let mut view = ThreadHostView::default();
            for endpoint in listed {
                view.sessions.extend(endpoint.sessions);
                view.hosts.push(endpoint.host);
                view.disk.extend(endpoint.disk);
            }
            Ok(view)
        })
    }

    fn open_host_session(
        &self,
        params: Value,
        name: Option<String>,
    ) -> BoxFuture<Result<ThreadHostSession, String>> {
        let opening = self.open_session(params, name.as_deref());
        let socket = self.legacy.clone();
        Box::pin(async move {
            let opened = opening.await?;
            let controls = accepted_controls(GatewayEndpointKind::RpcHost, None);
            ThreadHostSession::from_listing(
                &opened,
                &socket,
                GatewayEndpointKind::RpcHost,
                &controls,
            )
            .ok_or_else(|| "open_session answered no session".to_owned())
        })
    }

    fn capabilities(&self) -> BoxFuture<Result<Vec<String>, String>> {
        let transport = self.transport.clone();
        let socket = self.legacy.clone();
        Box::pin(async move {
            let frame = transport
                .request(
                    &socket,
                    serde_json::json!({ "type": "get_protocol_info", "observe": true }),
                    None,
                )
                .await?;
            let info = data_record(&frame, "get_protocol_info")?;
            Ok(info
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|names| {
                    names
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<String>>()
                })
                .unwrap_or_default())
        })
    }

    fn session_port(&self, session: &ThreadHostSession) -> Arc<dyn SessionCommandPort> {
        let mut terminal_commands: std::collections::BTreeSet<String> = TUI_READ_COMMANDS
            .iter()
            .map(|command| (*command).to_owned())
            .collect();
        for control in &session.controls {
            terminal_commands.extend(
                control_commands(control)
                    .iter()
                    .map(|command| (*command).to_owned()),
            );
        }
        Arc::new(LiveSessionPort {
            transport: self.transport.clone(),
            socket: session.socket.clone(),
            kind: session.endpoint_kind,
            durable_session_id: session.thread_id().to_owned(),
            terminal_commands,
        })
    }
}

/// The parts a gateway port needs after the surface is boxed.
struct SurfaceHandle {
    transport: Arc<dyn RpcTransport>,
}

impl SurfaceHandle {
    fn fenced(
        &self,
        socket: &str,
        command: Value,
        durable_session_id: Option<&str>,
    ) -> BoxFuture<Result<Value, String>> {
        let socket = socket.to_owned();
        let transport = self.transport.clone();
        let durable = durable_session_id.map(str::to_owned);
        let capabilities: std::collections::BTreeSet<String> = [
            "attach_session",
            "release_attachment",
            "release_caller_aware",
        ]
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
        Box::pin(async move {
            let send_command = command.clone();
            let send_transport = transport.clone();
            let send_socket = socket.clone();
            let send = move || send_transport.request(&send_socket, send_command.clone(), None);
            match fenced_command(
                transport.as_ref(),
                &socket,
                command,
                &capabilities,
                durable.as_deref(),
                &send,
            )
            .await?
            {
                FenceOutcome::Ran(frame) | FenceOutcome::Refused(frame) => Ok(frame),
                FenceOutcome::Failed(error) => Err(error),
            }
        })
    }

    fn call_on(
        &self,
        socket: &str,
        command: &str,
        data: Value,
        durable_session_id: Option<&str>,
    ) -> BoxFuture<Result<Value, String>> {
        let mut frame = data;
        if let Some(object) = frame.as_object_mut() {
            object.insert("type".into(), Value::String(command.to_owned()));
        }
        let command_name = command.to_owned();
        let pending = self.fenced(socket, frame, durable_session_id);
        Box::pin(async move {
            let frame = pending.await?;
            let data = data_record(&frame, &command_name)?;
            Ok(Value::Object(data))
        })
    }

    fn routing_id_of(
        &self,
        endpoint: &GatewayEndpointRef,
    ) -> BoxFuture<Result<Option<String>, String>> {
        if let Some(routing_id) = &endpoint.routing_id {
            let routing_id = routing_id.clone();
            return Box::pin(async move { Ok(Some(routing_id)) });
        }
        let socket = endpoint.socket.clone();
        let durable_id = endpoint.durable_session_id.clone();
        let listing = self.call_on(
            &socket,
            "list_sessions",
            serde_json::json!({ "observe": true }),
            None,
        );
        Box::pin(async move {
            let data = listing.await?;
            let sessions = data
                .get("sessions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(sessions.into_iter().find_map(|session| {
                let durable = session.get("durableSessionId").and_then(Value::as_str);
                (durable == Some(durable_id.as_str())
                    && session.get("status").and_then(Value::as_str) != Some("closed"))
                .then(|| {
                    session
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .flatten()
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_json_line_of_host_status_all_is_read() {
        let stdout = "warning: legacy engine\n{\"endpoints\":[{\"socket\":\"/run/i-1.sock\",\"reachable\":true,\"session_rows\":[{\"session_path\":\"/s/a.jsonl\"}],\"endpoint_kind\":\"rpc_host\",\"alive\":true}]}\n";
        let reports = parse_host_status_all(stdout).expect("reports");
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].socket.as_deref(), Some("/run/i-1.sock"));
        assert_eq!(reports[0].session_paths, vec!["/s/a.jsonl".to_owned()]);
        assert!(parse_host_status_all("not json").is_none());
        assert!(parse_host_status_all("{\"endpoints\": 3}").is_none());
    }

    #[test]
    fn an_unsupported_command_and_an_unsupported_thinking_level_keep_their_codes() {
        assert_eq!(
            data_record(
                &serde_json::json!({ "success": false, "error": "unsupported" }),
                "prompt"
            ),
            Err("unsupported:prompt".to_owned())
        );
        assert_eq!(
            data_record(&serde_json::json!({ "success": false, "error": "Thinking level max is not supported by the active model." }), "set_thinking_level"),
            Err("thinking_level_unsupported:Thinking level max is not supported by the active model.".to_owned())
        );
        assert!(data_record(&serde_json::json!({ "success": true }), "set_session_name").is_ok());
    }

    #[test]
    fn data_record_maps_transcript_refusals_without_leaking_diagnostics() {
        assert_eq!(
            data_record(
                &serde_json::json!({ "success": false, "error": "unsupported" }),
                "get_entries"
            ),
            Err("unsupported:get_entries".to_owned())
        );
        assert_eq!(
            data_record(
                &serde_json::json!({ "success": false, "errorCode": "unsupported", "error": "private diagnostic" }),
                "get_entries"
            ),
            Err("unsupported:get_entries".to_owned())
        );
        assert_eq!(
            data_record(
                &serde_json::json!({ "success": false, "errorCode": "unknown_command", "error": "Unknown command: get_entries" }),
                "get_entries"
            ),
            Err("unsupported:get_entries".to_owned())
        );
        assert_eq!(
            data_record(
                &serde_json::json!({ "success": false, "errorCode": "unknown_type" }),
                "get_entries"
            ),
            Err("unsupported:get_entries".to_owned())
        );
        let busy = data_record(
            &serde_json::json!({ "success": false, "errorCode": "host_busy", "error": "private diagnostic" }),
            "get_entries",
        )
        .expect_err("host_busy error");
        assert_eq!(
            busy,
            "local_read_failure:host_busy:Thread transcript RPC refused"
        );
        assert!(!busy.contains("private diagnostic"));

        let prose_only = data_record(
            &serde_json::json!({ "success": false, "error": "private diagnostic" }),
            "get_messages",
        )
        .expect_err("prose error");
        assert_eq!(
            prose_only,
            "local_read_failure::Thread transcript RPC refused"
        );
        assert!(!prose_only.contains("private diagnostic"));

        let timeout = data_record(
            &serde_json::json!({ "success": false, "error": "thread RPC request timed out" }),
            "get_messages",
        )
        .expect_err("timeout error");
        assert_eq!(
            timeout,
            "local_read_failure:request_timeout:Thread transcript RPC refused"
        );
    }

    struct FakeTransport {
        legacy: String,
        dialed: Mutex<Vec<(String, String)>>,
        tui_list_reply: Mutex<Result<Value, String>>,
    }

    impl FakeTransport {
        fn new(legacy: &str, tui_list_reply: Result<Value, String>) -> Self {
            Self {
                legacy: legacy.to_owned(),
                dialed: Mutex::new(Vec::new()),
                tui_list_reply: Mutex::new(tui_list_reply),
            }
        }

        fn set_tui_list_reply(&self, reply: Result<Value, String>) {
            *self
                .tui_list_reply
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = reply;
        }

        fn dialed(&self) -> Vec<(String, String)> {
            self.dialed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    impl RpcTransport for FakeTransport {
        fn request(
            &self,
            socket: &str,
            command: Value,
            _durable_session_id: Option<String>,
        ) -> BoxFuture<Result<Value, String>> {
            let command_type = command
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            self.dialed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((socket.to_owned(), command_type.clone()));
            let reply = if socket == self.legacy {
                if command_type == "list_sessions" {
                    Ok(serde_json::json!({ "success": true, "data": { "sessions": [] } }))
                } else {
                    Ok(serde_json::json!({ "success": true, "data": {} }))
                }
            } else if command_type == "list_sessions" {
                self.tui_list_reply
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            } else {
                Ok(serde_json::json!({ "success": true, "data": {} }))
            };
            Box::pin(async move { reply })
        }
    }

    #[test]
    fn tui_failure_diagnostics_dedup_clear_on_recovery_and_prune_on_retirement() {
        let legacy = "/run/rpc.sock";
        let tui = "/run/t-0123456789abcdef.sock";
        let clock = Arc::new(Mutex::new(1_000_i64));
        let reports = Arc::new(Mutex::new(vec![HostEndpointReport {
            socket: Some(tui.to_owned()),
            reachable: false,
            session_paths: Vec::new(),
            endpoint_kind: Some(GatewayEndpointKind::Tui),
            alive: Some(false),
            reason: Some("dead".to_owned()),
        }]));
        let warnings = Arc::new(Mutex::new(Vec::<String>::new()));
        let transport = Arc::new(FakeTransport::new(
            legacy,
            Err("thread RPC request timed out".to_owned()),
        ));
        let clock_ref = clock.clone();
        let reports_ref = reports.clone();
        let warnings_ref = warnings.clone();
        let surface = LiveThreadSurface::new(LiveThreadSurfaceOptions {
            socket: legacy.to_owned(),
            transport: transport.clone(),
            status_all: Some(Arc::new(move || {
                Some(
                    reports_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone(),
                )
            })),
            now: Some(Arc::new(move || {
                *clock_ref
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })),
            enumerations: None,
            registry: None,
        })
        .with_on_tui_failure(Arc::new(move |message| {
            warnings_ref
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message.to_owned());
        }));

        // Probed dead TUI warns once, never dials, and dedups repeated listings.
        let first = futures::executor::block_on(surface.list_view()).expect("first view");
        let tui_host = first
            .hosts
            .iter()
            .find(|host| host.socket == tui)
            .expect("tui host");
        assert_eq!(tui_host.alive, Some(false));
        assert_eq!(tui_host.reason.as_deref(), Some("dead"));
        assert!(!transport.dialed().iter().any(|(sock, _)| sock == tui));

        *clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
        let _ = futures::executor::block_on(surface.list_view()).expect("second view");
        let seen = warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].contains("verdict=dead"));
        assert!(seen[0].contains("reason=dead"));
        assert!(seen[0].contains(&format!("probe_ms={TUI_REQUEST_TIMEOUT_MS}")));
        assert!(seen[0].contains(&format!("turn_ttl_ms={TUI_TURN_TTL_MS}")));
        assert!(!seen[0].contains(tui));

        // Switching verdict to live_unresponsive emits host_not_answering once.
        reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[0]
            .reason = Some("live_unresponsive".to_owned());
        *clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
        let unresp = futures::executor::block_on(surface.list_view()).expect("unresponsive view");
        let tui_host = unresp
            .hosts
            .iter()
            .find(|host| host.socket == tui)
            .expect("tui host");
        assert_eq!(tui_host.alive, Some(false));
        assert_eq!(tui_host.reason.as_deref(), Some("live_unresponsive"));
        assert_eq!(
            tui_host
                .list_sessions
                .as_ref()
                .and_then(|listing| listing.error.as_deref()),
            Some("thread RPC request timed out")
        );
        let seen = warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(seen.len(), 2);
        assert!(seen[1].contains("verdict=host_not_answering"));
        assert!(seen[1].contains("reason=live_unresponsive"));
        assert!(!seen[1].contains(tui));

        // Dial recovery clears the failure entry and fills durable_session_id from session_id.
        reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[0]
            .alive = Some(true);
        reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[0]
            .reason = None;
        transport.set_tui_list_reply(Ok(serde_json::json!({
            "success": true,
            "data": { "sessions": [{ "sessionId": "dur-tui", "cwd": "/work", "activity": "idle" }] }
        })));
        *clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
        let recovered = futures::executor::block_on(surface.list_view()).expect("recovered view");
        let tui_session = recovered
            .sessions
            .iter()
            .find(|session| session.socket == tui)
            .expect("recovered tui session");
        assert_eq!(tui_session.durable_session_id.as_deref(), Some("dur-tui"));

        // Subsequent timeout warns again because recovery cleared tui_failures.
        transport.set_tui_list_reply(Err("thread RPC request timed out".to_owned()));
        *clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
        let _ = futures::executor::block_on(surface.list_view()).expect("timed out again");
        assert_eq!(
            warnings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            3
        );

        // Retiring the TUI socket prunes tui_failures so a future appearance warns afresh.
        reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        *clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
        let _ = futures::executor::block_on(surface.list_view()).expect("retired view");
        reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(HostEndpointReport {
                socket: Some(tui.to_owned()),
                reachable: false,
                session_paths: Vec::new(),
                endpoint_kind: Some(GatewayEndpointKind::Tui),
                alive: Some(false),
                reason: Some("live_unresponsive".to_owned()),
            });
        *clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
        let _ = futures::executor::block_on(surface.list_view()).expect("reappeared view");
        assert_eq!(
            warnings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            4
        );
    }

    #[cfg(unix)]
    #[test]
    fn tui_heartbeat_overrides_probed_and_timed_out_listings() {
        use std::os::unix::net::UnixListener;

        use crate::thread::tui_turn::{TuiTurnPublisher, TuiTurnSession};

        let dir = tempfile::tempdir().expect("tempdir");
        let legacy = dir.path().join("rpc.sock").to_string_lossy().into_owned();
        let tui = dir
            .path()
            .join("t-0123456789abcdef.sock")
            .to_string_lossy()
            .into_owned();
        let _listener = UnixListener::bind(&tui).expect("bind tui socket");
        std::fs::write(control_socket_secret_path(&tui), [7u8; 32]).expect("write secret");
        let publisher = TuiTurnPublisher::new(
            tui.clone(),
            TuiTurnSession {
                durable_id: "busy-tui".to_owned(),
                session_path: Arc::new(|| Some("/sessions/busy.jsonl".to_owned())),
                cwd: "/work".to_owned(),
            },
            Arc::new(|_| {}),
        );
        publisher.publish();
        let raw = std::fs::read_to_string(format!("{tui}.turn")).expect("turn file");
        let at = serde_json::from_str::<Value>(&raw[65..])
            .expect("turn payload")
            .get("at")
            .and_then(Value::as_i64)
            .expect("at");

        let clock = Arc::new(Mutex::new(at));
        let reports = Arc::new(Mutex::new(vec![HostEndpointReport {
            socket: Some(tui.clone()),
            reachable: false,
            session_paths: Vec::new(),
            endpoint_kind: Some(GatewayEndpointKind::Tui),
            alive: Some(false),
            reason: Some("live_unresponsive".to_owned()),
        }]));
        let warnings = Arc::new(Mutex::new(Vec::<String>::new()));
        let transport = Arc::new(FakeTransport::new(
            &legacy,
            Err("thread RPC request timed out".to_owned()),
        ));
        let clock_ref = clock.clone();
        let reports_ref = reports.clone();
        let warnings_ref = warnings.clone();
        let surface = LiveThreadSurface::new(LiveThreadSurfaceOptions {
            socket: legacy,
            transport: transport.clone(),
            status_all: Some(Arc::new(move || {
                Some(
                    reports_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone(),
                )
            })),
            now: Some(Arc::new(move || {
                *clock_ref
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })),
            enumerations: None,
            registry: None,
        })
        .with_on_tui_failure(Arc::new(move |message| {
            warnings_ref
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message.to_owned());
        }));

        // Probed negative verdict is superseded by a fresh turn heartbeat without dialing.
        let probed_view = futures::executor::block_on(surface.list_view()).expect("probed view");
        let session = probed_view
            .sessions
            .iter()
            .find(|session| session.socket == tui)
            .expect("tui heartbeat session");
        assert_eq!(session.session_id, "busy-tui");
        assert_eq!(session.durable_session_id.as_deref(), Some("busy-tui"));
        assert_eq!(session.activity.as_deref(), Some("running"));
        assert_eq!(
            session.controls,
            accepted_controls(GatewayEndpointKind::Tui, None)
        );
        let tui_host = probed_view
            .hosts
            .iter()
            .find(|host| host.socket == tui)
            .expect("tui host");
        assert_eq!(tui_host.alive, Some(true));
        assert_eq!(tui_host.reason, None);
        assert!(!transport.dialed().iter().any(|(sock, _)| sock == &tui));
        assert!(
            warnings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );

        // Direct dial timeout also falls back to the fresh turn heartbeat.
        reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[0]
            .alive = None;
        reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[0]
            .reason = None;
        *clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
        let timeout_view = futures::executor::block_on(surface.list_view()).expect("timeout view");
        let session = timeout_view
            .sessions
            .iter()
            .find(|session| session.socket == tui)
            .expect("fallback session");
        assert_eq!(session.durable_session_id.as_deref(), Some("busy-tui"));
        assert!(
            transport
                .dialed()
                .iter()
                .any(|(sock, cmd)| sock == &tui && cmd == "list_sessions")
        );
        assert!(
            !transport
                .dialed()
                .iter()
                .any(|(sock, cmd)| sock == &tui && cmd == "get_protocol_info")
        );

        // Removing the heartbeat causes timeout to degrade and emit one warning.
        publisher.stop();
        *clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
        let degraded_view =
            futures::executor::block_on(surface.list_view()).expect("degraded view");
        assert!(
            !degraded_view
                .sessions
                .iter()
                .any(|session| session.socket == tui)
        );
        let tui_host = degraded_view
            .hosts
            .iter()
            .find(|host| host.socket == tui)
            .expect("degraded host");
        assert_eq!(tui_host.alive, Some(false));
        assert_eq!(tui_host.reason.as_deref(), Some("live_unresponsive"));
        let seen = warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].contains("verdict=host_not_answering"));
    }
}
