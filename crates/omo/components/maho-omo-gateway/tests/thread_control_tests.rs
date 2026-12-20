//! Two sessions on one device through the thread tools, over a faux host endpoint (omo v5.1.53..v5.1.79 thread
//! track): list them, steer a running turn with the default delivery, refuse a close that would drop unread
//! deliveries, then force it and read back what it dropped.

use std::sync::{Arc, Mutex};

use futures::executor::block_on;
use serde_json::{Value, json};

use maho_omo_gateway::gateway_database_path;
use maho_omo_gateway::thread::adapter::{
    AdmitResult, BoxFuture, DrainWakeEvent, EndpointLiveness, ExternalAdmissionKind,
    GatewayEndpointPort, RuntimePhase, SessionAdmissionGate, SessionRuntimePort, WakeReason,
};
use maho_omo_gateway::thread::address_book::session_directory_prefix;
use maho_omo_gateway::thread::attachment_fence::RpcTransport;
use maho_omo_gateway::thread::component::{
    GatewayThreadComponent, GatewayThreadComponentOptions, create_gateway_thread_component,
};
use maho_omo_gateway::thread::drain::{InboxDrain, InboxDrainOptions};
use maho_omo_gateway::thread::engine::{
    GatewayDeliverRequest, GatewayEngine, GatewayEngineOptions, GatewayResolution, GatewayTarget,
};
use maho_omo_gateway::thread::errors::thread_tool_failure;
use maho_omo_gateway::thread::host_view::ThreadHost;
use maho_omo_gateway::thread::live_surface::{
    HostEndpointReport, LiveThreadSurface, LiveThreadSurfaceOptions,
};
use maho_omo_gateway::thread::schema::GATEWAY_MIGRATIONS;
use maho_omo_gateway::thread::store::{GatewayStoreOptions, create_gateway_store};
use maho_omo_gateway::thread::store_api::GatewayStoreApi;
use maho_omo_gateway::thread::types::{
    AdmissionLedger, EnqueueOutcome, EnqueueRequest, EnvelopeOrigin, GatewayDeliveryMode,
    GatewayDeliveryResult, GatewayEndpointKind, GatewaySender, Provenance, ReceiptRef,
};

const BUILDER: &str = "0aa00001-0000-4000-8000-000000000001";
const REVIEWER: &str = "0bb00001-0000-4000-8000-000000000002";
const OPENER: &str = "0ee00001-0000-4000-8000-000000000005";

/// One rpc host listing both sessions; `reviewer` holds one delivery it has not read.
struct FakeHost {
    cwd: String,
    records: Mutex<Vec<Value>>,
}

impl FakeHost {
    fn answer(&self, command: &Value) -> Value {
        let kind = command["type"].as_str().unwrap_or_default().to_owned();
        let ok = |data: Value| json!({ "type": "response", "command": kind, "success": true, "data": data });
        match kind.as_str() {
            "list_sessions" => ok(json!({ "sessions": [
                {
                    "sessionId": "rpc-1",
                    "durableSessionId": BUILDER,
                    "cwd": self.cwd,
                    "name": "builder",
                    "status": "open",
                    "activity": "running",
                    "model": { "provider": "anthropic", "id": "opus" },
                },
                { "sessionId": "rpc-2", "durableSessionId": REVIEWER, "cwd": self.cwd, "name": "reviewer", "status": "open" },
            ] })),
            "attach_session" | "release_attachment" | "set_session_name" => {
                json!({ "type": "response", "command": kind, "success": true })
            }
            "interrupt" => ok(
                json!({ "interrupted": true, "turnId": "t-4", "background": { "stopped": [], "failed": [] } }),
            ),
            "unload_session" if command.get("deliveries").is_none() => {
                ok(json!({ "outcome": "unloaded", "dropped": { "deliveries": ["d-1"] } }))
            }
            "unload_session" => ok(json!({
                "outcome": "refused",
                "reason": "turn_active",
                "pending": { "deliveries": ["d-1"] },
            })),
            "get_available_models" => ok(json!({ "models": [
                { "provider": "anthropic", "id": "opus" },
                { "provider": "openai", "id": "gpt-6" },
            ] })),
            // The switch's outcome is read back from this state (#14939): the reviewer runs gpt-6 at a low level.
            "get_state" => ok(json!({
                "model": { "provider": "openai", "id": "gpt-6" },
                "thinkingLevel": "low",
                "permissionPreset": "accept-edits",
            })),
            "get_messages" => ok(json!({ "messages": [
                { "role": "user", "content": "look at the failing test" },
            ] })),
            "set_model" => ok(json!({ "provider": command["provider"], "id": command["modelId"] })),
            _ => {
                json!({ "type": "response", "command": kind, "success": false, "error": "unsupported" })
            }
        }
    }

    fn sent(&self, kind: &str) -> Vec<Value> {
        self.records
            .lock()
            .expect("lock")
            .iter()
            .filter(|record| record["type"] == kind)
            .cloned()
            .collect()
    }
}

impl RpcTransport for FakeHost {
    fn request(
        &self,
        _socket: &str,
        command: Value,
        _durable_session_id: Option<String>,
    ) -> BoxFuture<Result<Value, String>> {
        let frame = self.answer(&command);
        self.records.lock().expect("lock").push(command);
        Box::pin(async move { Ok(frame) })
    }
}

fn store(dir: &tempfile::TempDir) -> Arc<dyn GatewayStoreApi> {
    create_gateway_store(GatewayStoreOptions::new(
        dir.path().to_string_lossy().into_owned(),
    ))
    .expect("store")
}

fn runtime(phase: RuntimePhase, admitted: Arc<Mutex<Vec<Value>>>) -> SessionRuntimePort {
    SessionRuntimePort {
        phase: Arc::new(move || phase),
        admission_gate: Arc::new(|| SessionAdmissionGate {
            can_admit: true,
            hold_reason: None,
            editor_revision: 1,
            turn_epoch: 7,
        }),
        admit_external_message: Arc::new(move |input| {
            admitted
                .lock()
                .expect("lock")
                .push(serde_json::to_value(&input).expect("input"));
            Ok(AdmitResult {
                kind: ExternalAdmissionKind::Steered,
                turn_epoch: 7,
            })
        }),
        reserve_turns_through: None,
        list_admitted_deliveries: Arc::new(AdmissionLedger::default),
    }
}

fn component(
    dir: &tempfile::TempDir,
    host: Option<Arc<dyn ThreadHost>>,
    cwd: String,
) -> GatewayThreadComponent {
    component_in(dir, host, cwd, None)
}

fn component_in(
    dir: &tempfile::TempDir,
    host: Option<Arc<dyn ThreadHost>>,
    cwd: String,
    sessions_directory: Option<std::path::PathBuf>,
) -> GatewayThreadComponent {
    component_with_installed(dir, host, cwd, sessions_directory, None)
}

/// A component whose installed engine version is `installed`, else this build's own engine identity.
fn component_with_installed(
    dir: &tempfile::TempDir,
    host: Option<Arc<dyn ThreadHost>>,
    cwd: String,
    sessions_directory: Option<std::path::PathBuf>,
    installed: Option<&'static str>,
) -> GatewayThreadComponent {
    create_gateway_thread_component(Arc::new(GatewayThreadComponentOptions {
        store: store(dir),
        runtime: runtime(RuntimePhase::Idle, Arc::new(Mutex::new(Vec::new()))),
        durable_id: BUILDER.into(),
        session_path: Arc::new(|| None),
        caller_session_id: Arc::new(|| BUILDER.to_owned()),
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
        log: None,
        host,
        caller_workspace_root: Arc::new(move || cwd.clone()),
        sessions_directory,
        remote: None,
        caller_reply_targets: Arc::new(Vec::new),
        caller_reply_senders: Arc::new(Vec::new),

        installed_engine_version: Some(Arc::new(move || {
            Some(
                installed
                    .unwrap_or_else(maho_core::engine_build_identity::engine_version)
                    .to_owned(),
            )
        })),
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

fn keys(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                found.push(key.clone());
                keys(child, found);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| keys(item, found)),
        _ => {}
    }
}

fn enqueue_promised_follow_up(
    gw_store: &Arc<dyn GatewayStoreApi>,
    delivery_id: &str,
    target: &str,
    sender: &str,
) -> i64 {
    let enqueued = gw_store
        .enqueue(&EnqueueRequest {
            provenance: Provenance {
                workspace: "unclassified".into(),
                project: "test".into(),
                lane: None,
                session: None,
            },
            now: gw_store.now(),
            delivery_id: delivery_id.into(),
            target_durable_id: target.into(),
            sender_principal: format!("session:{sender}"),
            rate_principal: None,
            sender_node: sender.into(),
            sender_turn: None,
            cause_delivery_id: None,
            claimed_root_id: None,
            origin: EnvelopeOrigin::Session {
                session: sender.into(),
            },
            actor: sender.into(),
            body: "queued follow-up".into(),
            mode: GatewayDeliveryMode::FollowUp,
            expected_turn_id: None,
            receipt: ReceiptRef {
                idempotency_key: delivery_id.into(),
                args_hash: delivery_id.into(),
            },
            endpoint_kind: None,
            collapse_key: None,
            notice: None,
        })
        .expect("enqueue");
    assert!(
        matches!(enqueued, EnqueueOutcome::Inserted { .. }),
        "{enqueued:?}"
    );
    gw_store
        .list(Some(target), None, None)
        .expect("list")
        .iter()
        .find(|row| row.delivery_id == delivery_id)
        .and_then(|row| row.reserved_turn_epoch)
        .expect("a promised turn id")
}

fn faux_device() -> (tempfile::TempDir, Arc<FakeHost>, GatewayThreadComponent) {
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let host = Arc::new(FakeHost {
        cwd: cwd.clone(),
        records: Mutex::new(Vec::new()),
    });
    let surface: Arc<dyn ThreadHost> = Arc::new(LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: "/run/maho-test/rpc.sock".into(),
        transport: host.clone(),
        status_all: None,
        now: None,
        enumerations: None,
        registry: None,
    }));
    let component = component(&dir, Some(surface), cwd);
    (dir, host, component)
}

