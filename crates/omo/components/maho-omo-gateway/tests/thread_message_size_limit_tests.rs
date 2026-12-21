use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use futures::executor::block_on;
use serde_json::{Value, json};

use maho_omo_gateway::thread::adapter::{BoxFuture, EndpointLiveness, GatewayEndpointPort};
use maho_omo_gateway::thread::constants::TARGET_MAX_BYTES;
use maho_omo_gateway::thread::contracts_create_params::{
    THREAD_MESSAGE_MAX_BYTES, check_thread_message_size,
};
use maho_omo_gateway::thread::engine::{
    GatewayDeliverRequest, GatewayEngine, GatewayEngineOptions, GatewayResolution, GatewayTarget,
};
use maho_omo_gateway::thread::errors::thread_tool_failure;
use maho_omo_gateway::thread::remote::{
    RemoteAddress, RemoteSendOptions, RemoteThreadPort, with_remote_thread_tools,
    with_remote_thread_tools_receipted,
};
use maho_omo_gateway::thread::sdk::{ThreadSdk, ThreadSdkOptions};
use maho_omo_gateway::thread::store::{GatewayStoreOptions, create_gateway_store};
use maho_omo_gateway::thread::store_api::GatewayStoreApi;
use maho_omo_gateway::thread::tools::{ThreadTool, ThreadToolsOptions, create_thread_tools};
use maho_omo_gateway::thread::types::{
    GatewayDeliveryMode, GatewayDeliveryResult, GatewaySender, Provenance,
};

const LOCAL_TARGET: &str = "0bb00001-0000-4000-8000-000000000002";
const CALLER_ID: &str = "0aa00001-0000-4000-8000-000000000001";

#[derive(Default)]
struct RecordingRemote {
    sent: Mutex<Vec<(RemoteAddress, String, RemoteSendOptions)>>,
}

impl RemoteThreadPort for RecordingRemote {
    fn send(
        &self,
        address: RemoteAddress,
        message: String,
        mode: Option<GatewayDeliveryMode>,
    ) -> BoxFuture<Value> {
        self.send_with_options(
            address,
            message,
            RemoteSendOptions {
                mode,
                ..RemoteSendOptions::default()
            },
        )
    }

    fn send_with_options(
        &self,
        address: RemoteAddress,
        message: String,
        options: RemoteSendOptions,
    ) -> BoxFuture<Value> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((address.clone(), message, options));
        Box::pin(async move {
            json!({ "kind": "ok", "thread": address.session, "device": address.device })
        })
    }
}

