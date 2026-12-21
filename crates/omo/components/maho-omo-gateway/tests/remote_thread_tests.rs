use std::sync::{Arc, Mutex, PoisonError};

use maho_omo_gateway::thread::GatewayDeliveryMode;
use maho_omo_gateway::thread::adapter::BoxFuture;
use maho_omo_gateway::thread::remote::{
    RemoteAddress, RemoteSendOptions, RemoteThreadPort, parse_remote_address, remote_failure,
    with_remote_thread_tools, with_remote_thread_tools_receipted,
};
use maho_omo_gateway::thread::store::{GatewayStoreOptions, create_gateway_store};
use maho_omo_gateway::thread::store_api::GatewayStoreApi;
use maho_omo_gateway::thread::tools::ThreadTool;
use serde_json::{Value, json};

#[derive(Default)]
struct RecordingPort {
    sent: Mutex<Vec<(RemoteAddress, String, RemoteSendOptions)>>,
}

impl RemoteThreadPort for RecordingPort {
    fn send(
        &self,
        address: RemoteAddress,
        message: String,
        mode: Option<GatewayDeliveryMode>,
    ) -> BoxFuture<Value> {
        let options = RemoteSendOptions {
            mode,
            ..RemoteSendOptions::default()
        };
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((address.clone(), message, options));
        Box::pin(async move {
            json!({ "kind": "ok", "thread": address.session, "device": address.device })
        })
    }
}

fn local_tool(name: &str) -> ThreadTool {
    ThreadTool {
        name: name.to_owned(),
        description: "local".into(),
        parameters: json!({}),
        execute: Arc::new(|_call_id: &str, args: Value| {
            Box::pin(async move { json!({ "kind": "ok", "local": args["thread"] }) })
        }),
    }
}

#[test]
fn remote_addresses_are_device_slash_session_and_nothing_else() {
    assert_eq!(
        parse_remote_address("laptop/s-1"),
        Some(RemoteAddress {
            device: "laptop".into(),
            session: "s-1".into(),
        })
    );
    for local in [
        "s-1",
        "/abs/path.jsonl",
        "./rel/s",
        "a/b/c",
        "laptop/",
        "/s",
        "two words/s",
    ] {
        assert_eq!(parse_remote_address(local), None, "{local}");
    }
}

#[tokio::test]
async fn thread_send_routes_device_addresses_to_the_port_and_keeps_local_ones() {
    let port = Arc::new(RecordingPort::default());
    let tools = with_remote_thread_tools(
        vec![local_tool("thread_send"), local_tool("thread_read")],
        Arc::clone(&port) as Arc<dyn RemoteThreadPort>,
    );
    let send = tools
        .iter()
        .find(|tool| tool.name == "thread_send")
        .expect("thread_send");
    let remote = (send.execute)(
        "c1",
        json!({ "thread": "laptop/s1", "message": "hi", "delivery": "steer" }),
    )
    .await;
    assert_eq!(
        remote,
        json!({ "kind": "ok", "thread": "s1", "device": "laptop" })
    );
    let named_with_space = (send.execute)(
        "c1b",
        json!({ "thread": "Studio Laptop/s1", "message": "hi" }),
    )
    .await;
    assert_eq!(
        named_with_space,
        json!({ "kind": "ok", "thread": "s1", "device": "Studio Laptop" })
    );
    let here = (send.execute)("c1c", json!({ "thread": "here/s1", "message": "hi" })).await;
    assert_eq!(here["local"], "here/s1");

    let local = (send.execute)("c2", json!({ "thread": "s2", "message": "hi" })).await;
    assert_eq!(local["local"], "s2");
    let collapse = (send.execute)(
        "c2b",
        json!({ "thread": "laptop/s1", "message": "hi", "collapse_key": "k-1" }),
    )
    .await;
    assert_eq!(collapse["kind"], "error");
    assert_eq!(collapse["error"]["code"], "unsupported");
    assert_eq!(collapse["error"]["details"]["field"], "collapse_key");

    let read = tools
        .iter()
        .find(|tool| tool.name == "thread_read")
        .expect("thread_read");
    let untouched = (read.execute)("c3", json!({ "thread": "laptop/s1" })).await;
    assert_eq!(
        untouched["local"], "laptop/s1",
        "other tools are left as they were"
    );
    let sent = port
        .sent
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].1, "hi");
    assert_eq!(sent[0].2.mode, Some(GatewayDeliveryMode::Steer));
}