#[test]
fn thread_list_names_each_session_by_thread_with_its_state_and_no_endpoint_internals() {
    let (_dir, _host, component) = faux_device();
    let listed = run(&component, "thread_list", json!({}));
    assert_eq!(listed["kind"], "ok", "{listed}");
    let threads = listed["threads"].as_array().expect("threads");
    let row = |thread: &str| {
        threads
            .iter()
            .find(|row| row["thread"] == thread)
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(row(BUILDER)["state"], "running");
    assert_eq!(
        row(BUILDER)["model"],
        json!({ "provider": "anthropic", "id": "opus" })
    );
    assert_eq!(row(REVIEWER)["state"], "idle");
    assert_eq!(row(REVIEWER)["name"], "reviewer");
    let mut found = Vec::new();
    keys(&listed, &mut found);
    for internal in [
        "thread_id",
        "endpoint",
        "socket",
        "routing_id",
        "sessionId",
        "session_path",
    ] {
        assert!(
            !found.iter().any(|key| key.as_str() == internal),
            "{internal} leaked: {listed}"
        );
    }
}

#[test]
fn a_close_that_would_drop_unread_deliveries_is_refused_until_forced() {
    let (_dir, host, component) = faux_device();
    let refused = run(&component, "thread_close", json!({ "thread": "reviewer" }));
    assert_eq!(refused["kind"], "error", "{refused}");
    assert_eq!(refused["error"]["code"], "turn_active");
    assert_eq!(
        refused["error"]["details"]["pending_deliveries"],
        json!(["d-1"])
    );
    assert_eq!(
        refused["error"]["details"]["retry_with"],
        json!({ "force": true })
    );
    let forced = run(
        &component,
        "thread_close",
        json!({ "thread": "reviewer", "force": true }),
    );
    assert_eq!(
        forced,
        json!({
            "kind": "ok",
            "thread": REVIEWER,
            "closed": true,
            "reason": "closed",
            "dropped_deliveries": ["d-1"],
        })
    );
    let unloads = host.sent("unload_session");
    assert_eq!(unloads.len(), 3);
    assert!(unloads.iter().all(|record| record["sessionId"] == "rpc-2"));
    assert!(
        host.sent("attach_session")
            .iter()
            .all(|record| record["durableSessionId"] == REVIEWER)
    );
}

#[test]
fn controls_reach_the_thread_through_its_own_endpoint() {
    let (_dir, _host, component) = faux_device();
    let interrupted = run(
        &component,
        "thread_interrupt",
        json!({ "thread": REVIEWER }),
    );
    assert_eq!(interrupted["kind"], "ok", "{interrupted}");
    assert_eq!(interrupted["interrupted"], json!(true));
    assert_eq!(interrupted["turn_id"], "t-4");
    assert_eq!(interrupted["background"]["status"], "stopped");
    let switched = run(
        &component,
        "thread_set_model",
        json!({ "thread": "reviewer", "model": "gpt" }),
    );
    assert_eq!(
        switched["model"],
        json!({ "provider": "openai", "id": "gpt-6" }),
        "{switched}"
    );
    assert_eq!(switched["model_switch"], "applied", "{switched}");
    assert_eq!(
        switched["in_effect"],
        json!({
            "model": { "provider": "openai", "id": "gpt-6" },
            "thinking_level": "low",
        }),
        "{switched}"
    );
    assert!(!_host.sent("get_state").is_empty(), "{switched}");
    assert!(_host.sent("set_thinking_level").is_empty(), "{switched}");
    let taken = run(&component, "thread_rename", json!({ "name": "reviewer" }));
    assert_eq!(taken["error"]["code"], "name_conflict", "{taken}");
    let missing = run(&component, "thread_read", json!({ "thread": "nobody" }));
    assert_eq!(missing["error"]["code"], "not_found", "{missing}");
}

#[test]
fn without_a_host_every_control_answers_device_unavailable_as_data() {
    let dir = tempfile::tempdir().expect("tempdir");
    let component = component(&dir, None, String::new());
    for (tool, args) in [
        ("thread_list", json!({})),
        ("thread_close", json!({})),
        ("thread_interrupt", json!({ "thread": REVIEWER })),
        ("thread_restart", json!({ "thread": REVIEWER })),
    ] {
        let answer = run(&component, tool, args);
        assert_eq!(
            answer["error"]["code"], "device_unavailable",
            "{tool}: {answer}"
        );
    }
}

/// One rpc host that lists a single session its engine has not finished opening.
struct OpeningHost {
    cwd: String,
}

impl RpcTransport for OpeningHost {
    fn request(
        &self,
        _socket: &str,
        command: Value,
        _durable_session_id: Option<String>,
    ) -> BoxFuture<Result<Value, String>> {
        let kind = command["type"].as_str().unwrap_or_default().to_owned();
        let frame = if kind == "list_sessions" {
            json!({ "type": "response", "command": kind, "success": true, "data": { "sessions": [
                { "sessionId": "rpc-9", "durableSessionId": OPENER, "cwd": self.cwd, "name": "opener", "status": "opening" },
            ] } })
        } else {
            json!({ "type": "response", "command": kind, "success": false, "error": "unsupported" })
        };
        Box::pin(async move { Ok(frame) })
    }
}

#[test]
fn a_control_on_a_thread_still_opening_answers_device_unavailable_naming_the_thread() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let surface: Arc<dyn ThreadHost> = Arc::new(LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: "/run/maho-test/rpc.sock".into(),
        transport: Arc::new(OpeningHost { cwd: cwd.clone() }),
        status_all: None,
        now: None,
        enumerations: None,
        registry: None,
    }));
    let component = component(&dir, Some(surface), cwd);
    let listed = run(&component, "thread_list", json!({}));
    let row = listed["threads"]
        .as_array()
        .expect("threads")
        .iter()
        .find(|row| row["thread"] == OPENER)
        .cloned()
        .expect("the opening thread is listed");
    assert_eq!(row["state"], "opening", "{listed}");
    for (tool, args) in [
        ("thread_interrupt", json!({ "thread": OPENER })),
        ("thread_restart", json!({ "thread": OPENER })),
        ("thread_close", json!({ "thread": OPENER })),
    ] {
        let refused = run(&component, tool, args);
        assert_eq!(
            refused["error"]["code"], "device_unavailable",
            "{tool}: {refused}"
        );
        assert_eq!(
            refused["error"]["details"],
            json!({ "thread": OPENER, "reason": "session_opening" }),
            "{tool}: {refused}"
        );
    }
}

#[test]
fn thread_read_with_a_delivery_id_answers_that_deliverys_outcome_without_a_host() {
    let dir = tempfile::tempdir().expect("tempdir");
    let gw_store = store(&dir);
    let enqueued = gw_store
        .enqueue(&EnqueueRequest {
            provenance: Provenance {
                workspace: "unclassified".into(),
                project: "test".into(),
                lane: None,
                session: None,
            },
            now: gw_store.now(),
            delivery_id: "d-receipt-1".into(),
            target_durable_id: REVIEWER.into(),
            sender_principal: format!("session:{BUILDER}"),
            rate_principal: None,
            sender_node: BUILDER.into(),
            sender_turn: None,
            cause_delivery_id: None,
            claimed_root_id: None,
            origin: EnvelopeOrigin::Session {
                session: BUILDER.into(),
            },
            actor: BUILDER.into(),
            body: "ping".into(),
            mode: GatewayDeliveryMode::FollowUp,
            expected_turn_id: None,
            receipt: ReceiptRef {
                idempotency_key: "d-receipt-1".into(),
                args_hash: "d-receipt-1".into(),
            },
            endpoint_kind: None,
            collapse_key: None,
            notice: None,
        })
        .expect("enqueue");
    assert!(matches!(enqueued, EnqueueOutcome::Inserted { .. }));
    let component = component(&dir, None, String::new());
    let read = |thread: &str, delivery_id: &str| {
        run(
            &component,
            "thread_read",
            json!({ "thread": thread, "delivery_id": delivery_id }),
        )
    };
    assert_eq!(
        read(REVIEWER, "d-receipt-1"),
        json!({
            "kind": "ok",
            "thread": REVIEWER,
            "delivery_id": "d-receipt-1",
            "outcome": { "kind": "pending" },
        })
    );
    assert_eq!(
        read(BUILDER, "d-receipt-1")["outcome"],
        json!({ "kind": "outcome_unavailable" }),
        "the delivery went to another thread"
    );
    for refused in [read(REVIEWER, ""), read(REVIEWER, &"x".repeat(129))] {
        assert_eq!(refused["error"]["code"], "invalid_arguments", "{refused}");
    }
}

#[test]
fn an_auto_send_to_a_running_session_steers_the_turn_its_runtime_reports() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store(&dir);
    let engine = GatewayEngine::new(GatewayEngineOptions {
        sender_provenance: Some(Arc::new(|| Provenance {
            workspace: "unclassified".into(),
            project: "test".into(),
            lane: None,
            session: None,
        })),
        store: store.clone(),
        endpoints: GatewayEndpointPort::inert(),
        resolve: Arc::new(|_, _| {
            Box::pin(async {
                GatewayResolution::Ok(GatewayTarget {
                    durable_id: REVIEWER.into(),
                    endpoint: None,
                    liveness: EndpointLiveness::Dead,
                })
            })
        }),
        now: None,
    });
    let sent = block_on(engine.deliver(GatewayDeliverRequest::new(
        GatewaySender::Session {
            durable_id: BUILDER.into(),
            name: None,
            turn_id: None,
            cause_delivery_id: None,
        },
        REVIEWER,
        "look at the failing test",
    )));
    assert!(matches!(sent, GatewayDeliveryResult::Ok { .. }), "{sent:?}");
    let admitted = Arc::new(Mutex::new(Vec::new()));
    let drain = InboxDrain::new(InboxDrainOptions {
        store,
        runtime: runtime(RuntimePhase::MidTurn, admitted.clone()),
        durable_id: REVIEWER.into(),
        session_path: Arc::new(|| None),
        now: None,
        log: None,
        notify: None,
        on_admitted: None,
        on_notice_admitted: None,
        admit_intake: None,
        wake_gated: None,
    });
    drain
        .drain(&DrainWakeEvent {
            reason: WakeReason::Start,
            delivery_ids: None,
        })
        .expect("drain");
    let inputs = admitted.lock().expect("lock");
    assert_eq!(inputs.len(), 1, "{inputs:?}");
    assert_eq!(
        inputs[0]["deliver_as"],
        serde_json::to_value(GatewayDeliveryMode::Steer).expect("mode")
    );
    assert_eq!(inputs[0]["expected_turn_id"], 7);
}