struct World {
    _dir: tempfile::TempDir,
    store: Arc<dyn GatewayStoreApi>,
    engine: GatewayEngine,
    tools: Vec<ThreadTool>,
    remote: Arc<RecordingRemote>,
    sdk: ThreadSdk,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn GatewayStoreApi> =
            create_gateway_store(GatewayStoreOptions::new(dir.path().to_string_lossy()))
                .expect("store");
        let engine = GatewayEngine::new(GatewayEngineOptions {
            sender_provenance: Some(Arc::new(|| Provenance {
                workspace: "w".to_owned(),
                project: "p".to_owned(),
                lane: None,
                session: None,
            })),
            store: store.clone(),
            endpoints: GatewayEndpointPort::inert(),
            resolve: Arc::new(|target: &str, _all_scope: bool| {
                let target = target.to_owned();
                Box::pin(async move {
                    GatewayResolution::Ok(GatewayTarget {
                        durable_id: target,
                        endpoint: None,
                        liveness: EndpointLiveness::Dead,
                    })
                })
            }),
            now: None,
        });
        let options = Arc::new(ThreadToolsOptions {
            store: store.clone(),
            engine: engine.clone(),
            caller_session_id: Arc::new(|| CALLER_ID.to_owned()),
            caller_name: None,
            caller_provenance: Arc::new(|| Provenance {
                workspace: "w".to_owned(),
                project: "p".to_owned(),
                lane: None,
                session: None,
            }),
            host: None,
            caller_workspace_root: Arc::new(|| "/tmp/project".to_owned()),
            sessions_directory: None,
            remote: None,
            caller_reply_targets: Arc::new(Vec::new),
            caller_reply_senders: Arc::new(Vec::new),
            installed_engine_version: None,
            on_read_failure: None,
            on_unexpected: None,
        });
        let remote = Arc::new(RecordingRemote::default());
        let tools = with_remote_thread_tools(
            create_thread_tools(options),
            remote.clone() as Arc<dyn RemoteThreadPort>,
        );
        let sdk = ThreadSdk::new(ThreadSdkOptions {
            agent_dir: dir.path().to_string_lossy().into_owned(),
            cwd: "/tmp/project".to_owned(),
            env: BTreeMap::new(),
            uid: 501,
            user: "qa".to_owned(),
            store: store.clone(),
            engine: engine.clone(),
            workspaces: None,
            same_device_wake: None,
            control: None,
        });
        Self {
            _dir: dir,
            store,
            engine,
            tools,
            remote,
            sdk,
        }
    }

    fn run_tool(&self, name: &str, call_id: &str, args: Value) -> Value {
        let tool = self
            .tools
            .iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("missing tool {name}"));
        block_on((tool.execute)(call_id, args))
    }

    fn remote_count(&self) -> usize {
        self.remote
            .sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

fn max_multibyte_2b() -> String {
    "é".repeat(16_384)
}

fn over_multibyte_2b() -> String {
    "é".repeat(16_385)
}

fn max_ascii() -> String {
    "x".repeat(32_768)
}

fn over_ascii() -> String {
    "x".repeat(32_769)
}

fn max_multibyte_4b() -> String {
    "😀".repeat(8_192)
}

fn over_multibyte_4b() -> String {
    format!("{}a", "😀".repeat(8_192))
}

#[test]
fn exact_32k_utf8_payloads_succeed_and_preserve_payload_on_local_remote_and_sdk() {
    let cases = [
        ("2b", max_multibyte_2b()),
        ("ascii", max_ascii()),
        ("4b", max_multibyte_4b()),
    ];
    for (label, payload) in cases {
        assert_eq!(payload.len(), THREAD_MESSAGE_MAX_BYTES, "{label}");

        let w = World::new();
        let res = w.run_tool(
            "thread_send",
            &format!("ok-local-tool-{label}"),
            json!({ "thread": LOCAL_TARGET, "message": payload }),
        );
        assert_eq!(res["kind"], "ok", "{label}: {res}");
        let rows = w.store.list(Some(LOCAL_TARGET), None, None).expect("list");
        assert_eq!(rows.len(), 1, "{label}");
        assert_eq!(rows[0].body, payload, "{label}");
        assert_eq!(rows[0].bytes, THREAD_MESSAGE_MAX_BYTES as i64, "{label}");

        let w_sdk = World::new();
        let sdk_res = block_on(w_sdk.sdk.send(LOCAL_TARGET, &payload, None));
        assert!(
            matches!(sdk_res, GatewayDeliveryResult::Ok { .. }),
            "{label}: {sdk_res:?}"
        );
        let sdk_rows = w_sdk
            .store
            .list(Some(LOCAL_TARGET), None, None)
            .expect("list");
        assert_eq!(sdk_rows.len(), 1, "{label}");
        assert_eq!(sdk_rows[0].body, payload, "{label}");
        assert_eq!(
            sdk_rows[0].bytes, THREAD_MESSAGE_MAX_BYTES as i64,
            "{label}"
        );

        let w_rem = World::new();
        let rem_res = w_rem.run_tool(
            "thread_send",
            &format!("ok-remote-tool-{label}"),
            json!({ "thread": "peer/dur-on-b", "message": payload }),
        );
        assert_eq!(rem_res["kind"], "ok", "{label}: {rem_res}");
        let sent = w_rem
            .remote
            .sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(sent.len(), 1, "{label}");
        assert_eq!(sent[0].1, payload, "{label}");
    }
}

#[test]
fn oversized_payloads_refuse_with_message_too_large_and_zero_mutations() {
    let cases = [
        ("2b", over_multibyte_2b(), 32_770usize),
        ("ascii", over_ascii(), 32_769usize),
        ("4b", over_multibyte_4b(), 32_769usize),
    ];
    for (label, payload, expected_bytes) in cases {
        assert_eq!(payload.len(), expected_bytes, "{label}");

        for tool_name in ["thread_send", "thread_handoff"] {
            for target in [LOCAL_TARGET, "peer/dur-on-b"] {
                let w = World::new();
                let before = w.store.stats();
                let res = w.run_tool(
                    tool_name,
                    &format!("over-{tool_name}-{label}"),
                    json!({ "thread": target, "message": payload }),
                );
                assert_eq!(res["kind"], "error", "{tool_name}/{target}/{label}");
                assert_eq!(res["error"]["code"], "message_too_large");
                assert_eq!(
                    res["error"]["details"],
                    json!({ "field": "message", "bytes": expected_bytes, "limit": THREAD_MESSAGE_MAX_BYTES })
                );
                assert!(w.store.list(None, None, None).expect("list").is_empty());
                assert_eq!(w.remote_count(), 0);
                assert_eq!(w.store.stats().transactions, before.transactions);
            }
        }

        let w = World::new();
        let before = w.store.stats();
        let sdk_res = block_on(w.sdk.send(LOCAL_TARGET, &payload, None));
        match sdk_res {
            GatewayDeliveryResult::Error { error } => {
                assert_eq!(error.code.as_str(), "message_too_large");
                assert_eq!(
                    error.details,
                    Some(
                        json!({ "field": "message", "bytes": expected_bytes, "limit": THREAD_MESSAGE_MAX_BYTES })
                    )
                );
            }
            other => panic!("expected message_too_large, got {other:?}"),
        }
        assert!(w.store.list(None, None, None).expect("list").is_empty());
        assert_eq!(w.store.stats().transactions, before.transactions);

        let w = World::new();
        let before = w.store.stats();
        let create_res = w.run_tool(
            "thread_create",
            &format!("over-create-{label}"),
            json!({ "prompt": payload }),
        );
        assert_eq!(create_res["kind"], "error", "{label}: {create_res}");
        assert_eq!(create_res["error"]["code"], "message_too_large");
        assert_eq!(
            create_res["error"]["details"],
            json!({ "field": "prompt", "bytes": expected_bytes, "limit": THREAD_MESSAGE_MAX_BYTES })
        );
        assert!(w.store.list(None, None, None).expect("list").is_empty());
        assert_eq!(w.store.stats().transactions, before.transactions);
    }
}

#[test]
fn invalid_arguments_precedes_message_too_large_with_zero_writes() {
    let w = World::new();
    let before = w.store.stats();

    let bad_thread = w.run_tool(
        "thread_send",
        "bad-thread",
        json!({ "thread": 123, "message": over_ascii() }),
    );
    assert_eq!(bad_thread["kind"], "error");
    assert_eq!(bad_thread["error"]["code"], "invalid_arguments");

    let empty_thread = w.run_tool(
        "thread_send",
        "empty-thread",
        json!({ "thread": "", "message": over_ascii() }),
    );
    assert_eq!(empty_thread["kind"], "error");
    assert_eq!(empty_thread["error"]["code"], "invalid_arguments");

    let empty_message = w.run_tool(
        "thread_send",
        "empty-message",
        json!({ "thread": LOCAL_TARGET, "message": "" }),
    );
    assert_eq!(empty_message["kind"], "error");
    assert_eq!(empty_message["error"]["code"], "invalid_arguments");

    let bad_local_delivery = w.run_tool(
        "thread_send",
        "bad-local-delivery",
        json!({ "thread": LOCAL_TARGET, "message": over_ascii(), "delivery": 123 }),
    );
    assert_eq!(bad_local_delivery["kind"], "error");
    assert_eq!(bad_local_delivery["error"]["code"], "invalid_arguments");

    let bad_remote_msg = w.run_tool(
        "thread_send",
        "bad-remote-msg",
        json!({ "thread": "peer/dur-on-b", "message": 123 }),
    );
    assert_eq!(bad_remote_msg["kind"], "error");
    assert_eq!(bad_remote_msg["error"]["code"], "invalid_arguments");

    let bad_remote_delivery = w.run_tool(
        "thread_send",
        "bad-remote-delivery",
        json!({ "thread": "peer/dur-on-b", "message": over_ascii(), "delivery": "bogus" }),
    );
    assert_eq!(bad_remote_delivery["kind"], "error");
    assert_eq!(bad_remote_delivery["error"]["code"], "invalid_arguments");

    let bad_create_reasoning = w.run_tool(
        "thread_create",
        "bad-create-reasoning",
        json!({ "prompt": over_multibyte_2b(), "reasoning": "bogus" }),
    );
    assert_eq!(bad_create_reasoning["kind"], "error");
    assert_eq!(bad_create_reasoning["error"]["code"], "invalid_arguments");

    let bad_create_alias = w.run_tool(
        "thread_create",
        "bad-create-alias",
        json!({ "message": over_multibyte_2b() }),
    );
    assert_eq!(bad_create_alias["kind"], "error");
    assert_eq!(bad_create_alias["error"]["code"], "invalid_arguments");

    assert_eq!(w.remote_count(), 0);
    assert!(w.store.list(None, None, None).expect("list").is_empty());
    assert_eq!(w.store.stats().transactions, before.transactions);

    let map: serde_json::Map<String, Value> = serde_json::from_value(json!({
        "prompt": { "message": over_multibyte_2b() }
    }))
    .expect("map");
    let oversized = check_thread_message_size("thread_create", &map).expect("oversized");
    assert_eq!(oversized.code.as_str(), "message_too_large");
    assert_eq!(oversized.details.expect("details")["field"], "prompt");
}

#[test]
fn receipted_remote_send_enforces_32k_limit_with_zero_writes() {
    let w = World::new();
    let options = Arc::new(ThreadToolsOptions {
        store: w.store.clone(),
        engine: w.engine.clone(),
        caller_session_id: Arc::new(|| CALLER_ID.to_owned()),
        caller_name: None,
        caller_provenance: Arc::new(|| Provenance {
            workspace: "w".to_owned(),
            project: "p".to_owned(),
            lane: None,
            session: None,
        }),
        host: None,
        caller_workspace_root: Arc::new(|| "/tmp/project".to_owned()),
        sessions_directory: None,
        remote: None,
        caller_reply_targets: Arc::new(Vec::new),
        caller_reply_senders: Arc::new(Vec::new),
        installed_engine_version: None,
        on_read_failure: None,
        on_unexpected: None,
    });
    let remote = Arc::new(RecordingRemote::default());
    let tools = with_remote_thread_tools_receipted(
        create_thread_tools(options),
        remote.clone() as Arc<dyn RemoteThreadPort>,
        w.store.clone(),
        Arc::new(|| CALLER_ID.to_owned()),
        None,
    );
    let run_receipted = |name: &str, call_id: &str, args: Value| {
        let tool = tools
            .iter()
            .find(|tool| tool.name == name)
            .expect("remote tool");
        block_on((tool.execute)(call_id, args))
    };

    let ok = run_receipted(
        "thread_send",
        "ok-receipted-32k",
        json!({ "thread": "peer/dur-on-b", "message": max_multibyte_2b(), "idempotency_key": "rem-ok" }),
    );
    assert_eq!(ok["kind"], "ok", "{ok}");
    assert_eq!(
        remote
            .sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len(),
        1
    );

    let before = w.store.stats();
    for (tool_name, key, payload, expected_bytes) in [
        ("thread_send", "rem-over-ascii", over_ascii(), 32_769usize),
        (
            "thread_handoff",
            "rem-over-2b",
            over_multibyte_2b(),
            32_770usize,
        ),
    ] {
        let res = run_receipted(
            tool_name,
            key,
            json!({ "thread": "peer/dur-on-b", "message": payload, "idempotency_key": key }),
        );
        assert_eq!(res["kind"], "error", "{tool_name}: {res}");
        assert_eq!(res["error"]["code"], "message_too_large");
        assert_eq!(
            res["error"]["details"],
            json!({ "field": "message", "bytes": expected_bytes, "limit": THREAD_MESSAGE_MAX_BYTES })
        );
    }
    let bad_delivery = run_receipted(
        "thread_send",
        "rem-bad-delivery",
        json!({ "thread": "peer/dur-on-b", "message": over_ascii(), "delivery": 123, "idempotency_key": "rem-bad-delivery" }),
    );
    assert_eq!(bad_delivery["kind"], "error");
    assert_eq!(bad_delivery["error"]["code"], "invalid_arguments");
    assert_eq!(
        remote
            .sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len(),
        1
    );
    assert_eq!(w.store.stats().transactions, before.transactions);
}

#[test]
fn gateway_engine_keeps_independent_1mib_safety_bound() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn GatewayStoreApi> =
        create_gateway_store(GatewayStoreOptions::new(dir.path().to_string_lossy()))
            .expect("store");
    let engine = GatewayEngine::new(GatewayEngineOptions {
        sender_provenance: None,
        store,
        endpoints: GatewayEndpointPort::inert(),
        resolve: Arc::new(|_, _| {
            Box::pin(async {
                GatewayResolution::Error(thread_tool_failure(
                    "not_found",
                    "should refuse before resolving target",
                    "none",
                    None,
                ))
            })
        }),
        now: None,
    });
    let res = block_on(engine.deliver(GatewayDeliverRequest::new(
        GatewaySender::Cli {
            uid: 501,
            user: "qa".to_owned(),
        },
        LOCAL_TARGET,
        "x".repeat(TARGET_MAX_BYTES + 1),
    )));
    match res {
        GatewayDeliveryResult::Error { error } => {
            assert_eq!(error.code.as_str(), "message_too_large");
        }
        other => panic!("expected message_too_large, got {other:?}"),
    }
}
