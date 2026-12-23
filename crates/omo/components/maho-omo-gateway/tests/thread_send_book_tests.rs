//! The one send book (omo#15021, #14951; omo-native `thread-send-book.test.ts`): one key sent to one thread delivers
//! once across the thread tools and the SDK, within one principal class. The `omo thread` CLI leg of the upstream
//! pairs has no counterpart in this fork.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::executor::block_on;
use maho_omo_gateway::thread::adapter::{EndpointLiveness, GatewayEndpointPort};
use maho_omo_gateway::thread::engine::{
    GatewayEngine, GatewayEngineOptions, GatewayResolution, GatewayTarget,
};
use maho_omo_gateway::thread::errors::thread_tool_failure;
use maho_omo_gateway::thread::sdk::{ThreadSdk, ThreadSdkOptions};
use maho_omo_gateway::thread::send_book::{SendClass, through_send_book};
use maho_omo_gateway::thread::store::{GatewayStoreOptions, create_gateway_store};
use maho_omo_gateway::thread::store_api::GatewayStoreApi;
use maho_omo_gateway::thread::tools::{ThreadToolsOptions, create_thread_tools};
use maho_omo_gateway::thread::types::{
    GatewayDeliveryMode, GatewayDeliveryResult, GatewaySender, Provenance,
};
use serde_json::{Value, json};

struct World {
    _dir: tempfile::TempDir,
    store: Arc<dyn GatewayStoreApi>,
    sdk: ThreadSdk,
    tools: Vec<maho_omo_gateway::thread::tools::ThreadTool>,
}

fn world() -> World {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().to_string_lossy().into_owned();
    let store: Arc<dyn GatewayStoreApi> =
        create_gateway_store(GatewayStoreOptions::new(agent_dir.clone())).expect("store");
    let engine = GatewayEngine::new(GatewayEngineOptions {
        sender_provenance: None,
        store: store.clone(),
        endpoints: GatewayEndpointPort::inert(),
        resolve: Arc::new(|target: &str, _all_scope: bool| {
            let durable_id = target.to_owned();
            Box::pin(async move {
                GatewayResolution::Ok(GatewayTarget {
                    durable_id,
                    endpoint: None,
                    liveness: EndpointLiveness::Dead,
                })
            })
        }),
        now: None,
    });
    let root = agent_dir.clone();
    let tools = create_thread_tools(Arc::new(ThreadToolsOptions {
        store: store.clone(),
        engine: engine.clone(),
        caller_session_id: Arc::new(|| "caller".to_owned()),
        caller_name: None,
        caller_provenance: Arc::new(|| Provenance {
            workspace: "w".into(),
            project: "p".into(),
            lane: None,
            session: None,
        }),
        host: None,
        caller_workspace_root: Arc::new(move || root.clone()),
        sessions_directory: None,
        remote: None,
        caller_reply_targets: Arc::new(Vec::new),
        caller_reply_senders: Arc::new(Vec::new),
        installed_engine_version: None,
        on_read_failure: None,
        on_unexpected: None,
    }));
    let sdk = ThreadSdk::new(ThreadSdkOptions {
        agent_dir: agent_dir.clone(),
        cwd: agent_dir,
        env: BTreeMap::from([("OMO_PROVENANCE_WORKSPACE".to_owned(), "w".to_owned())]),
        uid: 501,
        user: "qa".into(),
        store: store.clone(),
        engine,
        workspaces: None,
        same_device_wake: None,
        control: None,
    });
    World {
        _dir: dir,
        store,
        sdk,
        tools,
    }
}

#[derive(Clone, Copy, Debug)]
enum Via {
    Tool,
    Sdk,
}

impl World {
    fn send(&self, via: Via, thread: &str, text: &str, key: &str) -> Value {
        match via {
            Via::Tool => {
                let tool = self
                    .tools
                    .iter()
                    .find(|tool| tool.name == "thread_send")
                    .expect("the thread_send tool");
                block_on((tool.execute)(
                    &format!("call-{key}-{text}"),
                    json!({ "thread": thread, "message": text, "idempotency_key": key }),
                ))
            }
            Via::Sdk => {
                let result = block_on(self.sdk.send_keyed(thread, text, None, Some(key)));
                serde_json::to_value(result).expect("serializable answer")
            }
        }
    }

    fn rows(&self, thread: &str) -> usize {
        self.store
            .list(Some(thread), None, None)
            .expect("list")
            .len()
    }
}

#[test]
fn one_key_to_one_thread_delivers_once_across_the_tool_and_the_sdk() {
    for (first, second) in [(Via::Tool, Via::Sdk), (Via::Sdk, Via::Tool)] {
        let world = world();
        let one = world.send(first, "t-here", "same message", "k-pair");
        let two = world.send(second, "t-here", "same message", "k-pair");
        assert_eq!(one["kind"], "ok", "{first:?}: {one}");
        assert_eq!(one["deduplicated"], json!(false), "{first:?}: {one}");
        assert_eq!(two["kind"], "ok", "{second:?}: {two}");
        assert_eq!(two["deduplicated"], json!(true), "{second:?}: {two}");
        assert_eq!(two["delivery_id"], one["delivery_id"]);
        assert_eq!(world.rows("t-here"), 1, "{first:?} then {second:?}");
    }
}