struct StatefulControlHost {
    cwd: String,
    records: Mutex<Vec<Value>>,
    model: Mutex<(String, String)>,
    thinking: Mutex<String>,
    reject_level: Option<String>,
}

impl StatefulControlHost {
    fn answer(&self, command: &Value) -> Value {
        let kind = command["type"].as_str().unwrap_or_default().to_owned();
        let ok = |data: Value| json!({ "type": "response", "command": kind, "success": true, "data": data });
        match kind.as_str() {
            "list_sessions" => ok(json!({ "sessions": [
                { "sessionId": "rpc-1", "durableSessionId": BUILDER, "cwd": self.cwd, "name": "builder", "status": "open" },
                { "sessionId": "rpc-2", "durableSessionId": REVIEWER, "cwd": self.cwd, "name": "reviewer", "status": "open" },
            ] })),
            "attach_session" | "release_attachment" => {
                json!({ "type": "response", "command": kind, "success": true })
            }
            "get_protocol_info" => ok(json!({
                "capabilities": ["unload_session", "unload_refuse_deliveries", "unload_graceful"],
            })),
            "get_available_models" => ok(json!({ "models": [
                { "provider": "anthropic", "id": "claude-opus" },
                { "provider": "openai", "id": "gpt-6" },
            ] })),
            "get_state" => {
                let (provider, id) = self.model.lock().expect("model").clone();
                let level = self.thinking.lock().expect("thinking").clone();
                ok(json!({
                    "model": { "provider": provider, "id": id },
                    "thinkingLevel": level,
                }))
            }
            "set_model" => {
                let provider = command["provider"].as_str().unwrap_or_default().to_owned();
                let id = command["modelId"].as_str().unwrap_or_default().to_owned();
                *self.model.lock().expect("model") = (provider.clone(), id.clone());
                ok(json!({ "provider": provider, "id": id }))
            }
            "get_available_thinking_levels" => ok(json!({ "levels": ["off", "medium", "max"] })),
            "set_thinking_level" => {
                let level = command["level"].as_str().unwrap_or_default().to_owned();
                if self.reject_level.as_deref() == Some(level.as_str()) {
                    json!({
                        "type": "response",
                        "command": kind,
                        "success": false,
                        "error": format!("Thinking level {level} is not supported by the active model."),
                    })
                } else {
                    *self.thinking.lock().expect("thinking") = level;
                    json!({ "type": "response", "command": kind, "success": true })
                }
            }
            "unload_session" if command.get("graceful") == Some(&json!(true)) => ok(json!({
                "outcome": "unloaded",
                "dropped": { "deliveries": ["d-queued"], "user_messages": ["draft"] },
                "graceful": { "turn": 4, "waited_ms": 900, "stopped": { "wake_sources": ["terminal"] } },
            })),
            _ => {
                json!({ "type": "response", "command": kind, "success": false, "error": "unsupported" })
            }
        }
    }

    fn sent(&self, kind: &str) -> Vec<Value> {
        self.records
            .lock()
            .expect("lock")
            .iter()
            .filter(|record| record["type"] == kind)
            .cloned()
            .collect()
    }
}

impl RpcTransport for StatefulControlHost {
    fn request(
        &self,
        _socket: &str,
        command: Value,
        _durable_session_id: Option<String>,
    ) -> BoxFuture<Result<Value, String>> {
        let frame = self.answer(&command);
        self.records.lock().expect("lock").push(command);
        Box::pin(async move { Ok(frame) })
    }
}

#[test]
fn graceful_close_and_thinking_suffix_rollback_run_through_live_surface() {
    use maho_omo_gateway::thread::control::locate::{
        LocatedControl, ThreadCall, book_of, locate_control,
    };
    use maho_omo_gateway::thread::control::operations::{close_options, close_thread_with_options};
    use maho_omo_gateway::thread::control::set_model::set_model_on;

    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let host = Arc::new(StatefulControlHost {
        cwd: cwd.clone(),
        records: Mutex::new(Vec::new()),
        model: Mutex::new(("anthropic".into(), "claude-opus".into())),
        thinking: Mutex::new("off".into()),
        reject_level: Some("xhigh".into()),
    });
    let surface: Arc<dyn ThreadHost> = Arc::new(LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: "/run/maho-test/rpc-stateful.sock".into(),
        transport: host.clone(),
        status_all: None,
        now: None,
        enumerations: None,
        registry: None,
    }));
    let now = "2026-11-22T00:00:00Z".to_owned();
    let view = block_on(surface.list_view()).expect("list_view");
    let book = book_of(&view, &[], &now);
    let call = ThreadCall {
        host: surface,
        view,
        book,
        caller_id: BUILDER.into(),
        caller_workspace_root: cwd,
        sessions_directory: None,
        remote: None,
        now,
    };
    let LocatedControl::Control(control) = block_on(locate_control(&call, "reviewer", false))
    else {
        panic!("expected live control");
    };
    let LocatedControl::Control(here_control) =
        block_on(locate_control(&call, &format!("here/{REVIEWER}"), false))
    else {
        panic!("expected live control for here/<id>");
    };
    assert_eq!(here_control.thread_id(), REVIEWER);

    let switched = block_on(set_model_on(control.as_ref(), "gpt:max", None)).expect("switch");
    assert_eq!(switched["kind"], "ok", "{switched}");
    assert_eq!(
        switched["model"],
        json!({ "provider": "openai", "id": "gpt-6" })
    );
    assert_eq!(*host.thinking.lock().expect("thinking"), "max");

    let rejected = block_on(set_model_on(control.as_ref(), "opus:xhigh", None)).expect("rejected");
    assert_eq!(rejected["kind"], "error", "{rejected}");
    assert_eq!(rejected["error"]["code"], "thinking_level_unsupported");
    assert_eq!(
        *host.model.lock().expect("model"),
        ("openai".to_owned(), "gpt-6".to_owned())
    );
    assert_eq!(*host.thinking.lock().expect("thinking"), "max");

    let closed = block_on(close_thread_with_options(
        control.as_ref(),
        close_options(None, Some(true), Some(5_000)),
    ))
    .expect("graceful close");
    assert_eq!(closed["kind"], "ok", "{closed}");
    assert_eq!(closed["closed"], true);
    assert_eq!(closed["dropped_deliveries"], json!(["d-queued"]));
    assert_eq!(closed["graceful"]["turn"], 4);
    assert_eq!(closed["graceful"]["waited_ms"], 900);
    let unloads = host.sent("unload_session");
    assert_eq!(unloads.len(), 1);
    assert_eq!(unloads[0]["graceful"], json!(true));
    assert_eq!(unloads[0]["waitMs"], json!(5_000));
    assert!(
        unloads[0]["effectId"]
            .as_str()
            .is_some_and(|id| id.starts_with("omo-thread-close:"))
    );
}

struct MultiEndpointListTransport {
    cwd: String,
}

impl RpcTransport for MultiEndpointListTransport {
    fn request(
        &self,
        socket: &str,
        command: Value,
        _durable_session_id: Option<String>,
    ) -> BoxFuture<Result<Value, String>> {
        let kind = command["type"].as_str().unwrap_or_default().to_owned();
        let reply = match (socket, kind.as_str()) {
            ("/run/maho-test/rpc.sock", "get_protocol_info") => Ok(json!({
                "type": "response",
                "command": "get_protocol_info",
                "success": true,
                "data": { "serverVersion": "5.1.79", "engineVersion": "2026.11.19-3" }
            })),
            ("/run/maho-test/rpc.sock", "list_sessions") => Ok(json!({
                "type": "response",
                "command": "list_sessions",
                "success": true,
                "data": {
                    "sessions": [{
                        "sessionId": "rpc-1",
                        "durableSessionId": BUILDER,
                        "cwd": self.cwd,
                        "status": "open",
                        "activity": "running",
                        "waiting": {
                            "kind": "rate_limit",
                            "until": "2026-11-19T05:00:45.000Z",
                            "attempt": 2,
                            "maxAttempts": 5,
                            "delayMs": 45000
                        }
                    }]
                }
            })),
            ("/run/maho-test/i-shard.sock", "get_protocol_info") => Ok(json!({
                "type": "response",
                "command": "get_protocol_info",
                "success": true,
                "data": { "serverVersion": "5.1.70" }
            })),
            ("/run/maho-test/i-shard.sock", "list_sessions") => Ok(json!({
                "type": "response",
                "command": "list_sessions",
                "success": true,
                "data": {
                    "sessions": [{
                        "sessionId": "rpc-2",
                        "durableSessionId": REVIEWER,
                        "cwd": self.cwd,
                        "name": "reviewer",
                        "status": "open",
                        "activity": "idle"
                    }]
                }
            })),
            ("/run/maho-test/t-slow.sock", "list_sessions") => {
                Err("thread RPC request timed out".to_owned())
            }
            ("/run/maho-test/t-dead.sock", "list_sessions") => {
                Err("device_unavailable:/run/maho-test/t-dead.sock".to_owned())
            }
            _ => Ok(json!({
                "type": "response",
                "command": kind,
                "success": false,
                "error": "unsupported"
            })),
        };
        Box::pin(async move { reply })
    }
}

