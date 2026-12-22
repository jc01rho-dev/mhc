//! Ported from upstream `thread/live-surface-endpoints.test.ts` and the enumeration cache/cost tests:
//! the native surface enumerates the registry and lists every host shard and tui endpoint, reuses one
//! enumeration per cache window, and reads a dead endpoint's claimed sessions from their files.
//! No sleeps: the injected clock and the registry/status-all fakes decide every timing fact.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures::executor::block_on;
use maho_omo_gateway::thread::adapter::{
    AdmitResult, BoxFuture, ExternalAdmissionKind, GatewayEndpointPort, RuntimePhase,
    SessionAdmissionGate, SessionRuntimePort,
};
use maho_omo_gateway::thread::attachment_fence::RpcTransport;
use maho_omo_gateway::thread::component::{
    GatewayThreadComponent, GatewayThreadComponentOptions, create_gateway_thread_component,
};
use maho_omo_gateway::thread::endpoint_registry::{
    EndpointIdentitySource, EndpointKind, RegistryEndpoint,
};
use maho_omo_gateway::thread::engine::GatewayResolution;
use maho_omo_gateway::thread::errors::thread_tool_failure;
use maho_omo_gateway::thread::host_view::{ThreadHost, ThreadHostView};
use maho_omo_gateway::thread::live_surface::{
    HOST_ENDPOINTS_CACHE_TTL_MS, HostEndpointReport, LiveThreadSurface, LiveThreadSurfaceOptions,
    SharedEnumeration,
};
use maho_omo_gateway::thread::store::{GatewayStoreOptions, create_gateway_store};
use maho_omo_gateway::thread::types::{AdmissionLedger, GatewayEndpointKind, Provenance};
use serde_json::{Value, json};
use tempfile::tempdir;

const LEGACY: &str = "/run/rpc.sock";
const SHARD: &str = "/run/i-0123456789abcdef.sock";
const TUI: &str = "/run/t-0123456789abcdef.sock";

type StatusAll = Arc<dyn Fn() -> Option<Vec<HostEndpointReport>> + Send + Sync>;
type Registry = Arc<dyn Fn() -> Vec<RegistryEndpoint> + Send + Sync>;

/// An in-memory endpoint host: one `list_sessions` answer per socket, plus the sockets that refuse
/// the request (dead endpoints). Every dial is recorded.
#[derive(Default)]
struct FakeHost {
    sessions: Mutex<BTreeMap<String, Value>>,
    failing: Mutex<BTreeSet<String>>,
    dialed: Mutex<Vec<String>>,
}

impl FakeHost {
    fn with_sessions(sessions: Vec<(String, Value)>) -> Self {
        Self {
            sessions: Mutex::new(sessions.into_iter().collect()),
            failing: Mutex::default(),
            dialed: Mutex::default(),
        }
    }

    fn failing(self, socket: &str) -> Self {
        self.failing
            .lock()
            .expect("failing endpoints")
            .insert(socket.to_owned());
        self
    }

    fn dialed(&self) -> Vec<String> {
        self.dialed.lock().expect("dialed sockets").clone()
    }
}

impl RpcTransport for FakeHost {
    fn request(
        &self,
        socket: &str,
        command: Value,
        _durable_session_id: Option<String>,
    ) -> BoxFuture<Result<Value, String>> {
        self.dialed
            .lock()
            .expect("dialed sockets")
            .push(socket.to_owned());
        if self
            .failing
            .lock()
            .expect("failing endpoints")
            .contains(socket)
        {
            let error = format!("device_unavailable:{socket}");
            return Box::pin(async move { Err(error) });
        }
        let answer = if command["type"].as_str() == Some("list_sessions") {
            let sessions = self
                .sessions
                .lock()
                .expect("endpoint sessions")
                .get(socket)
                .cloned()
                .unwrap_or_else(|| json!([]));
            json!({ "success": true, "data": { "sessions": sessions } })
        } else {
            json!({ "success": true, "data": {} })
        };
        Box::pin(async move { Ok(answer) })
    }
}

fn status_all_of(reports: Vec<HostEndpointReport>) -> StatusAll {
    Arc::new(move || Some(reports.clone()))
}

fn registry_of(entries: Vec<RegistryEndpoint>) -> Registry {
    Arc::new(move || entries.clone())
}

