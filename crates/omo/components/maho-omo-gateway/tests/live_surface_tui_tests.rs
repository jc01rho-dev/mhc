//! Ported from upstream `thread/live-surface-tui.test.ts` (omo:4f2158882f, omo:7fa52a6e5a,
//! omo:5aafffe5c8): TUI turn heartbeat freshness and negative-probe override, unresponsive TUI
//! persisted-file fallback, selective `get_messages` refusal fallback, and sparse large-transcript
//! busy-turn handling through the `LiveThreadSurface` and thread tools.
//! No sleeps: injected clocks and fake RPC transports drive every timing and fallback transition.

use std::fs;
#[cfg(unix)]
use std::io::{Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex, PoisonError};

use futures::executor::block_on;
use serde_json::{Value, json};
use tempfile::tempdir;

use maho_omo_gateway::thread::adapter::{
    BoxFuture, GatewayEndpointPort, RuntimePhase, SessionAdmissionGate, SessionRuntimePort,
};
use maho_omo_gateway::thread::attachment_fence::RpcTransport;
use maho_omo_gateway::thread::component::{
    GatewayThreadComponent, GatewayThreadComponentOptions, create_gateway_thread_component,
};
#[cfg(unix)]
use maho_omo_gateway::thread::endpoint_registry::control_socket_secret_path;
use maho_omo_gateway::thread::engine::GatewayResolution;
use maho_omo_gateway::thread::errors::thread_tool_failure;
use maho_omo_gateway::thread::host_view::ThreadHost;
#[cfg(unix)]
use maho_omo_gateway::thread::live_surface::HOST_ENDPOINTS_CACHE_TTL_MS;
use maho_omo_gateway::thread::live_surface::{
    HostEndpointReport, LiveThreadSurface, LiveThreadSurfaceOptions,
};
use maho_omo_gateway::thread::store::{GatewayStoreOptions, create_gateway_store};
use maho_omo_gateway::thread::store_api::GatewayStoreApi;
#[cfg(unix)]
use maho_omo_gateway::thread::tui_turn::{
    TUI_TURN_TTL_MS, TuiTurnPublisher, TuiTurnSession, read_tui_turn,
};
use maho_omo_gateway::thread::types::{AdmissionLedger, GatewayEndpointKind, Provenance};

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

enum TuiReply {
    Timeout,
    Terminal {
        session_path: String,
        cwd: String,
        read_error: Arc<Mutex<String>>,
    },
}

struct FakeTuiTransport {
    legacy: String,
    tui_reply: TuiReply,
    dialed: Mutex<Vec<String>>,
}

impl FakeTuiTransport {
    fn timeout(legacy: &str) -> Self {
        Self {
            legacy: legacy.to_owned(),
            tui_reply: TuiReply::Timeout,
            dialed: Mutex::new(Vec::new()),
        }
    }

    fn terminal(
        legacy: &str,
        session_path: String,
        cwd: String,
        read_error: Arc<Mutex<String>>,
    ) -> Self {
        Self {
            legacy: legacy.to_owned(),
            tui_reply: TuiReply::Terminal {
                session_path,
                cwd,
                read_error,
            },
            dialed: Mutex::new(Vec::new()),
        }
    }

    fn dialed(&self) -> Vec<String> {
        locked(&self.dialed).clone()
    }
}

impl RpcTransport for FakeTuiTransport {
    fn request(
        &self,
        socket: &str,
        command: Value,
        _durable_session_id: Option<String>,
    ) -> BoxFuture<Result<Value, String>> {
        locked(&self.dialed).push(socket.to_owned());
        let command_type = command
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let reply = if socket == self.legacy {
            if command_type == "list_sessions" {
                Ok(json!({ "success": true, "data": { "sessions": [] } }))
            } else {
                Ok(json!({ "success": true, "data": {} }))
            }
        } else {
            match &self.tui_reply {
                TuiReply::Timeout => Err("thread RPC request timed out".to_owned()),
                TuiReply::Terminal {
                    session_path,
                    cwd,
                    read_error,
                } => match command_type {
                    "list_sessions" => Ok(json!({
                        "success": true,
                        "data": {
                            "sessions": [{
                                "sessionId": "dur-tui",
                                "sessionPath": session_path.as_str(),
                                "cwd": cwd.as_str(),
                                "name": "terminal",
                                "kind": "interactive",
                            }]
                        }
                    })),
                    "get_protocol_info" => Ok(json!({ "success": true, "data": {} })),
                    "get_entries" => Ok(json!({ "success": false, "error": "unsupported" })),
                    "get_messages" => {
                        let err = locked(read_error).clone();
                        if err.is_empty() {
                            Ok(json!({
                                "success": true,
                                "data": {
                                    "messages": [{
                                        "role": "assistant",
                                        "content": "from the terminal",
                                    }]
                                }
                            }))
                        } else {
                            Ok(json!({
                                "success": false,
                                "errorCode": err.as_str(),
                                "error": err.as_str(),
                            }))
                        }
                    }
                    _ => Ok(json!({ "success": true, "data": {} })),
                },
            }
        };
        Box::pin(async move { reply })
    }
}