#[test]
fn thread_list_reports_engine_version_waiting_on_unnamed_archived_incomplete_and_backlog() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace-app");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let cwd = workspace.to_string_lossy().into_owned();
    let sessions_dir = dir.path().join("sessions");
    let project_dir = sessions_dir.join(format!("{}-", session_directory_prefix(&cwd)));
    std::fs::create_dir_all(&project_dir).expect("project dir");

    let slow_id = "0cc00001-0000-4000-8000-000000000003";
    let slow_path = project_dir.join(format!("2026-11-19T01-00-00-000Z_{slow_id}.jsonl"));
    std::fs::write(
        &slow_path,
        format!(
            "{}\n{}\n",
            json!({ "type": "session", "version": 3, "id": slow_id, "cwd": cwd, "timestamp": "2026-11-19T01:00:00.000Z" }),
            json!({ "type": "message", "timestamp": "2026-11-19T01:01:00.000Z", "message": { "role": "user", "content": "investigate timeout" } }),
        ),
    )
    .expect("slow file");

    let archived_id = "0dd00001-0000-4000-8000-000000000004";
    let archived_path = project_dir.join(format!("2026-11-19T02-00-00-000Z_{archived_id}.jsonl"));
    std::fs::write(
        &archived_path,
        format!(
            "{}\n{}\n",
            json!({ "type": "session", "version": 3, "id": archived_id, "cwd": cwd, "timestamp": "2026-11-19T02:00:00.000Z" }),
            json!({ "type": "custom", "customType": "session_archived", "data": { "archived": true }, "timestamp": "2026-11-19T02:01:00.000Z" }),
        ),
    )
    .expect("archived file");

    let slow_path_str = slow_path.to_string_lossy().into_owned();
    let reports = vec![
        HostEndpointReport {
            socket: Some("/run/maho-test/rpc.sock".into()),
            reachable: true,
            session_paths: Vec::new(),
            endpoint_kind: Some(GatewayEndpointKind::RpcHost),
            alive: Some(true),
            reason: None,
        },
        HostEndpointReport {
            socket: Some("/run/maho-test/i-shard.sock".into()),
            reachable: true,
            session_paths: Vec::new(),
            endpoint_kind: Some(GatewayEndpointKind::RpcHost),
            alive: Some(true),
            reason: None,
        },
        HostEndpointReport {
            socket: Some("/run/maho-test/t-slow.sock".into()),
            reachable: false,
            session_paths: vec![slow_path_str.clone()],
            endpoint_kind: Some(GatewayEndpointKind::Tui),
            alive: Some(false),
            reason: Some("live_unresponsive".into()),
        },
        HostEndpointReport {
            socket: Some("/run/maho-test/t-dead.sock".into()),
            reachable: false,
            session_paths: Vec::new(),
            endpoint_kind: Some(GatewayEndpointKind::Tui),
            alive: Some(false),
            reason: Some("dead".into()),
        },
    ];
    let surface: Arc<dyn ThreadHost> = Arc::new(LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: "/run/maho-test/rpc.sock".into(),
        transport: Arc::new(MultiEndpointListTransport { cwd: cwd.clone() }),
        status_all: Some(Arc::new(move || Some(reports.clone()))),
        now: None,
        enumerations: None,
        registry: None,
    }));

    let store_dir = tempfile::tempdir().expect("store dir");
    let mut store_opts = GatewayStoreOptions::new(store_dir.path().to_string_lossy().into_owned());
    store_opts.now = Some(Arc::new(|| 1_000));
    let gw_store = create_gateway_store(store_opts).expect("store");
    let enqueued = gw_store
        .enqueue(&EnqueueRequest {
            provenance: Provenance {
                workspace: "unclassified".into(),
                project: "test".into(),
                lane: None,
                session: None,
            },
            now: 1_000,
            delivery_id: "d-backlog-1".into(),
            target_durable_id: REVIEWER.into(),
            sender_principal: format!("session:{BUILDER}"),
            rate_principal: None,
            sender_node: BUILDER.into(),
            sender_turn: None,
            cause_delivery_id: None,
            claimed_root_id: None,
            origin: EnvelopeOrigin::Session {
                session: BUILDER.into(),
            },
            actor: BUILDER.into(),
            body: "ping".into(),
            mode: GatewayDeliveryMode::FollowUp,
            expected_turn_id: None,
            receipt: ReceiptRef {
                idempotency_key: "d-backlog-1".into(),
                args_hash: "d-backlog-1".into(),
            },
            endpoint_kind: None,
            collapse_key: None,
            notice: None,
        })
        .expect("enqueue");
    assert!(matches!(enqueued, EnqueueOutcome::Inserted { .. }));

    let cwd_for_root = cwd.clone();
    let comp = create_gateway_thread_component(Arc::new(GatewayThreadComponentOptions {
        store: gw_store,
        runtime: runtime(RuntimePhase::Idle, Arc::new(Mutex::new(Vec::new()))),
        durable_id: BUILDER.into(),
        session_path: Arc::new(|| None),
        caller_session_id: Arc::new(|| BUILDER.to_owned()),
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
        log: None,
        host: Some(surface),
        caller_workspace_root: Arc::new(move || cwd_for_root.clone()),
        sessions_directory: Some(sessions_dir),
        remote: None,
        caller_reply_targets: Arc::new(Vec::new),
        caller_reply_senders: Arc::new(Vec::new),

        installed_engine_version: Some(Arc::new(|| {
            Some(maho_core::engine_build_identity::engine_version().to_owned())
        })),
        remote_thread_port: None,
        admit_intake: None,
    }));

    let listed = run(&comp, "thread_list", json!({}));
    assert_eq!(listed["kind"], "ok", "{listed}");
    assert_eq!(listed["listing"], "incomplete");
    assert_eq!(listed["unanswered_endpoints"], 1);
    assert!(listed.get("backlog_error").is_none());

    let threads = listed["threads"].as_array().expect("threads");
    let find_row = |id: &str| {
        threads
            .iter()
            .find(|row| row["thread"] == id)
            .cloned()
            .unwrap_or(Value::Null)
    };
    let builder = find_row(BUILDER);
    assert_eq!(builder["name"], "workspace-app");
    assert_eq!(builder["unnamed"], true);
    assert_eq!(builder["engine_version"], "2026.11.19-3");
    assert_eq!(builder["waiting_on"]["kind"], "retry");
    assert_eq!(builder["waiting_on"]["reason"], "rate_limit");
    assert_eq!(builder["waiting_on"]["attempt"], 2);
    assert_eq!(builder["waiting_on"]["max_attempts"], 5);

    let reviewer = find_row(REVIEWER);
    assert_eq!(reviewer["name"], "reviewer");
    assert!(reviewer.get("unnamed").is_none());
    assert_eq!(reviewer["engine_version"], "5.1.70");
    assert_eq!(reviewer["backlog"]["held"], 1);
    assert_eq!(reviewer["backlog"]["waiting_in_gateway"], 1);
    assert_eq!(reviewer["backlog"]["oldest_at"], "1970-01-01T00:00:01.000Z");

    let slow = find_row(slow_id);
    assert_eq!(slow["state"], "inactive");
    assert_eq!(slow["name"], "investigate timeout");
    assert_eq!(slow["unnamed"], true);
    assert_eq!(slow["error_note"], "live_unresponsive");
    assert!(find_row(archived_id).is_null());

    let archived = run(&comp, "thread_list", json!({ "state": ["archived"] }));
    let archived_rows = archived["threads"].as_array().expect("archived");
    assert_eq!(archived_rows.len(), 1);
    assert_eq!(archived_rows[0]["thread"], archived_id);
    assert_eq!(archived_rows[0]["state"], "archived");
    assert_eq!(archived_rows[0]["name"], "workspace-app");
    assert_eq!(archived_rows[0]["unnamed"], true);

    // A newer gateway store version preserves the listing and names backlog_error.
    let other =
        rusqlite::Connection::open(gateway_database_path(store_dir.path())).expect("newer binary");
    other
        .execute_batch(&format!(
            "DELETE FROM gateway_meta WHERE key = 'reader_floor'; PRAGMA user_version = {}",
            GATEWAY_MIGRATIONS.len() + 1
        ))
        .expect("bump schema");
    let broken = run(&comp, "thread_list", json!({}));
    assert_eq!(broken["kind"], "ok", "{broken}");
    assert!(
        broken["backlog_error"]
            .as_str()
            .is_some_and(|message| message.contains("newer"))
    );
    assert_eq!(broken["threads"].as_array().expect("threads").len(), 3);
}

#[test]
fn a_live_read_reports_its_permission_preset_and_queued_turns() {
    let (dir, _host, component) = faux_device();
    let gw_store = store(&dir);
    let promised = enqueue_promised_follow_up(&gw_store, "d-live", REVIEWER, BUILDER);
    let answer = run(&component, "thread_read", json!({ "thread": REVIEWER }));
    assert_eq!(answer["kind"], "ok", "{answer}");
    assert_eq!(answer["source"], "live_host", "{answer}");
    assert_eq!(answer["permission_preset"], "accept-edits", "{answer}");
    assert_eq!(
        answer["queued_turns"],
        json!([{
            "turn_id": promised.to_string(),
            "status": "queued",
            "delivery_id": "d-live",
        }]),
        "{answer}"
    );
    assert!(answer.get("queued_turns_error").is_none(), "{answer}");
    assert!(answer.get("device").is_none(), "{answer}");
}

#[test]
fn thread_retract_withdraws_the_promised_follow_up_through_the_tool_surface() {
    let (dir, _host, component) = faux_device();
    let gw_store = store(&dir);
    let promised = enqueue_promised_follow_up(&gw_store, "d-retract", REVIEWER, BUILDER);
    let answer = run(
        &component,
        "thread_retract",
        json!({ "thread": REVIEWER, "turn_id": promised.to_string() }),
    );
    assert_eq!(answer["kind"], "ok", "{answer}");
    assert_eq!(answer["thread"], REVIEWER, "{answer}");
    assert_eq!(answer["turn_id"], promised.to_string(), "{answer}");
    assert_eq!(answer["retracted"], true, "{answer}");
    assert_eq!(answer["reason"], "retracted", "{answer}");
    assert_eq!(answer["status"], "canceled", "{answer}");
    // A second retract of the same turn: `refuse_queued` refuses only a row still queued, so it answers from the
    // latest row, which is refused-retracted -- `retracted: true` again (upstream `retractQueuedTurn` classifies
    // identically), and withdraws nothing more.
    let again = run(
        &component,
        "thread_retract",
        json!({ "thread": REVIEWER, "turn_id": promised.to_string() }),
    );
    assert_eq!(again["kind"], "ok", "{again}");
    assert_eq!(again["retracted"], true, "{again}");
    assert_eq!(again["reason"], "retracted", "{again}");
    assert_eq!(again["status"], "canceled", "{again}");
}

#[test]
fn harnesses_and_devices_answer_through_the_tool_surface() {
    let (_dir, _host, component) = faux_device();
    let harnesses = run(&component, "harnesses", json!({}));
    assert_eq!(harnesses["kind"], "ok", "{harnesses}");
    let ids: Vec<&str> = harnesses["harnesses"]
        .as_array()
        .expect("harnesses")
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert!(!ids.is_empty(), "{harnesses}");
    assert!(ids.contains(&"omo"), "{harnesses}");

    let devices = run(&component, "devices", json!({}));
    assert_eq!(devices["kind"], "ok", "{devices}");
    let listed = devices["devices"].as_array().expect("devices");
    assert_eq!(listed.len(), 1, "{devices}");
    assert_eq!(listed[0]["local"], true, "{devices}");
    assert_eq!(devices["relay_error"], "no_remote", "{devices}");
}