fn surface(
    transport: Arc<dyn RpcTransport>,
    registry: Vec<RegistryEndpoint>,
    status_all: Option<Vec<HostEndpointReport>>,
) -> LiveThreadSurface {
    LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: LEGACY.to_owned(),
        transport,
        status_all: status_all.map(status_all_of),
        now: None,
        enumerations: None,
        registry: Some(registry_of(registry)),
    })
}

/// A surface over `socket` whose clock and status-all answer the test controls directly.
fn clocked_surface(
    socket: &str,
    transport: Arc<dyn RpcTransport>,
    status_all: StatusAll,
    clock: &Arc<Mutex<i64>>,
) -> LiveThreadSurface {
    let now = clock.clone();
    LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: socket.to_owned(),
        transport,
        status_all: Some(status_all),
        now: Some(Arc::new(move || *now.lock().expect("clock"))),
        enumerations: None,
        registry: Some(registry_of(Vec::new())),
    })
}

fn host_kind(view: &ThreadHostView, socket: &str) -> Option<GatewayEndpointKind> {
    view.hosts
        .iter()
        .find(|host| host.socket == socket)
        .and_then(|host| host.endpoint_kind)
}

fn registry_endpoint(socket: &str, dir: &str, kind: GatewayEndpointKind) -> RegistryEndpoint {
    RegistryEndpoint {
        socket: Some(socket.to_owned()),
        dir: dir.to_owned(),
        identity: EndpointIdentitySource::Endpoint,
        endpoint_kind: match kind {
            GatewayEndpointKind::Tui => EndpointKind::Tui,
            GatewayEndpointKind::RpcHost => EndpointKind::RpcHost,
        },
        registry_version: Some(2),
    }
}

fn session_row(id: &str, path: &str) -> Value {
    json!({
        "sessionId": id,
        "durableSessionId": id,
        "sessionPath": path,
        "cwd": "/work",
        "status": "open",
    })
}

fn dormant_row(id: &str, path: &str) -> Value {
    json!({
        "sessionId": id,
        "durableSessionId": id,
        "sessionPath": path,
        "cwd": "/work",
        "status": "open",
        "dormant": true,
    })
}

fn write_session_file(path: &Path, durable_id: &str) {
    let text = format!(
        "{{\"type\":\"session\",\"id\":\"{durable_id}\",\"cwd\":\"/work\",\"timestamp\":\"2026-11-12T10:00:00.000Z\"}}\n{{\"type\":\"message\",\"timestamp\":\"2026-11-12T10:01:00.000Z\",\"message\":{{\"role\":\"user\",\"content\":\"hello\"}}}}\n"
    );
    fs::write(path, text).expect("session file");
}