fn tui_surface(
    legacy: &str,
    transport: Arc<dyn RpcTransport>,
    reports: Vec<HostEndpointReport>,
) -> LiveThreadSurface {
    LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: legacy.to_owned(),
        transport,
        status_all: Some(Arc::new(move || Some(reports.clone()))),
        now: None,
        enumerations: None,
        registry: None,
    })
}

fn component(
    dir: &tempfile::TempDir,
    host: Arc<dyn ThreadHost>,
    cwd: String,
) -> GatewayThreadComponent {
    let store: Arc<dyn GatewayStoreApi> = create_gateway_store(GatewayStoreOptions::new(
        dir.path().to_string_lossy().into_owned(),
    ))
    .expect("gateway store");
    let runtime = SessionRuntimePort {
        phase: Arc::new(|| RuntimePhase::Idle),
        admission_gate: Arc::new(|| SessionAdmissionGate {
            can_admit: true,
            hold_reason: None,
            editor_revision: 1,
            turn_epoch: 1,
        }),
        admit_external_message: Arc::new(|_| Err("not in this test".to_owned())),
        reserve_turns_through: None,
        list_admitted_deliveries: Arc::new(AdmissionLedger::default),
    };
    create_gateway_thread_component(Arc::new(GatewayThreadComponentOptions {
        store,
        runtime,
        durable_id: "caller".to_owned(),
        session_path: Arc::new(|| None),
        caller_session_id: Arc::new(|| "caller".to_owned()),
        caller_name: None,
        caller_provenance: Arc::new(|| Provenance {
            workspace: "unclassified".to_owned(),
            project: "test".to_owned(),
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
        log: None,
        host: Some(host),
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

fn run(component: &GatewayThreadComponent, name: &str, args: Value) -> Value {
    let call_id = format!(
        "call-{}",
        super::NEXT_CALL.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    block_on(component.execute(name, &call_id, args).expect("tool"))
}

#[cfg(unix)]
fn read_secret(socket: &str) -> Option<Vec<u8>> {
    fs::read(control_socket_secret_path(socket)).ok()
}

#[cfg(unix)]
fn turn_at(socket: &str) -> i64 {
    let raw = fs::read_to_string(format!("{socket}.turn")).expect("turn file");
    let (_, payload) = raw.split_once('\n').expect("turn framing");
    serde_json::from_str::<Value>(payload)
        .expect("turn payload")
        .get("at")
        .and_then(Value::as_i64)
        .expect("turn at")
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn only_a_fresh_turn_of_this_terminal_overrides_a_negative_probe() {
    let dir = tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let legacy = dir.path().join("rpc.sock").to_string_lossy().into_owned();
    let tui = dir
        .path()
        .join("t-0123456789abcdef.sock")
        .to_string_lossy()
        .into_owned();
    let path = dir.path().join("turn.jsonl").to_string_lossy().into_owned();
    let _listener = UnixListener::bind(&tui).expect("bind tui socket");
    fs::write(control_socket_secret_path(&tui), [7u8; 32]).expect("write secret");

    let path_for_pub = path.clone();
    let publisher = TuiTurnPublisher::new(
        tui.clone(),
        TuiTurnSession {
            durable_id: "current".to_owned(),
            session_path: Arc::new(move || Some(path_for_pub.clone())),
            cwd,
        },
        Arc::new(|_| {}),
    );
    publisher.publish();
    let now = turn_at(&tui);
    let clock = Arc::new(Mutex::new(now));
    let clock_ref = clock.clone();
    let warnings = Arc::new(Mutex::new(Vec::<String>::new()));
    let warnings_ref = warnings.clone();
    let transport = Arc::new(FakeTuiTransport::timeout(&legacy));
    let report = HostEndpointReport {
        socket: Some(tui.clone()),
        reachable: false,
        session_paths: vec![path],
        endpoint_kind: Some(GatewayEndpointKind::Tui),
        alive: Some(false),
        reason: Some("live_unresponsive".to_owned()),
    };
    let surface = LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: legacy,
        transport: transport.clone(),
        status_all: Some(Arc::new(move || Some(vec![report.clone()]))),
        now: Some(Arc::new(move || *locked(&clock_ref))),
        enumerations: None,
        registry: None,
    })
    .with_on_tui_failure(Arc::new(move |line| {
        locked(&warnings_ref).push(line.to_owned());
    }));

    let view = surface.list_view().await.expect("list_view with heartbeat");
    let session = view
        .sessions
        .iter()
        .find(|candidate| candidate.socket == tui)
        .expect("tui session from heartbeat");
    assert_eq!(session.session_id, "current");
    assert_eq!(session.activity.as_deref(), Some("running"));
    assert!(!transport.dialed().contains(&tui));

    assert!(read_tui_turn(&tui, now + TUI_TURN_TTL_MS, read_secret).is_none());
    assert!(read_tui_turn(&tui, 0, read_secret).is_none());
    assert!(read_tui_turn(&tui, now, |_| Some(vec![8u8; 32])).is_none());

    publisher.stop();
    assert!(read_tui_turn(&tui, now, read_secret).is_none());
    *locked(&clock) += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
    let degraded = surface.list_view().await.expect("list_view after stop");
    let host = degraded
        .hosts
        .iter()
        .find(|candidate| candidate.socket == tui)
        .expect("degraded tui host");
    assert_eq!(host.alive, Some(false));
    assert_eq!(host.reason.as_deref(), Some("live_unresponsive"));
    let seen = locked(&warnings).clone();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].contains("host_not_answering"));
    assert!(!seen[0].contains(&tui));

    publisher.start();
    let started_at = turn_at(&tui);
    let started = read_tui_turn(&tui, started_at, read_secret).expect("heartbeat after start");
    assert_eq!(started.session_id, "current");

    fs::write(control_socket_secret_path(&tui), [8u8; 32]).expect("overwrite secret");
    publisher.publish();
    let rotated_at = turn_at(&tui);
    assert!(read_tui_turn(&tui, rotated_at, read_secret).is_none());
    publisher.stop();
}

#[test]
fn unresponsive_tui_terminal_reads_persisted_file_with_host_not_answering() {
    let dir = tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let legacy = dir.path().join("rpc.sock").to_string_lossy().into_owned();
    let tui = dir
        .path()
        .join("t-0123456789abcdef.sock")
        .to_string_lossy()
        .into_owned();
    let session_path = dir.path().join("tui.jsonl");
    let session_path_str = session_path.to_string_lossy().into_owned();
    let lines = [
        json!({
            "type": "session",
            "version": 3,
            "id": "dur-tui",
            "timestamp": "2026-09-28T04:19:00.000Z",
            "cwd": cwd.as_str(),
        }),
        json!({
            "type": "session_info",
            "id": "n",
            "parentId": null,
            "timestamp": "2026-09-28T04:20:00.000Z",
            "name": "my-tui",
        }),
        json!({
            "type": "message",
            "id": "m",
            "parentId": "n",
            "timestamp": "2026-09-28T04:21:00.000Z",
            "message": { "role": "user", "content": "hello" },
        }),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    fs::write(&session_path, format!("{lines}\n")).expect("write tui.jsonl");

    let transport = Arc::new(FakeTuiTransport::timeout(&legacy));
    let surface = Arc::new(tui_surface(
        &legacy,
        transport.clone(),
        vec![HostEndpointReport {
            socket: Some(tui.clone()),
            reachable: false,
            session_paths: vec![session_path_str],
            endpoint_kind: Some(GatewayEndpointKind::Tui),
            alive: Some(false),
            reason: Some("live_unresponsive".to_owned()),
        }],
    ));
    let comp = component(&dir, surface, cwd);

    let read = run(&comp, "thread_read", json!({ "thread": "dur-tui" }));
    assert_eq!(read["kind"], "ok", "{read}");
    assert_eq!(read["source"], "session_jsonl");
    assert_eq!(read["source_incomplete"], true);
    assert_eq!(read["reason"], "host_not_answering");
    assert_eq!(read["items"][0]["role"], "user");
    assert_eq!(read["items"][0]["content"], "\"hello\"");
    assert!(!transport.dialed().contains(&tui));
}

#[test]
fn a_tui_that_answers_discovery_but_refuses_a_read_falls_back_only_for_busy_or_timeout() {
    let dir = tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let legacy = dir.path().join("rpc.sock").to_string_lossy().into_owned();
    let tui = dir
        .path()
        .join("t-0123456789abcdef.sock")
        .to_string_lossy()
        .into_owned();
    let path = dir.path().join("turn.jsonl");
    let path_str = path.to_string_lossy().into_owned();
    let lines = ["earlier", "persisted"]
        .into_iter()
        .map(|content| {
            json!({ "type": "message", "message": { "role": "user", "content": content } })
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, format!("{lines}\n")).expect("write turn.jsonl");

    let read_error = Arc::new(Mutex::new("host_busy".to_owned()));
    let transport = Arc::new(FakeTuiTransport::terminal(
        &legacy,
        path_str.clone(),
        cwd.clone(),
        read_error.clone(),
    ));
    let surface = Arc::new(tui_surface(
        &legacy,
        transport,
        vec![HostEndpointReport {
            socket: Some(tui),
            reachable: true,
            session_paths: vec![path_str],
            endpoint_kind: Some(GatewayEndpointKind::Tui),
            alive: None,
            reason: None,
        }],
    ));
    let comp = component(&dir, surface, cwd);

    let first = run(
        &comp,
        "thread_read",
        json!({ "thread": "dur-tui", "max_bytes": 1 }),
    );
    assert_eq!(first["kind"], "ok", "{first}");
    assert_eq!(first["source"], "session_jsonl");
    assert_eq!(first["reason"], "host_busy");
    assert_eq!(first["items"][0]["content"], "\"persisted\"");
    assert_eq!(first["truncated"], true);
    let cursor = first["next_cursor"]
        .as_str()
        .expect("missing file cursor")
        .to_owned();

    *locked(&read_error) = String::new();
    let paged = run(
        &comp,
        "thread_read",
        json!({ "thread": "dur-tui", "max_bytes": 1, "cursor": cursor.as_str() }),
    );
    assert_eq!(paged["kind"], "ok", "{paged}");
    assert_eq!(paged["reason"], "file_cursor");
    assert_eq!(paged["source"], "session_jsonl");
    assert_eq!(paged["items"][0]["content"], "\"earlier\"");
    assert_eq!(paged["truncated"], false);

    *locked(&read_error) = "host_not_answering".to_owned();
    let unanswered = run(
        &comp,
        "thread_read",
        json!({ "thread": "dur-tui", "max_bytes": 1 }),
    );
    assert_eq!(unanswered["kind"], "ok", "{unanswered}");
    assert_eq!(unanswered["source"], "session_jsonl");
    assert_eq!(unanswered["reason"], "host_not_answering");

    *locked(&read_error) = "session_retired".to_owned();
    let retired = run(
        &comp,
        "thread_read",
        json!({ "thread": "dur-tui", "max_bytes": 1 }),
    );
    assert_eq!(retired["kind"], "error", "{retired}");
    assert_eq!(retired["error"]["code"], "target_retired");

    *locked(&read_error) = String::new();
    let live = run(
        &comp,
        "thread_read",
        json!({ "thread": "dur-tui", "max_bytes": 1 }),
    );
    assert_eq!(live["kind"], "ok", "{live}");
    assert_eq!(live["source"], "live_host");
    assert_eq!(live["items"][0]["content"], "\"from the terminal\"");
}

#[cfg(unix)]
#[test]
fn a_blocked_tui_turn_stays_live_until_its_owner_dies() {
    let dir = tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let legacy = dir.path().join("rpc.sock").to_string_lossy().into_owned();
    let tui = dir
        .path()
        .join("t-0123456789abcdef.sock")
        .to_string_lossy()
        .into_owned();
    let path = dir.path().join("busy.jsonl");
    let path_str = path.to_string_lossy().into_owned();
    let header = json!({
        "type": "session",
        "version": 3,
        "id": "busy",
        "timestamp": "2026-12-12T04:00:00.000Z",
        "cwd": cwd.as_str(),
    });
    fs::write(&path, format!("{header}\n")).expect("write busy header");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open busy.jsonl");
    file.set_len(72 * 1024 * 1024).expect("set sparse length");
    file.seek(SeekFrom::End(0)).expect("seek sparse end");
    file.write_all(
        b"\n{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"earlier\"}}\n{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"persisted\"}}\n{\"type\":",
    )
    .expect("append busy tail");
    drop(file);

    let _listener = UnixListener::bind(&tui).expect("bind tui socket");
    fs::write(control_socket_secret_path(&tui), [7u8; 32]).expect("write secret");
    let path_for_pub = path_str.clone();
    let publisher = TuiTurnPublisher::new(
        tui.clone(),
        TuiTurnSession {
            durable_id: "busy".to_owned(),
            session_path: Arc::new(move || Some(path_for_pub.clone())),
            cwd: cwd.clone(),
        },
        Arc::new(|_| {}),
    );
    publisher.publish();
    let at = turn_at(&tui);
    let clock = Arc::new(Mutex::new(at));
    let clock_ref = clock.clone();
    let reports = Arc::new(Mutex::new(vec![HostEndpointReport {
        socket: Some(tui.clone()),
        reachable: true,
        session_paths: vec![path_str],
        endpoint_kind: Some(GatewayEndpointKind::Tui),
        alive: None,
        reason: None,
    }]));
    let reports_ref = reports.clone();
    let transport = Arc::new(FakeTuiTransport::timeout(&legacy));
    let surface = Arc::new(LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: legacy,
        transport: transport.clone(),
        status_all: Some(Arc::new(move || Some(locked(&reports_ref).clone()))),
        now: Some(Arc::new(move || *locked(&clock_ref))),
        enumerations: None,
        registry: None,
    }));
    let comp = component(&dir, surface, cwd);

    let listed = run(&comp, "thread_list", json!({ "all_scope": true }));
    let busy_row = listed["threads"]
        .as_array()
        .expect("threads")
        .iter()
        .find(|row| row["thread"] == "busy")
        .expect("busy row");
    assert_eq!(busy_row["status"], "live");
    assert_eq!(busy_row["state"], "running");
    assert_eq!(busy_row["surface"], "tui");

    let tail_one = run(
        &comp,
        "thread_read",
        json!({ "thread": "busy", "limit": 1 }),
    );
    assert_eq!(tail_one["kind"], "ok", "{tail_one}");
    assert_eq!(tail_one["source"], "session_jsonl");
    assert_eq!(tail_one["source_incomplete"], true);
    assert_eq!(tail_one["reason"], "host_busy");
    assert_eq!(tail_one["items"][0]["role"], "user");
    assert_eq!(tail_one["items"][0]["content"], "\"persisted\"");

    // `take_within_budget` always ships the first message even when it exceeds `max_bytes`,
    // marking `truncated: true` with `next_cursor` for the remaining older message.
    let byte_capped = run(
        &comp,
        "thread_read",
        json!({ "thread": "busy", "max_bytes": 1 }),
    );
    assert_eq!(byte_capped["kind"], "ok", "{byte_capped}");
    assert_eq!(byte_capped["source"], "session_jsonl");
    assert_eq!(byte_capped["source_incomplete"], true);
    assert_eq!(byte_capped["reason"], "host_busy");
    assert_eq!(byte_capped["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(byte_capped["items"][0]["content"], "\"persisted\"");
    assert_eq!(byte_capped["truncated"], true);
    assert!(byte_capped["next_cursor"].as_str().is_some());

    {
        let mut guard = locked(&reports);
        guard[0].reachable = false;
        guard[0].alive = Some(false);
        guard[0].reason = Some("live_unresponsive".to_owned());
    }
    *locked(&clock) += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
    let dials_before = transport
        .dialed()
        .iter()
        .filter(|sock| sock.as_str() == tui.as_str())
        .count();
    let from_start = run(
        &comp,
        "thread_read",
        json!({ "thread": "busy", "from_start": true }),
    );
    assert_eq!(from_start["kind"], "error", "{from_start}");
    assert_eq!(from_start["error"]["code"], "message_too_large");
    assert_eq!(
        from_start["error"]["details"]["reason"],
        "transcript_too_large"
    );
    let dials_after = transport
        .dialed()
        .iter()
        .filter(|sock| sock.as_str() == tui.as_str())
        .count();
    assert_eq!(dials_after, dials_before);

    publisher.stop();
    {
        let mut guard = locked(&reports);
        guard[0].alive = Some(false);
        guard[0].reason = Some("dead".to_owned());
    }
    *locked(&clock) += HOST_ENDPOINTS_CACHE_TTL_MS + 1;
    let dead_now = *locked(&clock);
    assert!(read_tui_turn(&tui, dead_now, read_secret).is_none());

    let after_death = run(&comp, "thread_list", json!({ "all_scope": true }));
    let dead_row = after_death["threads"]
        .as_array()
        .expect("threads")
        .iter()
        .find(|row| row["thread"] == "busy")
        .expect("dead busy row");
    assert_eq!(dead_row["status"], "resumable");
    assert_eq!(dead_row["state"], "inactive");
    assert_eq!(dead_row["error_note"], "dead");
}