// #15221 row 25 (PR #318 review MEDIUM 5): `thread_close` with `mine`, `thread_list` with `children_of`, and the
// SDK's hand-over and metadata change, over the same faux host.

fn opened(component: &GatewayThreadComponent, creator: &str, created: &str) {
    component
        .store
        .record_thread_creation(
            &maho_omo_gateway::thread::store_extension_facade::ThreadCreationRecord {
                creator_durable_id: creator.into(),
                created_durable_id: created.into(),
                creator_device: None,
                created_device: None,
            },
            component.store.now(),
        )
        .expect("record");
}

fn opener_of(store: &dyn GatewayStoreApi, thread: &str) -> Option<String> {
    store
        .thread_opener(thread)
        .expect("read")
        .map(|opener| opener.creator_durable_id)
}

/// Breaks the store's sub-session ledger under the running component, so every read of it fails.
fn break_ledger(dir: &tempfile::TempDir) {
    rusqlite::Connection::open(gateway_database_path(dir.path()))
        .expect("store file")
        .execute_batch("DROP TABLE thread_creations")
        .expect("drop");
}

#[test]
fn a_live_thread_the_caller_did_not_open_is_refused_not_creator_and_nothing_is_closed() {
    let (_dir, host, component) = faux_device();
    opened(&component, OPENER, REVIEWER);
    let refused = run(
        &component,
        "thread_close",
        json!({ "thread": "reviewer", "mine": true, "force": true }),
    );
    assert_eq!(refused["error"]["code"], "not_creator", "{refused}");
    assert_eq!(
        refused["error"]["details"],
        json!({ "thread": REVIEWER, "opened_by": OPENER })
    );
    assert!(host.sent("unload_session").is_empty());
}

#[test]
fn a_live_thread_the_caller_opened_closes_with_mine() {
    let (_dir, host, component) = faux_device();
    opened(&component, BUILDER, REVIEWER);
    let closed = run(
        &component,
        "thread_close",
        json!({ "thread": "reviewer", "mine": true, "force": true }),
    );
    assert_eq!(closed["kind"], "ok", "{closed}");
    assert_eq!(closed["closed"], true);
    assert!(!host.sent("unload_session").is_empty());
}

#[test]
fn a_thread_that_is_not_live_is_refused_or_answered_by_who_opened_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let sessions_dir = dir.path().join("sessions");
    let project_dir = sessions_dir.join(format!("{}-", session_directory_prefix(&cwd)));
    std::fs::create_dir_all(&project_dir).expect("project dir");
    let exited = "0ff00001-0000-4000-8000-000000000006";
    std::fs::write(
        project_dir.join(format!("2026-11-19T01-00-00-000Z_{exited}.jsonl")),
        format!(
            "{}\n",
            json!({ "type": "session", "version": 3, "id": exited, "cwd": cwd, "timestamp": "2026-11-19T01:00:00.000Z" })
        ),
    )
    .expect("session file");
    let host = Arc::new(FakeHost {
        cwd: cwd.clone(),
        records: Mutex::new(Vec::new()),
    });
    let surface: Arc<dyn ThreadHost> = Arc::new(LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket: "/run/maho-test/rpc.sock".into(),
        transport: host.clone(),
        status_all: None,
        now: None,
        enumerations: None,
        registry: None,
    }));
    let component = component_in(&dir, Some(surface), cwd, Some(sessions_dir));
    let args = json!({ "thread": exited, "mine": true, "all_scope": true });

    let refused = run(&component, "thread_close", args.clone());
    assert_eq!(refused["error"]["code"], "not_creator", "{refused}");
    assert_eq!(refused["error"]["details"]["opened_by"], Value::Null);

    opened(&component, BUILDER, exited);
    let answered = run(&component, "thread_close", args);
    assert_eq!(answered["kind"], "ok", "{answered}");
    assert_eq!(answered["thread"], exited);
    assert_eq!(answered["closed"], false);
    assert!(host.sent("unload_session").is_empty());
}

#[test]
fn children_of_lists_only_the_threads_that_thread_opened_naming_its_opener() {
    let (_dir, _host, component) = faux_device();
    opened(&component, BUILDER, REVIEWER);
    let listed = run(&component, "thread_list", json!({ "children_of": BUILDER }));
    assert_eq!(listed["kind"], "ok", "{listed}");
    let threads = listed["threads"].as_array().expect("threads");
    assert_eq!(threads.len(), 1, "{listed}");
    assert_eq!(threads[0]["thread"], REVIEWER);
    assert_eq!(threads[0]["created_by"], json!({ "thread": BUILDER }));

    let whole = run(&component, "thread_list", json!({}));
    let builder = whole["threads"]
        .as_array()
        .expect("threads")
        .iter()
        .find(|row| row["thread"] == BUILDER)
        .cloned()
        .expect("builder row");
    assert_eq!(builder.get("created_by"), None);
}

#[test]
fn an_unreadable_ledger_answers_device_unavailable_for_children_of_and_a_close_limited_to_mine() {
    let (dir, host, component) = faux_device();
    break_ledger(&dir);
    let listed = run(&component, "thread_list", json!({ "children_of": BUILDER }));
    assert_eq!(listed["error"]["code"], "device_unavailable", "{listed}");
    let whole = run(&component, "thread_list", json!({}));
    assert_eq!(whole["kind"], "ok", "{whole}");
    assert!(whole["parentage_error"].is_string(), "{whole}");

    let refused = run(
        &component,
        "thread_close",
        json!({ "thread": "reviewer", "mine": true, "force": true }),
    );
    assert_eq!(refused["error"]["code"], "device_unavailable", "{refused}");
    assert_eq!(refused["error"]["details"], json!({ "thread": REVIEWER }));
    assert!(host.sent("unload_session").is_empty());
}

fn sdk(
    dir: &tempfile::TempDir,
    caller: &'static str,
    with_surface: bool,
) -> (
    maho_omo_gateway::thread::sdk::ThreadSdk,
    Arc<dyn GatewayStoreApi>,
) {
    let cwd = dir.path().to_string_lossy().into_owned();
    let store = store(dir);
    let engine = GatewayEngine::new(GatewayEngineOptions {
        sender_provenance: None,
        store: store.clone(),
        endpoints: GatewayEndpointPort::inert(),
        resolve: Arc::new(|_, _| {
            Box::pin(async {
                GatewayResolution::Error(thread_tool_failure("not_found", "unused", "none", None))
            })
        }),
        now: None,
    });
    let control = with_surface.then(|| {
        let host: Arc<dyn ThreadHost> =
            Arc::new(LiveThreadSurface::new(LiveThreadSurfaceOptions {
                socket: "/run/maho-test/rpc.sock".into(),
                transport: Arc::new(FakeHost {
                    cwd: cwd.clone(),
                    records: Mutex::new(Vec::new()),
                }),
                status_all: None,
                now: None,
                enumerations: None,
                registry: None,
            }));
        let root = cwd.clone();
        Arc::new(maho_omo_gateway::thread::tools::ThreadToolsOptions {
            store: store.clone(),
            engine: engine.clone(),
            caller_session_id: Arc::new(move || caller.to_owned()),
            caller_name: None,
            caller_provenance: Arc::new(|| Provenance {
                workspace: "unclassified".into(),
                project: "test".into(),
                lane: None,
                session: None,
            }),
            host: Some(host),
            caller_workspace_root: Arc::new(move || root.clone()),
            sessions_directory: None,
            remote: None,
            caller_reply_targets: Arc::new(Vec::new),
            caller_reply_senders: Arc::new(Vec::new),
            installed_engine_version: None,
            on_read_failure: None,
            on_unexpected: None,
        })
    });
    let sdk = maho_omo_gateway::thread::sdk::ThreadSdk::new(
        maho_omo_gateway::thread::sdk::ThreadSdkOptions {
            agent_dir: cwd.clone(),
            cwd,
            env: std::collections::BTreeMap::new(),
            uid: 501,
            user: "qa-user".into(),
            store: store.clone(),
            engine,
            workspaces: None,
            same_device_wake: None,
            control,
        },
    );
    (sdk, store)
}

fn record_opener(store: &dyn GatewayStoreApi, creator: &str, created: &str) {
    store
        .record_thread_creation(
            &maho_omo_gateway::thread::store_extension_facade::ThreadCreationRecord {
                creator_durable_id: creator.into(),
                created_durable_id: created.into(),
                creator_device: None,
                created_device: None,
            },
            store.now(),
        )
        .expect("record");
}

#[test]
fn the_sdk_hands_a_thread_over_for_the_account_and_records_where_it_did() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (sdk, store) = sdk(&dir, "", true);
    record_opener(store.as_ref(), OPENER, REVIEWER);
    let handed = block_on(sdk.hand_over("reviewer", "builder", None, false));
    assert_eq!(
        handed,
        json!({
            "kind": "ok",
            "thread": REVIEWER,
            "created_by": { "thread": BUILDER },
            "handed_over_from": OPENER,
            "recorded_on": ["here"],
            "not_recorded": [],
        })
    );
    assert_eq!(
        opener_of(store.as_ref(), REVIEWER).as_deref(),
        Some(BUILDER)
    );

    let to_itself = block_on(sdk.hand_over("reviewer", "reviewer", None, false));
    assert_eq!(
        to_itself["error"]["code"], "invalid_arguments",
        "{to_itself}"
    );
}

#[test]
fn the_sdk_refuses_a_session_that_is_not_the_opener_and_one_it_cannot_resolve() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (as_builder, store) = sdk(&dir, BUILDER, true);
    record_opener(store.as_ref(), OPENER, REVIEWER);
    let refused = block_on(as_builder.hand_over("reviewer", "builder", None, false));
    assert_eq!(refused["error"]["code"], "not_creator", "{refused}");
    assert_eq!(opener_of(store.as_ref(), REVIEWER).as_deref(), Some(OPENER));

    let other = tempfile::tempdir().expect("tempdir");
    let (unknown, store) = sdk(&other, "unknown", true);
    record_opener(store.as_ref(), OPENER, REVIEWER);
    for answer in [
        block_on(unknown.hand_over("reviewer", "builder", None, false)),
        block_on(unknown.set_metadata("reviewer", &json!({ "role": "qa" }), false)),
    ] {
        assert_eq!(
            answer["error"]["code"], "caller_context_missing",
            "{answer}"
        );
    }
    assert_eq!(opener_of(store.as_ref(), REVIEWER).as_deref(), Some(OPENER));
    assert_eq!(store.thread_metadata(REVIEWER).expect("read"), None);
}