#[test]
fn a_dormant_host_row_is_listed_from_disk_not_as_a_live_session() {
    let dir = tempdir().unwrap();
    let parked_path = dir.path().join("parked.jsonl");
    write_session_file(&parked_path, "dur-parked");
    let times_row = json!({
        "sessionId": "rpc-parked-times",
        "durableSessionId": "dur-parked-times",
        "sessionPath": parked_path.to_str().unwrap(),
        "cwd": "/work",
        "status": "open",
        "dormant": true,
        "createdAt": "2026-11-01T00:00:00.000Z",
        "updatedAt": "2026-11-02T00:00:00.000Z",
    });
    let host = Arc::new(FakeHost::with_sessions(vec![(
        LEGACY.to_owned(),
        json!([
            session_row("dur-live", "/sessions/live.jsonl"),
            dormant_row("dur-parked", parked_path.to_str().unwrap()),
            times_row,
        ]),
    )]));
    let surface = surface(host.clone(), Vec::new(), None);
    let view = block_on(surface.list_view()).expect("list_view");

    // Only the live row stays a live session, and the host's own listing carries only that row.
    assert_eq!(
        view.sessions
            .iter()
            .map(|session| session.durable_session_id.as_deref())
            .collect::<Vec<Option<&str>>>(),
        [Some("dur-live")]
    );
    let listed = view.hosts[0].list_sessions.as_ref().expect("list_sessions");
    assert_eq!(
        listed
            .sessions
            .iter()
            .map(|session| session.session_id.as_str())
            .collect::<Vec<&str>>(),
        ["dur-live"]
    );

    // The dormant row with no file times is read from its file; the one with file times is built
    // from the row, keeping its creation time.
    let from_file = view
        .disk
        .iter()
        .find(|session| {
            session.session_path == parked_path.to_str().unwrap()
                && session.created_at == "2026-11-12T10:00:00.000Z"
        })
        .expect("parked disk session read from file");
    assert_eq!(from_file.durable_id, "dur-parked");
    assert_eq!(
        from_file.updated_at.as_deref(),
        Some("2026-11-12T10:01:00.000Z")
    );
    assert_eq!(from_file.source_host.as_deref(), Some(LEGACY));
    let from_row = view
        .disk
        .iter()
        .find(|session| session.durable_id == "dur-parked-times")
        .expect("parked disk session built from the row");
    assert_eq!(from_row.created_at, "2026-11-01T00:00:00.000Z");
    assert_eq!(
        from_row.updated_at.as_deref(),
        Some("2026-11-02T00:00:00.000Z")
    );
    assert_eq!(from_row.source_host.as_deref(), Some(LEGACY));

    // `list_threads` must expose healthy dormant (parked) rows from `view.disk` as `inactive` even
    // when the directory scan is empty (e.g. truncated by `LIST_DISK_LIMIT` or separate path).
    let listed = maho_omo_gateway::thread::read_ops::list_threads(
        &view,
        "2026-11-12T10:02:00.000Z",
        "/work",
        &maho_omo_gateway::thread::read_ops::ScannedSessions {
            sessions: Vec::new(),
            unread: Vec::new(),
        },
        false,
        None,
        None,
    );
    for dormant_id in ["dur-parked", "dur-parked-times"] {
        let row = listed
            .threads
            .iter()
            .find(|row| row.thread == dormant_id)
            .unwrap_or_else(|| panic!("dormant row {dormant_id} missing from list_threads"));
        assert_eq!(
            row.state,
            maho_omo_gateway::thread::contracts_state::ThreadState::Inactive,
            "{dormant_id} must be listed inactive"
        );
    }
}

#[test]
fn a_registry_endpoint_is_listed_alongside_the_legacy_host() {
    let host = Arc::new(FakeHost::with_sessions(vec![
        (
            LEGACY.to_owned(),
            json!([session_row("dur-legacy", "/sessions/legacy.jsonl")]),
        ),
        (
            SHARD.to_owned(),
            json!([session_row("dur-shard", "/sessions/shard.jsonl")]),
        ),
    ]));
    let surface = surface(
        host.clone(),
        vec![registry_endpoint(
            SHARD,
            "/registry/i-1",
            GatewayEndpointKind::RpcHost,
        )],
        None,
    );
    let view = block_on(surface.list_view()).expect("list_view");

    assert_eq!(
        view.sessions
            .iter()
            .map(|session| session.socket.as_str())
            .collect::<Vec<&str>>(),
        [LEGACY, SHARD]
    );
    assert_eq!(view.hosts.len(), 2);
    assert!(host.dialed().contains(&SHARD.to_owned()));
}

#[test]
fn a_tui_endpoint_is_listed_live_from_its_control_socket() {
    let host = Arc::new(FakeHost::with_sessions(vec![(
        TUI.to_owned(),
        json!([session_row("dur-tui", "/sessions/tui.jsonl")]),
    )]));
    let surface = surface(
        host.clone(),
        vec![registry_endpoint(
            TUI,
            "/registry/t-1",
            GatewayEndpointKind::Tui,
        )],
        None,
    );
    let view = block_on(surface.list_view()).expect("list_view");

    let tui = view
        .sessions
        .iter()
        .find(|session| session.socket == TUI)
        .expect("tui session");
    assert_eq!(tui.endpoint_kind, GatewayEndpointKind::Tui);
    assert!(host.dialed().contains(&TUI.to_owned()));
}