#[test]
fn a_repeat_through_the_book_reports_the_deliverys_current_outcome_as_the_repeating_sender() {
    let world = world();
    let one = world.send(Via::Tool, "t-here", "same message", "k-outcome");
    // The tool's sender is a session; the SDK's is a CLI person, which sent nothing under this delivery.
    let by_sdk = world.send(Via::Sdk, "t-here", "same message", "k-outcome");
    let by_tool = world.send(Via::Tool, "t-here", "same message", "k-outcome");
    assert_eq!(by_tool["delivery_id"], one["delivery_id"]);
    assert_eq!(
        by_tool["outcome"],
        json!({ "kind": "pending" }),
        "{by_tool}"
    );
    assert_eq!(
        by_sdk["outcome"],
        json!({ "kind": "outcome_unavailable" }),
        "{by_sdk}"
    );
    assert_eq!(by_sdk["delivery"], one["delivery"]);
}

#[test]
fn a_different_message_under_the_key_is_a_conflict_that_names_neither_message() {
    let world = world();
    world.send(Via::Tool, "t-here", "first cnry-1d7a", "k-conflict");
    let conflict = world.send(Via::Sdk, "t-here", "second cnry-9e2b", "k-conflict");
    assert_eq!(conflict["kind"], "error", "{conflict}");
    assert_eq!(conflict["error"]["code"], "idempotency_conflict");
    assert!(!conflict.to_string().contains("cnry-"), "{conflict}");
    assert_eq!(world.rows("t-here"), 1);
}

#[test]
fn the_same_key_to_another_thread_is_its_own_send() {
    let world = world();
    let one = world.send(Via::Tool, "t-one", "hello", "k-shared");
    let two = world.send(Via::Sdk, "t-two", "hello", "k-shared");
    assert_eq!(two["deduplicated"], json!(false), "{two}");
    assert_ne!(one["delivery_id"], two["delivery_id"]);
}

#[test]
fn a_refused_send_releases_its_book_receipt_so_the_same_key_runs_again() {
    let world = world();
    // A steer with no expected turn is refused before anything is written.
    let refused = block_on(world.sdk.send_keyed(
        "t-here",
        "hello",
        Some(GatewayDeliveryMode::Steer),
        Some("k-refused"),
    ));
    assert!(
        matches!(refused, GatewayDeliveryResult::Error { .. }),
        "{refused:?}"
    );
    // A conflict would answer here had the refusal stayed recorded under the key.
    let again = world.send(Via::Sdk, "t-here", "hello", "k-refused");
    assert_eq!(again["kind"], "ok", "{again}");
    assert_eq!(again["deduplicated"], json!(false), "{again}");
}

#[test]
fn an_uncertain_or_delivered_unconfirmed_send_keeps_its_book_receipt_and_replays_on_retry() {
    let world = world();
    let sender = GatewaySender::Cli {
        uid: 501,
        user: "qa".into(),
    };
    let hashed = json!({ "message": "hello", "delivery": null, "expected_turn_id": null });

    let unconfirmed_calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&unconfirmed_calls);
    let first = block_on(through_send_book(
        world.store.as_ref(),
        &sender,
        "t-here",
        "k-unconfirmed",
        SendClass::Local,
        &hashed,
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            GatewayDeliveryResult::Error {
                error: thread_tool_failure(
                    "delivered_unconfirmed",
                    "The send left this process without confirmation.",
                    "Read the thread before retrying.",
                    None,
                ),
            }
        }),
    ));
    assert!(
        matches!(&first, GatewayDeliveryResult::Error { error } if error.code.as_str() == "delivered_unconfirmed"),
        "{first:?}"
    );
    let count = Arc::clone(&unconfirmed_calls);
    let replay = block_on(through_send_book(
        world.store.as_ref(),
        &sender,
        "t-here",
        "k-unconfirmed",
        SendClass::Local,
        &hashed,
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            GatewayDeliveryResult::Error {
                error: thread_tool_failure("not_found", "should not run", "none", None),
            }
        }),
    ));
    assert_eq!(replay, first);
    assert_eq!(unconfirmed_calls.load(Ordering::SeqCst), 1);

    let flagged_calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&flagged_calls);
    let mut flagged_error = thread_tool_failure(
        "device_unavailable",
        "The reply was lost after dispatch.",
        "Read the thread before retrying.",
        None,
    );
    flagged_error.uncertain = Some(true);
    let first_flagged = block_on(through_send_book(
        world.store.as_ref(),
        &sender,
        "t-here",
        "k-uncertain-flag",
        SendClass::Local,
        &hashed,
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            GatewayDeliveryResult::Error {
                error: flagged_error,
            }
        }),
    ));
    let count = Arc::clone(&flagged_calls);
    let replay_flagged = block_on(through_send_book(
        world.store.as_ref(),
        &sender,
        "t-here",
        "k-uncertain-flag",
        SendClass::Local,
        &hashed,
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            GatewayDeliveryResult::Error {
                error: thread_tool_failure("not_found", "should not run", "none", None),
            }
        }),
    ));
    assert_eq!(replay_flagged, first_flagged);
    assert_eq!(flagged_calls.load(Ordering::SeqCst), 1);
}