#[test]
fn the_sdk_sets_metadata_by_the_calling_session_and_refuses_one_over_the_limit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (sdk, store) = sdk(&dir, BUILDER, true);
    let set = block_on(sdk.set_metadata("reviewer", &json!({ "role": "qa" }), false));
    assert_eq!(
        set,
        json!({ "kind": "ok", "thread": REVIEWER, "recorded_on": ["here"], "not_recorded": [] })
    );
    let stored = store.thread_metadata(REVIEWER).expect("read").expect("set");
    assert_eq!(stored.value, json!({ "role": "qa" }));
    assert_eq!(stored.updated_by.as_deref(), Some(BUILDER));

    let refused = block_on(sdk.set_metadata("reviewer", &json!("x".repeat(4096)), false));
    assert_eq!(refused["error"]["code"], "metadata_too_large", "{refused}");
    assert_eq!(refused["error"]["details"]["limit"], 4096);
    assert_eq!(
        store
            .thread_metadata(REVIEWER)
            .expect("read")
            .expect("kept")
            .value,
        json!({ "role": "qa" })
    );
}

#[test]
fn without_a_thread_surface_the_sdk_changes_this_devices_store_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (sdk, store) = sdk(&dir, "", false);
    // No opener recorded: the new opener is recorded, as a device answering the ledger request does.
    let handed = block_on(sdk.hand_over(REVIEWER, BUILDER, Some("dev-a"), false));
    assert_eq!(handed["kind"], "ok", "{handed}");
    assert_eq!(handed["handed_over_from"], Value::Null);
    assert_eq!(
        handed["created_by"],
        json!({ "thread": BUILDER, "device": "dev-a" })
    );
    assert_eq!(
        opener_of(store.as_ref(), REVIEWER).as_deref(),
        Some(BUILDER)
    );
    // An opener recorded: the hand-over runs from it.
    let again = block_on(sdk.hand_over(REVIEWER, OPENER, None, false));
    assert_eq!(again["handed_over_from"], BUILDER, "{again}");
    assert_eq!(opener_of(store.as_ref(), REVIEWER).as_deref(), Some(OPENER));

    let set = block_on(sdk.set_metadata(REVIEWER, &json!([1, 2]), false));
    assert_eq!(set["kind"], "ok", "{set}");
    let stored = store.thread_metadata(REVIEWER).expect("read").expect("set");
    assert_eq!(stored.value, json!([1, 2]));
    assert_eq!(stored.updated_by, None);

    // A thread handed to itself is refused on this surface too, and nothing changes.
    let to_itself = block_on(sdk.hand_over(REVIEWER, REVIEWER, None, false));
    assert_eq!(
        to_itself["error"]["code"], "invalid_arguments",
        "{to_itself}"
    );
    assert_eq!(opener_of(store.as_ref(), REVIEWER).as_deref(), Some(OPENER));
}

/// A host whose every listing fails with `error`, as a dial the rpc client refused or a failure no rule expected.
struct FailingHost(String);

struct NoSessionPort;

impl maho_omo_gateway::thread::host_view::SessionCommandPort for NoSessionPort {
    fn send(&self, _command: Value) -> BoxFuture<Result<Value, String>> {
        Box::pin(async { Err("unused".to_owned()) })
    }
}

impl ThreadHost for FailingHost {
    fn list_view(
        &self,
    ) -> BoxFuture<Result<maho_omo_gateway::thread::host_view::ThreadHostView, String>> {
        let error = self.0.clone();
        Box::pin(async move { Err(error) })
    }

    fn session_port(
        &self,
        _session: &maho_omo_gateway::thread::host_view::ThreadHostSession,
    ) -> Arc<dyn maho_omo_gateway::thread::host_view::SessionCommandPort> {
        Arc::new(NoSessionPort)
    }
}

/// A component over a host failing with `error`, whose engine log lines are kept.
fn logged_component(
    dir: &tempfile::TempDir,
    error: &str,
) -> (GatewayThreadComponent, Arc<Mutex<Vec<String>>>) {
    let cwd = dir.path().to_string_lossy().into_owned();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = lines.clone();
    let host: Arc<dyn ThreadHost> = Arc::new(FailingHost(error.to_owned()));
    let component = create_gateway_thread_component(Arc::new(GatewayThreadComponentOptions {
        store: store(dir),
        runtime: runtime(RuntimePhase::Idle, Arc::new(Mutex::new(Vec::new()))),
        durable_id: BUILDER.into(),
        session_path: Arc::new(|| None),
        caller_session_id: Arc::new(|| BUILDER.to_owned()),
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
        log: Some(Arc::new(move |line: &str| {
            sink.lock().expect("log").push(line.to_owned());
        })),
        host: Some(host),
        caller_workspace_root: Arc::new(move || cwd.clone()),
        sessions_directory: None,
        remote: None,
        caller_reply_targets: Arc::new(Vec::new),
        caller_reply_senders: Arc::new(Vec::new),
        installed_engine_version: None,
        remote_thread_port: None,
        admit_intake: None,
    }));
    (component, lines)
}

/// omo cf090bf433 (`seeded-key-absent.probe.test.ts`, `seeded-unchallenged.probe.test.ts`): a dial refused for the host's
/// identity answers its code and one fixed sentence, naming neither the endpoint nor the key record (B8, #14951).
#[test]
fn an_identity_refusal_answers_its_fixed_sentence_with_no_endpoint_or_key_record() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = "/run/maho-test/seeded.sock";
    let key_record = "/home/u/.maho/rpc/keys/0b9f7e2c-1111-4222-8333-444455556666";
    let (component, lines) = logged_component(
        &dir,
        &format!(
            "host_identity_unproven:{socket}: no key record {key_record}; set SENPI_RPC_KEY_ROOT to the host's agent dir"
        ),
    );
    let located = run(&component, "thread_list", json!({}));
    assert_eq!(located["kind"], "error", "{located}");
    assert_eq!(located["error"]["code"], "internal_error");
    assert_eq!(
        located["error"]["message"],
        "Thread operation failed: host_identity_unproven: no usable key record names this endpoint; set SENPI_RPC_KEY_ROOT to the host's agent dir"
    );
    let text = located.to_string();
    assert!(!text.contains(socket), "{text}");
    assert!(!text.contains(key_record), "{text}");
    // A known refusal is no unexpected failure: nothing is logged for it.
    assert!(lines.lock().expect("log").is_empty());
}

/// omo 663edb2dba: an unexpected failure answers fixed text, and its value reaches only the engine's log (B8, #14951).
#[test]
fn an_unexpected_failure_answers_fixed_text_and_its_value_reaches_only_the_engine_log() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (component, lines) =
        logged_component(&dir, "sqlite gave up at /secret/agent/dir/gateway.db");
    let answer = run(
        &component,
        "thread_interrupt",
        json!({ "thread": "reviewer" }),
    );
    assert_eq!(answer["error"]["code"], "internal_error", "{answer}");
    assert_eq!(
        answer["error"]["message"],
        "The thread operation failed unexpectedly."
    );
    assert!(!answer.to_string().contains("/secret"), "{answer}");
    let logged = lines.lock().expect("log").clone();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(
        logged[0].contains("sqlite gave up at /secret/agent/dir/gateway.db"),
        "{logged:?}"
    );
}

/// omo cf090bf433: B8 reaches the SDK's port. A store the SDK cannot read answers without the store's text, which goes
/// to the SDK's own port, and the answer names the file that port wrote.
#[test]
fn the_sdks_port_receives_an_unreadable_store_and_the_answer_names_only_its_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (sdk, _store) = sdk(&dir, "", false);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let sdk = sdk.with_unexpected_port(Arc::new(move |error: &str| {
        sink.lock().expect("port").push(error.to_owned());
        maho_omo_gateway::thread::errors::UnexpectedLogged::Written(
            "/home/u/.maho/logs/thread-unexpected.log".to_owned(),
        )
    }));
    break_ledger(&dir);
    let handed = block_on(sdk.hand_over(REVIEWER, BUILDER, None, false));
    assert_eq!(handed["error"]["code"], "device_unavailable", "{handed}");
    assert_eq!(
        handed["error"]["message"],
        format!(
            "A hand-over needs this device's record of who opened {REVIEWER}, and it could not be read. The details are in /home/u/.maho/logs/thread-unexpected.log."
        )
    );
    let seen = seen.lock().expect("port").clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(!seen[0].is_empty(), "{seen:?}");
    assert!(!handed.to_string().contains(&seen[0]), "{handed}");
}