#[test]
fn a_dead_shard_lists_its_claimed_session_files_from_disk() {
    let dir = tempdir().unwrap();
    let session_path = dir.path().join("shard.jsonl");
    write_session_file(&session_path, "dur-shard");
    let claims = dir.path().join("reservations");
    fs::create_dir_all(&claims).unwrap();
    fs::write(
        claims.join("a0000000000000000.json"),
        json!({ "sessionPath": session_path.to_str().unwrap() }).to_string(),
    )
    .unwrap();

    let host = Arc::new(
        FakeHost::with_sessions(vec![(
            LEGACY.to_owned(),
            json!([session_row("dur-legacy", "/sessions/legacy.jsonl")]),
        )])
        .failing(SHARD),
    );
    let surface = surface(
        host.clone(),
        vec![RegistryEndpoint {
            socket: Some(SHARD.to_owned()),
            dir: dir.path().to_str().unwrap().to_owned(),
            identity: EndpointIdentitySource::Endpoint,
            endpoint_kind: EndpointKind::RpcHost,
            registry_version: Some(2),
        }],
        None,
    );
    let view = block_on(surface.list_view()).expect("list_view");

    // The shard was dialled and refused; its session is still listed, read from the file its
    // registry directory claims (#13452).
    assert!(host.dialed().contains(&SHARD.to_owned()));
    let disk = view
        .disk
        .iter()
        .find(|session| session.durable_id == "dur-shard")
        .expect("claimed disk session");
    assert_eq!(disk.source_host.as_deref(), Some(SHARD));
}

#[test]
fn an_enumeration_is_reused_inside_the_cache_window_and_repeated_after_it() {
    let clock = Arc::new(Mutex::new(1_000_i64));
    let registry_calls = Arc::new(Mutex::new(0_usize));
    let calls = registry_calls.clone();
    let now = clock.clone();
    let surface = LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: LEGACY.to_owned(),
        transport: Arc::new(FakeHost::default()),
        status_all: None,
        now: Some(Arc::new(move || *now.lock().unwrap())),
        enumerations: None,
        registry: Some(Arc::new(move || {
            *calls.lock().unwrap() += 1;
            Vec::<RegistryEndpoint>::new()
        })),
    });

    block_on(surface.list_view()).expect("first");
    *clock.lock().unwrap() += HOST_ENDPOINTS_CACHE_TTL_MS - 1;
    block_on(surface.list_view()).expect("inside window");
    assert_eq!(*registry_calls.lock().unwrap(), 1);
    *clock.lock().unwrap() += 1;
    block_on(surface.list_view()).expect("past window");
    assert_eq!(*registry_calls.lock().unwrap(), 2);
}

#[test]
fn surfaces_over_one_agent_dir_share_one_enumeration() {
    let enumerations: Arc<Mutex<BTreeMap<String, SharedEnumeration>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let registry_calls = Arc::new(Mutex::new(0_usize));
    let calls = registry_calls.clone();
    let surface_of = || {
        let calls = calls.clone();
        LiveThreadSurface::new(LiveThreadSurfaceOptions {
            socket: LEGACY.to_owned(),
            transport: Arc::new(FakeHost::default()),
            status_all: None,
            now: None,
            enumerations: Some(enumerations.clone()),
            registry: Some(Arc::new(move || {
                *calls.lock().unwrap() += 1;
                Vec::<RegistryEndpoint>::new()
            })),
        })
    };

    block_on(surface_of().list_view()).expect("first surface");
    block_on(surface_of().list_view()).expect("second surface");
    assert_eq!(*registry_calls.lock().unwrap(), 1);
    assert_eq!(enumerations.lock().unwrap().len(), 1);
}

#[test]
fn status_all_and_registry_are_both_read_when_enumerating() {
    let status_calls = Arc::new(Mutex::new(0_usize));
    let calls = status_calls.clone();
    let surface = LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: LEGACY.to_owned(),
        transport: Arc::new(FakeHost::default()),
        status_all: Some(Arc::new(move || {
            *calls.lock().unwrap() += 1;
            Some(vec![HostEndpointReport {
                socket: Some(SHARD.to_owned()),
                reachable: true,
                session_paths: Vec::new(),
                endpoint_kind: Some(GatewayEndpointKind::RpcHost),
                alive: Some(true),
                reason: None,
            }])
        })),
        now: None,
        enumerations: None,
        registry: Some(registry_of(Vec::new())),
    });
    let view = block_on(surface.list_view()).expect("list_view");
    assert_eq!(*status_calls.lock().unwrap(), 1);
    assert_eq!(view.hosts.len(), 2);
}