#[test]
fn a_remote_failure_is_a_thread_tool_failure() {
    let failure = remote_failure("not_resumable", "gone", "Call thread_list.", None);
    assert_eq!(failure["kind"], "error");
    assert_eq!(failure["error"]["code"], "not_resumable");
    assert_eq!(failure["error"]["next_action"], "Call thread_list.");
}

struct ScriptedRemoteSend {
    calls: Mutex<usize>,
    reply: Mutex<Value>,
}

impl RemoteThreadPort for ScriptedRemoteSend {
    fn send(
        &self,
        address: RemoteAddress,
        _message: String,
        _mode: Option<GatewayDeliveryMode>,
    ) -> BoxFuture<Value> {
        *self.calls.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        let mut reply = self
            .reply
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if reply.get("thread_id").is_none() && reply.get("kind") == Some(&json!("ok")) {
            reply["thread_id"] = json!(address.session);
            reply["device"] = json!(address.device);
        }
        Box::pin(async move { reply })
    }
}

// omo 033ea2e5fb & 6ca0716463: a keyed remote send answers from the relay transport's own receipt (one hand-off per
// sender), replays via reconcile_remote_receipt (deduplicated: true, outcome_unavailable without a delivery_id),
// rejects a different message under the key, and releases a non-uncertain refusal.
#[tokio::test]
async fn keyed_remote_send_answers_from_the_relay_receipt_once_per_sender() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store: Arc<dyn GatewayStoreApi> = create_gateway_store(GatewayStoreOptions::new(
        dir.path().to_string_lossy().into_owned(),
    ))
    .expect("store");
    let port = Arc::new(ScriptedRemoteSend {
        calls: Mutex::new(0),
        reply: Mutex::new(json!({
            "kind": "ok",
            "delivery_id": "d-rem-1",
            "outcome": { "kind": "applied" },
            "deduplicated": false,
        })),
    });
    let caller_a = with_remote_thread_tools_receipted(
        vec![local_tool("thread_send")],
        Arc::clone(&port) as Arc<dyn RemoteThreadPort>,
        Arc::clone(&store),
        Arc::new(|| "caller-a".to_owned()),
        None,
    );
    let send_a = &caller_a[0].execute;

    let first = send_a(
        "c1",
        json!({ "thread": "b/s1", "message": "hello", "idempotency_key": "k-remote" }),
    )
    .await;
    assert_eq!(first["kind"], "ok", "{first}");
    assert_eq!(first["deduplicated"], false);
    assert_eq!(
        *port.calls.lock().unwrap_or_else(PoisonError::into_inner),
        1
    );

    let repeat = send_a(
        "c2",
        json!({ "thread": "b/s1", "message": "hello", "idempotency_key": "k-remote" }),
    )
    .await;
    assert_eq!(repeat["kind"], "ok", "{repeat}");
    assert_eq!(repeat["deduplicated"], true);
    assert_eq!(repeat["outcome"], json!({ "kind": "applied" }));
    assert_eq!(
        *port.calls.lock().unwrap_or_else(PoisonError::into_inner),
        1
    );

    let conflict = send_a(
        "c3",
        json!({ "thread": "b/s1", "message": "different", "idempotency_key": "k-remote" }),
    )
    .await;
    assert_eq!(conflict["kind"], "error", "{conflict}");
    assert_eq!(conflict["error"]["code"], "idempotency_conflict");
    assert_eq!(
        *port.calls.lock().unwrap_or_else(PoisonError::into_inner),
        1
    );

    // A second sender under the same key gets its own hand-off (one receipt per sender).
    let caller_b = with_remote_thread_tools_receipted(
        vec![local_tool("thread_send")],
        Arc::clone(&port) as Arc<dyn RemoteThreadPort>,
        Arc::clone(&store),
        Arc::new(|| "caller-b".to_owned()),
        None,
    );
    let second_sender = (caller_b[0].execute)(
        "c4",
        json!({ "thread": "b/s1", "message": "hello", "idempotency_key": "k-remote" }),
    )
    .await;
    assert_eq!(second_sender["kind"], "ok", "{second_sender}");
    assert_eq!(
        *port.calls.lock().unwrap_or_else(PoisonError::into_inner),
        2
    );

    // A success without a delivery_id still marks the replay deduplicated with outcome_unavailable (6ca0716463).
    *port.reply.lock().unwrap_or_else(PoisonError::into_inner) = json!({
        "kind": "ok",
        "deduplicated": false,
    });
    let no_id_first = send_a(
        "c5",
        json!({ "thread": "b/s1", "message": "no-id", "idempotency_key": "k-no-id" }),
    )
    .await;
    assert_eq!(no_id_first["kind"], "ok", "{no_id_first}");
    let no_id_repeat = send_a(
        "c6",
        json!({ "thread": "b/s1", "message": "no-id", "idempotency_key": "k-no-id" }),
    )
    .await;
    assert_eq!(no_id_repeat["kind"], "ok", "{no_id_repeat}");
    assert_eq!(no_id_repeat["deduplicated"], true);
    assert_eq!(
        no_id_repeat["outcome"],
        json!({ "kind": "outcome_unavailable" })
    );
    assert_eq!(
        *port.calls.lock().unwrap_or_else(PoisonError::into_inner),
        3
    );

    // A blank delivery_id is also treated as no usable id (6ca0716463).
    *port.reply.lock().unwrap_or_else(PoisonError::into_inner) = json!({
        "kind": "ok",
        "delivery_id": "   ",
        "deduplicated": false,
    });
    let blank_id_first = send_a(
        "c5b",
        json!({ "thread": "b/s1", "message": "blank-id", "idempotency_key": "k-blank-id" }),
    )
    .await;
    assert_eq!(blank_id_first["kind"], "ok", "{blank_id_first}");
    let blank_id_repeat = send_a(
        "c6b",
        json!({ "thread": "b/s1", "message": "blank-id", "idempotency_key": "k-blank-id" }),
    )
    .await;
    assert_eq!(blank_id_repeat["kind"], "ok", "{blank_id_repeat}");
    assert_eq!(blank_id_repeat["deduplicated"], true);
    assert_eq!(
        blank_id_repeat["outcome"],
        json!({ "kind": "outcome_unavailable" })
    );
    assert_eq!(
        *port.calls.lock().unwrap_or_else(PoisonError::into_inner),
        4
    );

    // A non-uncertain refusal releases the receipt so the same key runs again.
    *port.reply.lock().unwrap_or_else(PoisonError::into_inner) =
        remote_failure("device_offline", "offline", "Retry later.", None);
    let refused = send_a(
        "c7",
        json!({ "thread": "b/s1", "message": "later", "idempotency_key": "k-retry" }),
    )
    .await;
    assert_eq!(refused["error"]["code"], "device_offline", "{refused}");
    *port.reply.lock().unwrap_or_else(PoisonError::into_inner) = json!({
        "kind": "ok",
        "delivery_id": "d-rem-2",
        "deduplicated": false,
    });
    let retried = send_a(
        "c8",
        json!({ "thread": "b/s1", "message": "later", "idempotency_key": "k-retry" }),
    )
    .await;
    assert_eq!(retried["kind"], "ok", "{retried}");
    assert_eq!(
        *port.calls.lock().unwrap_or_else(PoisonError::into_inner),
        6
    );
}