#[test]
fn the_sdks_port_receives_host_failures_through_hand_over_and_set_metadata() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let store = store(&dir);
    let engine = GatewayEngine::new(GatewayEngineOptions {
        sender_provenance: None,
        store: store.clone(),
        endpoints: GatewayEndpointPort::inert(),
        resolve: Arc::new(|_, _| {
            Box::pin(async {
                GatewayResolution::Error(thread_tool_failure("not_found", "unused", "none", None))
            })
        }),
        now: None,
    });
    let host: Arc<dyn ThreadHost> =
        Arc::new(FailingHost("host broke at /secret/socket.sock".to_owned()));
    let control_seen = Arc::new(Mutex::new(Vec::new()));
    let control_sink = Arc::clone(&control_seen);
    let root = cwd.clone();
    let control = Arc::new(maho_omo_gateway::thread::tools::ThreadToolsOptions {
        store: store.clone(),
        engine: engine.clone(),
        caller_session_id: Arc::new(|| OPENER.to_owned()),
        caller_name: None,
        caller_provenance: Arc::new(|| Provenance {
            workspace: "unclassified".into(),
            project: "test".into(),
            lane: None,
            session: None,
        }),
        host: Some(host),
        caller_workspace_root: Arc::new(move || root.clone()),
        sessions_directory: None,
        remote: None,
        caller_reply_targets: Arc::new(Vec::new),
        caller_reply_senders: Arc::new(Vec::new),
        installed_engine_version: None,
        on_read_failure: None,
        on_unexpected: Some(Arc::new(move |error: &str| {
            control_sink.lock().expect("lock").push(error.to_owned());
            maho_omo_gateway::thread::errors::UnexpectedLogged::Nothing
        })),
    });
    let sdk_seen = Arc::new(Mutex::new(Vec::new()));
    let sdk_sink = Arc::clone(&sdk_seen);
    let sdk = maho_omo_gateway::thread::sdk::ThreadSdk::new(
        maho_omo_gateway::thread::sdk::ThreadSdkOptions {
            agent_dir: cwd.clone(),
            cwd,
            env: std::collections::BTreeMap::new(),
            uid: 501,
            user: "qa-user".into(),
            store,
            engine,
            workspaces: None,
            same_device_wake: None,
            control: Some(control),
        },
    )
    .with_unexpected_port(Arc::new(move |error: &str| {
        sdk_sink.lock().expect("lock").push(error.to_owned());
        maho_omo_gateway::thread::errors::UnexpectedLogged::Written(
            "/home/u/.maho/logs/sdk-unexpected.log".to_owned(),
        )
    }));

    let handed = block_on(sdk.hand_over(REVIEWER, BUILDER, None, false));
    assert_eq!(handed["error"]["code"], "internal_error", "{handed}");
    assert!(!handed.to_string().contains("/secret"), "{handed}");
    assert!(
        handed["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("/home/u/.maho/logs/sdk-unexpected.log")),
        "{handed}"
    );

    let updated = block_on(sdk.set_metadata(REVIEWER, &json!({ "role": "qa" }), false));
    assert_eq!(updated["error"]["code"], "internal_error", "{updated}");
    assert!(!updated.to_string().contains("/secret"), "{updated}");
    assert!(
        updated["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("/home/u/.maho/logs/sdk-unexpected.log")),
        "{updated}"
    );
    assert_eq!(sdk_seen.lock().expect("lock").len(), 2);
    assert!(control_seen.lock().expect("lock").is_empty());
}

// #15901 `thread_restart`: moves a thread onto the newest engine installed on the device that holds it, keeping its
// id, its transcript and the messages its gateway holds. A thread in use is refused unless `interrupt` aborts that
// work first, and a thread an interactive terminal holds is refused naming that terminal.

const OLD_ENGINE: &str = "2026.11.19-3";
const INSTALLED_ENGINE: &str = "2026.12.9";
const RESTARTED: &str = "0aa00001-0000-4000-8000-000000000011";
const RESTART_ROUTE: &str = "rpc-restarted";

/// A faux host endpoint holding one restartable thread: what its engine reports for `get_state`, what `interrupt`
/// answers, the engine version its protocol names, and the engine it reopens onto once the thread is unloaded.
struct RestartHost {
    cwd: String,
    terminal: bool,
    records: Mutex<Vec<Value>>,
    loaded: Mutex<bool>,
    activity: Option<String>,
    engine: Mutex<String>,
    reopened_engine: String,
    next_reopened_engine: Mutex<Option<String>>,
    state_before: Value,
    state_after_interrupt: Value,
    interrupt_reply: Value,
    interrupted: Mutex<bool>,
}

impl RestartHost {
    fn answer(&self, command: &Value) -> Value {
        let kind = command["type"].as_str().unwrap_or_default().to_owned();
        let ok = |data: Value| json!({ "type": "response", "command": kind, "success": true, "data": data });
        match kind.as_str() {
            "list_sessions" => {
                if !*self.loaded.lock().expect("loaded") {
                    return ok(json!({ "sessions": [] }));
                }
                let mut row = json!({
                    "sessionId": RESTART_ROUTE,
                    "durableSessionId": RESTARTED,
                    "cwd": self.cwd,
                    "name": "local peer",
                    "status": "open",
                });
                if let Some(activity) = &self.activity
                    && let Some(fields) = row.as_object_mut()
                {
                    fields.insert("activity".into(), json!(activity));
                }
                ok(json!({ "sessions": [row] }))
            }
            "get_protocol_info" => ok(json!({
                "engineVersion": self.engine.lock().expect("engine").clone(),
                "capabilities": ["unload_session", "unload_refuse_deliveries", "unload_graceful"],
            })),
            "attach_session" | "release_attachment" | "set_session_name" => {
                json!({ "type": "response", "command": kind, "success": true })
            }
            "get_state" => ok(if *self.interrupted.lock().expect("interrupted") {
                self.state_after_interrupt.clone()
            } else {
                self.state_before.clone()
            }),
            "interrupt" => {
                *self.interrupted.lock().expect("interrupted") = true;
                ok(self.interrupt_reply.clone())
            }
            "unload_session" => {
                *self.loaded.lock().expect("loaded") = false;
                let next = self
                    .next_reopened_engine
                    .lock()
                    .expect("next")
                    .take()
                    .unwrap_or_else(|| self.reopened_engine.clone());
                *self.engine.lock().expect("engine") = next;
                ok(
                    json!({ "outcome": "unloaded", "dropped": { "deliveries": [], "user_messages": [] } }),
                )
            }
            "open_session" => {
                *self.loaded.lock().expect("loaded") = true;
                ok(json!({
                    "sessionId": RESTART_ROUTE,
                    "durableSessionId": RESTARTED,
                    "cwd": self.cwd,
                    "name": "local peer",
                    "status": "open",
                }))
            }
            _ => {
                json!({ "type": "response", "command": kind, "success": false, "error": "unsupported" })
            }
        }
    }

    fn sent(&self, kind: &str) -> Vec<Value> {
        self.records
            .lock()
            .expect("lock")
            .iter()
            .filter(|record| record["type"] == kind)
            .cloned()
            .collect()
    }
}

impl RpcTransport for RestartHost {
    fn request(
        &self,
        _socket: &str,
        command: Value,
        _durable_session_id: Option<String>,
    ) -> BoxFuture<Result<Value, String>> {
        let frame = self.answer(&command);
        self.records.lock().expect("lock").push(command);
        Box::pin(async move { Ok(frame) })
    }
}

struct Restartable {
    host: Arc<RestartHost>,
    component: GatewayThreadComponent,
    session_path: String,
    cwd: String,
    /// Held last so the store and the session file outlive the component that reads them.
    _dir: tempfile::TempDir,
}

/// One restartable thread on this device: `RESTARTED` on `OLD_ENGINE`, held by a faux host endpoint, with its session
/// file where the address book finds it after the unload, and `INSTALLED_ENGINE` installed here.
fn restartable(configure: impl FnOnce(&mut RestartHost)) -> Restartable {
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let sessions_dir = dir.path().join("sessions");
    let project_dir = sessions_dir.join(format!("{}-", session_directory_prefix(&cwd)));
    std::fs::create_dir_all(&project_dir).expect("project dir");
    let session_path = project_dir.join(format!("2026-12-10T00-00-00-000Z_{RESTARTED}.jsonl"));
    std::fs::write(
        &session_path,
        format!(
            "{}\n",
            json!({
                "type": "session",
                "version": 3,
                "id": RESTARTED,
                "cwd": cwd,
                "timestamp": "2026-12-10T00:00:00.000Z",
            })
        ),
    )
    .expect("session file");
    let mut host = RestartHost {
        cwd: cwd.clone(),
        terminal: false,
        records: Mutex::new(Vec::new()),
        loaded: Mutex::new(true),
        activity: None,
        engine: Mutex::new(OLD_ENGINE.to_owned()),
        reopened_engine: INSTALLED_ENGINE.to_owned(),
        next_reopened_engine: Mutex::new(None),
        state_before: json!({ "isStreaming": false }),
        state_after_interrupt: json!({ "isStreaming": false }),
        interrupt_reply: json!({
            "interrupted": true,
            "turnId": "t-1",
            "background": { "stopped": [], "failed": [] },
        }),
        interrupted: Mutex::new(false),
    };
    configure(&mut host);
    let host = Arc::new(host);
    let socket = if host.terminal {
        "/run/maho-test/tui.sock"
    } else {
        "/run/maho-test/rpc.sock"
    }
    .to_owned();
    let kind = if host.terminal {
        GatewayEndpointKind::Tui
    } else {
        GatewayEndpointKind::RpcHost
    };
    let reports = vec![HostEndpointReport {
        socket: Some(socket.clone()),
        reachable: true,
        session_paths: Vec::new(),
        endpoint_kind: Some(kind),
        alive: Some(true),
        reason: None,
    }];
    let surface: Arc<dyn ThreadHost> = Arc::new(LiveThreadSurface::new(LiveThreadSurfaceOptions {
        socket,
        transport: host.clone(),
        status_all: Some(Arc::new(move || Some(reports.clone()))),
        now: None,
        enumerations: None,
        registry: None,
    }));
    let component = component_with_installed(
        &dir,
        Some(surface),
        cwd.clone(),
        Some(sessions_dir),
        Some(INSTALLED_ENGINE),
    );
    Restartable {
        host,
        component,
        session_path: session_path.to_string_lossy().into_owned(),
        cwd,
        _dir: dir,
    }
}

#[test]
fn a_restart_reopens_the_thread_under_the_same_id_from_its_own_transcript_and_lists_the_installed_engine()
 {
    let restartable = restartable(|_| {});
    let answered = run(
        &restartable.component,
        "thread_restart",
        json!({ "thread": RESTARTED }),
    );
    assert_eq!(
        answered,
        json!({
            "kind": "ok",
            "thread": RESTARTED,
            "restarted": true,
            "previous_engine_version": OLD_ENGINE,
            "engine_version": INSTALLED_ENGINE,
            "installed_version": INSTALLED_ENGINE,
        })
    );
    // Unloaded without a close recorded on request (no `effectId`, omo#14648): the wake sweep settles nothing queued
    // before the restart, and the reopened session drains it once, as any start-up does (#16079).
    let unloaded = restartable.host.sent("unload_session");
    assert_eq!(unloaded.len(), 1, "{unloaded:?}");
    assert!(unloaded[0].get("effectId").is_none(), "{unloaded:?}");
    assert_eq!(unloaded[0]["sessionId"], RESTART_ROUTE);
    let opened = restartable.host.sent("open_session");
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(opened[0]["sessionPath"], restartable.session_path);
    assert_eq!(opened[0]["cwd"], restartable.cwd);
    let listed = run(&restartable.component, "thread_list", json!({}));
    let row = listed["threads"]
        .as_array()
        .expect("threads")
        .iter()
        .find(|row| row["thread"] == RESTARTED)
        .cloned()
        .expect("the restarted thread is listed");
    assert_eq!(row["engine_version"], INSTALLED_ENGINE, "{listed}");
    assert!(row.get("engine_outdated").is_none(), "{listed}");
}

#[test]
fn a_thread_running_a_turn_is_refused_busy_naming_the_turn_and_nothing_is_unloaded() {
    let restartable = restartable(|host| host.activity = Some("running".to_owned()));
    let refused = run(
        &restartable.component,
        "thread_restart",
        json!({ "thread": RESTARTED }),
    );
    assert_eq!(refused["kind"], "error", "{refused}");
    assert_eq!(refused["error"]["code"], "turn_active", "{refused}");
    assert_eq!(
        refused["error"]["details"],
        json!({
            "thread": RESTARTED,
            "reason": "busy",
            "in_use": "turn",
            "retry_with": { "interrupt": true },
        })
    );
    assert_eq!(
        refused["error"]["message"],
        format!("Thread {RESTARTED} is running a turn, so it was not restarted.")
    );
    assert!(restartable.host.sent("unload_session").is_empty());
    assert!(restartable.host.sent("interrupt").is_empty());
}

#[test]
fn an_idle_listed_thread_whose_engine_reports_work_is_refused_busy_naming_that_work() {
    // Unloading a thread in use loses the work in flight: a compaction, the messages queued in its engine (they live in
    // the engine's memory, not in the gateway), or background jobs and children its last turn left running.
    for (in_use, before) in [
        ("compacting", json!({ "isCompacting": true })),
        ("queued_messages", json!({ "pendingMessageCount": 2 })),
        (
            "background_work",
            json!({ "lifecycle": { "state": "waiting_background", "waitingOn": { "background": [{ "kind": "bash" }] } } }),
        ),
        (
            "background_work",
            json!({ "lifecycle": { "state": "waiting_children", "waitingOn": { "children": 1 } } }),
        ),
        ("turn", json!({ "isStreaming": true })),
    ] {
        let restartable = restartable(|host| host.state_before = before.clone());
        let refused = run(
            &restartable.component,
            "thread_restart",
            json!({ "thread": RESTARTED }),
        );
        assert_eq!(
            refused["error"]["code"], "turn_active",
            "{in_use}: {refused}"
        );
        assert_eq!(
            refused["error"]["details"],
            json!({
                "thread": RESTARTED,
                "reason": "busy",
                "in_use": in_use,
                "retry_with": { "interrupt": true },
            }),
            "{in_use}: {refused}"
        );
        assert!(
            restartable.host.sent("unload_session").is_empty(),
            "{in_use}: {refused}"
        );
        assert!(
            restartable.host.sent("interrupt").is_empty(),
            "{in_use}: {refused}"
        );
    }
}

#[test]
fn a_compacting_thread_aborted_first_restarts() {
    let restartable = restartable(|host| host.state_before = json!({ "isCompacting": true }));
    let answered = run(
        &restartable.component,
        "thread_restart",
        json!({ "thread": RESTARTED, "interrupt": true }),
    );
    assert_eq!(answered["kind"], "ok", "{answered}");
    assert_eq!(answered["restarted"], json!(true));
    let interrupts = restartable.host.sent("interrupt");
    assert_eq!(interrupts.len(), 1, "{interrupts:?}");
    assert_eq!(interrupts[0]["background"], "stop");
    assert_eq!(restartable.host.sent("unload_session").len(), 1);
}

#[test]
fn a_thread_still_compacting_after_the_abort_is_refused_abort_incomplete_and_nothing_is_unloaded() {
    let restartable = restartable(|host| {
        host.state_before = json!({ "isCompacting": true });
        host.state_after_interrupt = json!({ "isCompacting": true });
    });
    let refused = run(
        &restartable.component,
        "thread_restart",
        json!({ "thread": RESTARTED, "interrupt": true }),
    );
    assert_eq!(refused["kind"], "error", "{refused}");
    assert_eq!(refused["error"]["code"], "turn_active", "{refused}");
    assert_eq!(
        refused["error"]["details"],
        json!({
            "thread": RESTARTED,
            "reason": "abort_incomplete",
            "in_use": "compacting",
        })
    );
    assert_eq!(restartable.host.sent("interrupt").len(), 1);
    assert!(restartable.host.sent("unload_session").is_empty());
}

#[test]
fn a_background_job_the_abort_could_not_stop_is_refused_abort_incomplete_naming_the_job() {
    let failed = json!({ "kind": "bash", "id": "job-7", "reason": "kill_failed" });
    let restartable = restartable(|host| {
        host.activity = Some("running".to_owned());
        host.interrupt_reply = json!({
            "interrupted": true,
            "turnId": "t-1",
            "background": { "stopped": [], "failed": [failed.clone()] },
        });
    });
    let refused = run(
        &restartable.component,
        "thread_restart",
        json!({ "thread": RESTARTED, "interrupt": true }),
    );
    assert_eq!(refused["kind"], "error", "{refused}");
    assert_eq!(refused["error"]["code"], "turn_active", "{refused}");
    assert_eq!(
        refused["error"]["details"],
        json!({
            "thread": RESTARTED,
            "reason": "abort_incomplete",
            "in_use": "background_work",
            "background_failed": [{ "kind": "bash", "id": "job-7", "reason": "kill_failed" }],
        }),
        "{refused}"
    );
    assert!(restartable.host.sent("unload_session").is_empty());
}

#[test]
fn a_thread_running_a_turn_aborted_first_restarts() {
    let restartable = restartable(|host| host.activity = Some("running".to_owned()));
    let answered = run(
        &restartable.component,
        "thread_restart",
        json!({ "thread": RESTARTED, "interrupt": true }),
    );
    assert_eq!(answered["kind"], "ok", "{answered}");
    assert_eq!(answered["restarted"], json!(true));
    assert_eq!(answered["engine_version"], INSTALLED_ENGINE);
    assert_eq!(restartable.host.sent("interrupt").len(), 1);
    assert_eq!(restartable.host.sent("unload_session").len(), 1);
}

#[test]
fn a_thread_an_interactive_terminal_holds_is_refused_terminal_held_naming_the_terminal() {
    let restartable = restartable(|host| host.terminal = true);
    let refused = run(
        &restartable.component,
        "thread_restart",
        json!({ "thread": RESTARTED }),
    );
    assert_eq!(refused["kind"], "error", "{refused}");
    assert_eq!(refused["error"]["code"], "unsupported", "{refused}");
    assert_eq!(
        refused["error"]["details"],
        json!({ "thread": RESTARTED, "reason": "terminal_held", "terminal": "local peer" })
    );
    assert!(
        refused["error"]["next_action"]
            .as_str()
            .expect("next_action")
            .contains("Quit omo in the terminal running \"local peer\"")
    );
    assert!(restartable.host.sent("unload_session").is_empty());
}

#[test]
fn a_thread_already_on_the_installed_engine_answers_restarted_false_and_nothing_is_unloaded() {
    let restartable =
        restartable(|host| *host.engine.lock().expect("engine") = INSTALLED_ENGINE.to_owned());
    let answered = run(
        &restartable.component,
        "thread_restart",
        json!({ "thread": RESTARTED }),
    );
    assert_eq!(
        answered,
        json!({
            "kind": "ok",
            "thread": RESTARTED,
            "restarted": false,
            "reason": "already_current",
            "engine_version": INSTALLED_ENGINE,
            "installed_version": INSTALLED_ENGINE,
        })
    );
    assert!(restartable.host.sent("unload_session").is_empty());
}

#[test]
fn a_host_that_reopens_the_thread_on_the_old_engine_answers_not_applied_with_both_versions() {
    let restartable = restartable(|host| host.reopened_engine = OLD_ENGINE.to_owned());
    let refused = run(
        &restartable.component,
        "thread_restart",
        json!({ "thread": RESTARTED }),
    );
    assert_eq!(refused["kind"], "error", "{refused}");
    assert_eq!(refused["error"]["code"], "not_applied", "{refused}");
    assert_eq!(
        refused["error"]["message"],
        format!(
            "Thread {RESTARTED} was reopened, but its host still runs engine {OLD_ENGINE}, older than the {INSTALLED_ENGINE} installed here."
        )
    );
    let details = refused["error"]["details"].as_object().expect("details");
    assert_eq!(details.get("thread"), Some(&json!(RESTARTED)));
    assert_eq!(details.get("reason"), Some(&json!("host_not_handed_over")));
    assert_eq!(details.get("engine_version"), Some(&json!(OLD_ENGINE)));
    assert_eq!(
        details.get("previous_engine_version"),
        Some(&json!(OLD_ENGINE))
    );
    assert_eq!(
        details.get("installed_version"),
        Some(&json!(INSTALLED_ENGINE))
    );
    assert_eq!(details.get("restarted"), Some(&json!(true)));
    assert_eq!(details.get("kind"), None);
}

#[test]
fn unkeyed_consecutive_restarts_succeed_after_host_handoff() {
    let restartable = restartable(|host| {
        *host.next_reopened_engine.lock().expect("next") = Some(OLD_ENGINE.to_owned());
    });
    let first = run(
        &restartable.component,
        "thread_restart",
        json!({ "thread": RESTARTED }),
    );
    assert_eq!(first["error"]["code"], "not_applied", "{first}");

    let second = run(
        &restartable.component,
        "thread_restart",
        json!({ "thread": RESTARTED }),
    );
    assert_eq!(second["kind"], "ok", "{second}");
    assert_eq!(second["restarted"], json!(true), "{second}");
    assert_eq!(
        second["engine_version"],
        json!(INSTALLED_ENGINE),
        "{second}"
    );
    assert_eq!(restartable.host.sent("open_session").len(), 2);
}

#[test]
fn a_restart_of_a_thread_whose_reopen_fails_answers_the_reopen_failure_naming_the_unload() {
    // The session file is gone, so the reopen has nothing to open under the same id.
    let restartable = restartable(|_| {});
    std::fs::remove_file(&restartable.session_path).expect("remove session file");
    let refused = run(
        &restartable.component,
        "thread_restart",
        json!({ "thread": RESTARTED }),
    );
    assert_eq!(refused["kind"], "error", "{refused}");
    let message = refused["error"]["message"].as_str().expect("message");
    assert!(
        message.starts_with(&format!(
            "Thread {RESTARTED} was unloaded for the restart, but reopening it failed: "
        )),
        "{refused}"
    );
    let details = refused["error"]["details"].as_object().expect("details");
    assert_eq!(details.get("thread"), Some(&json!(RESTARTED)));
    assert_eq!(details.get("unloaded"), Some(&json!(true)));
    assert_eq!(details.get("reopened"), Some(&json!(false)));
    assert_eq!(restartable.host.sent("unload_session").len(), 1);
    assert!(restartable.host.sent("open_session").is_empty());
}