#[test]
fn parse_host_status_all_keeps_reported_sessions_and_kind() {
    let stdout = "{\"endpoints\":[{\"socket\":\"/run/i-1.sock\",\"reachable\":true,\"session_rows\":[{\"session_path\":\"/s/a.jsonl\"}],\"endpoint_kind\":\"tui\",\"alive\":true}]}\n";
    let reports =
        maho_omo_gateway::thread::live_surface::parse_host_status_all(stdout).expect("reports");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].socket.as_deref(), Some("/run/i-1.sock"));
    assert_eq!(reports[0].session_paths, ["/s/a.jsonl".to_owned()]);
    assert_eq!(reports[0].endpoint_kind, Some(GatewayEndpointKind::Tui));
}

#[test]
fn expired_agent_dir_enumerations_in_a_shared_map_are_swept_instead_of_accumulating() {
    let enumerations: Arc<Mutex<BTreeMap<String, SharedEnumeration>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let clock = Arc::new(Mutex::new(1_000_i64));
    let list_dir = |agent_dir: &str| {
        let now = clock.clone();
        let surface = LiveThreadSurface::new(LiveThreadSurfaceOptions {
            socket: format!("{agent_dir}/rpc.sock"),
            transport: Arc::new(FakeHost::default()),
            status_all: Some(Arc::new(|| Some(Vec::<HostEndpointReport>::new()))),
            now: Some(Arc::new(move || *now.lock().unwrap())),
            enumerations: Some(enumerations.clone()),
            registry: Some(registry_of(Vec::new())),
        });
        block_on(surface.list_view()).expect("list_view");
    };

    for index in 0..40 {
        list_dir(&format!("/tmp/omo-enum-expired-{index}"));
    }
    assert_eq!(enumerations.lock().unwrap().len(), 40);

    *clock.lock().unwrap() += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
    list_dir("/tmp/omo-enum-fresh");
    assert_eq!(enumerations.lock().unwrap().len(), 1);
}

#[test]
fn a_retired_socket_is_pruned_from_kinds_while_the_legacy_socket_keeps_its_kind() {
    let clock = Arc::new(Mutex::new(1_000_i64));
    let reports = Arc::new(Mutex::new(vec![
        HostEndpointReport {
            socket: Some(LEGACY.to_owned()),
            reachable: true,
            session_paths: Vec::new(),
            endpoint_kind: Some(GatewayEndpointKind::Tui),
            alive: Some(true),
            reason: None,
        },
        HostEndpointReport {
            socket: Some(TUI.to_owned()),
            reachable: true,
            session_paths: Vec::new(),
            endpoint_kind: Some(GatewayEndpointKind::Tui),
            alive: Some(true),
            reason: None,
        },
    ]));
    let listed = reports.clone();
    let surface = clocked_surface(
        LEGACY,
        Arc::new(FakeHost::default()),
        Arc::new(move || Some(listed.lock().unwrap().clone())),
        &clock,
    );

    let first = block_on(surface.list_view()).expect("first listing");
    assert_eq!(host_kind(&first, LEGACY), Some(GatewayEndpointKind::Tui));
    assert_eq!(host_kind(&first, TUI), Some(GatewayEndpointKind::Tui));

    // The TUI socket retires and disappears from the enumeration; the legacy socket is still
    // reported without a kind. The retired socket's remembered kind is dropped; the legacy
    // socket keeps its own.
    *reports.lock().unwrap() = vec![HostEndpointReport {
        socket: Some(LEGACY.to_owned()),
        reachable: true,
        session_paths: Vec::new(),
        endpoint_kind: None,
        alive: Some(true),
        reason: None,
    }];
    *clock.lock().unwrap() += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
    let retired = block_on(surface.list_view()).expect("listing after retirement");
    assert!(!retired.hosts.iter().any(|host| host.socket == TUI));
    assert_eq!(host_kind(&retired, LEGACY), Some(GatewayEndpointKind::Tui));

    // The retired path is reused by a socket that reports no kind: the pruned entry is gone, so it
    // falls back to the host default instead of keeping the stale terminal kind.
    *reports.lock().unwrap() = vec![HostEndpointReport {
        socket: Some(TUI.to_owned()),
        reachable: true,
        session_paths: Vec::new(),
        endpoint_kind: None,
        alive: Some(true),
        reason: None,
    }];
    *clock.lock().unwrap() += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
    let reused = block_on(surface.list_view()).expect("listing after reuse");
    assert_eq!(host_kind(&reused, TUI), Some(GatewayEndpointKind::RpcHost));
}

struct ReadHost {
    frames: Mutex<Vec<Value>>,
    scenario: &'static str,
    path: String,
    cwd: String,
}

impl RpcTransport for ReadHost {
    fn request(
        &self,
        _socket: &str,
        command: Value,
        _durable_session_id: Option<String>,
    ) -> BoxFuture<Result<Value, String>> {
        let response = match command["type"].as_str() {
            Some("list_sessions") => json!({ "success": true, "data": { "sessions": [{
                "sessionId": "rpc-1", "durableSessionId": "dur-large",
                "name": "large", "sessionPath": self.path, "cwd": self.cwd, "status": "open"
            }] } }),
            Some("get_protocol_info") => json!({ "success": true, "data": {} }),
            Some("get_state") => json!({ "success": true, "data": { "isStreaming": false } }),
            Some("get_messages") => json!({ "success": false, "error": "private diagnostic" }),
            Some("get_entries") if self.scenario == "tail" => json!({
                "success": true, "data": {
                    "entries": [{ "type": "message", "id": "last", "parentId": "older",
                        "message": { "role": "user", "content": "latest", "timestamp": 1 } }],
                    "leafId": "last", "hasMore": true
                }
            }),
            Some("get_entries") if self.scenario == "legacy" => {
                json!({ "success": false, "error": "unsupported" })
            }
            Some("get_entries") => json!({
                "success": false, "errorCode": self.scenario, "error": "private diagnostic"
            }),
            _ => json!({ "success": false, "error": "unsupported" }),
        };
        self.frames.lock().expect("frames").push(command);
        Box::pin(async move { Ok(response) })
    }
}

fn read_component(
    dir: &tempfile::TempDir,
    host: Arc<ReadHost>,
    diagnostics: Arc<Mutex<Vec<String>>>,
) -> GatewayThreadComponent {
    let cwd = dir.path().to_string_lossy().into_owned();
    let store = create_gateway_store(GatewayStoreOptions::new(cwd.clone())).expect("store");
    let surface = surface(host, Vec::new(), None);
    create_gateway_thread_component(Arc::new(GatewayThreadComponentOptions {
        store,
        runtime: SessionRuntimePort {
            phase: Arc::new(|| RuntimePhase::Idle),
            admission_gate: Arc::new(|| SessionAdmissionGate {
                can_admit: true,
                hold_reason: None,
                editor_revision: 1,
                turn_epoch: 7,
            }),
            admit_external_message: Arc::new(|_| {
                Ok(AdmitResult {
                    kind: ExternalAdmissionKind::Steered,
                    turn_epoch: 7,
                })
            }),
            reserve_turns_through: None,
            list_admitted_deliveries: Arc::new(AdmissionLedger::default),
        },
        durable_id: "caller".into(),
        session_path: Arc::new(|| None),
        caller_session_id: Arc::new(|| "caller".into()),
        caller_name: None,
        caller_provenance: Arc::new(|| Provenance {
            workspace: "unclassified".into(),
            project: "test".into(),
            lane: None,
            session: None,
        }),
        resolve: Arc::new(|_, _| {
            Box::pin(async {
                GatewayResolution::Error(thread_tool_failure("not_found", "unused", "none", None))
            })
        }),
        endpoints: GatewayEndpointPort::inert(),
        notify: None,
        log: Some(Arc::new(move |line| {
            diagnostics
                .lock()
                .expect("diagnostics")
                .push(line.to_owned())
        })),
        host: Some(Arc::new(surface)),
        caller_workspace_root: Arc::new(move || cwd.clone()),
        sessions_directory: None,
        remote: None,
        caller_reply_targets: Arc::new(Vec::new),
        caller_reply_senders: Arc::new(Vec::new),
        installed_engine_version: None,
        remote_thread_port: None,
        admit_intake: None,
    }))
}

#[test]
fn bounded_local_thread_reads_never_cross_socket_for_whole_transcript() {
    for scenario in ["tail", "response_too_large", "host_busy", "internal_error"] {
        let dir = tempdir().unwrap();
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        let host = Arc::new(ReadHost {
            frames: Mutex::new(Vec::new()),
            scenario,
            path: dir
                .path()
                .join("session.jsonl")
                .to_string_lossy()
                .into_owned(),
            cwd: dir.path().to_string_lossy().into_owned(),
        });
        let component = read_component(&dir, host.clone(), diagnostics.clone());
        let call_id = format!(
            "read-{}",
            super::NEXT_CALL.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        );
        let result = block_on(
            component
                .execute(
                    "thread_read",
                    &call_id,
                    json!({ "thread": "dur-large", "limit": 1 }),
                )
                .expect("thread_read"),
        );
        if scenario == "tail" {
            assert_eq!(result["kind"], "ok");
            assert_eq!(result["source"], "live_host");
            assert_eq!(result["items"][0]["content"], "\"latest\"");
        } else {
            let reason = match scenario {
                "response_too_large" => "transcript_too_large",
                "host_busy" => "host_busy",
                "internal_error" => "host_read_failed",
                _ => unreachable!(),
            };
            assert_eq!(result["kind"], "error");
            assert_eq!(result["error"]["details"]["reason"], reason);
            let diagnostics = diagnostics.lock().unwrap();
            assert_eq!(diagnostics.len(), 1);
            assert!(diagnostics[0].contains("thread=dur-large"));
            assert!(diagnostics[0].contains(&format!("reason={reason}")));
            assert!(!result.to_string().contains("private diagnostic"));
            assert!(
                !serde_json::to_string(&*diagnostics)
                    .unwrap()
                    .contains("private diagnostic")
            );
        }
        let frames = host.frames.lock().unwrap();
        let entries: Vec<_> = frames
            .iter()
            .filter(|frame| frame["type"] == "get_entries")
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["sessionId"], "rpc-1");
        assert_eq!(entries[0]["tail"], 256);
        assert_eq!(entries[0]["maxBytes"], 524288);
        assert!(!frames.iter().any(|frame| frame["type"] == "get_messages"));
    }
}

#[test]
fn a_legacy_host_cannot_fall_back_to_get_messages_for_a_large_transcript() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("large.jsonl");
    fs::File::create(&path)
        .unwrap()
        .set_len(5 * 1024 * 1024)
        .unwrap();
    let host = Arc::new(ReadHost {
        frames: Mutex::new(Vec::new()),
        scenario: "legacy",
        path: path.to_string_lossy().into_owned(),
        cwd: dir.path().to_string_lossy().into_owned(),
    });
    let component = read_component(&dir, host.clone(), Arc::new(Mutex::new(Vec::new())));
    for request in [
        json!({ "thread": "dur-large", "limit": 1 }),
        json!({ "thread": "dur-large", "from_start": true }),
    ] {
        let call_id = format!(
            "read-{}",
            super::NEXT_CALL.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        );
        let result = block_on(
            component
                .execute("thread_read", &call_id, request)
                .expect("thread_read"),
        );
        assert_eq!(result["kind"], "error");
        assert_eq!(result["error"]["code"], "message_too_large");
        assert_eq!(result["error"]["details"]["reason"], "transcript_too_large");
    }
    assert!(
        !host
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| frame["type"] == "get_messages")
    );
}

#[test]
fn malformed_cursor_is_rejected_without_touching_socket_even_on_large_transcript() {
    for scenario in ["tail", "legacy"] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("large.jsonl");
        fs::File::create(&path)
            .unwrap()
            .set_len(5 * 1024 * 1024)
            .unwrap();
        let host = Arc::new(ReadHost {
            frames: Mutex::new(Vec::new()),
            scenario,
            path: path.to_string_lossy().into_owned(),
            cwd: dir.path().to_string_lossy().into_owned(),
        });
        let component = read_component(&dir, host.clone(), Arc::new(Mutex::new(Vec::new())));
        let call_id = format!(
            "read-{}",
            super::NEXT_CALL.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        );
        let result = block_on(
            component
                .execute(
                    "thread_read",
                    &call_id,
                    json!({ "thread": "dur-large", "cursor": "not-a-cursor" }),
                )
                .expect("thread_read"),
        );
        assert_eq!(result["kind"], "error", "{result}");
        assert_eq!(result["error"]["code"], "cursor_invalid");
        assert!(
            host.frames.lock().unwrap().iter().all(|frame| !matches!(
                frame["type"].as_str(),
                Some("get_entries" | "get_messages")
            ))
        );
    }
}
