//! A hand-over racing a second delivery to the same device or another one (omo#17142): both deliveries read the
//! opener outside a transaction before, so two targets could both be acknowledged. Now the decision is made inside
//! one `hand_over_thread` transaction, so only the recorded destination is acknowledged.

use std::sync::Arc;

use serde_json::{Value, json};

use maho_omo_gateway::thread::ledger_change::answer_ledger_request;
use maho_omo_gateway::thread::store::{
    GatewayStoreOptions, SqliteGatewayStore, create_gateway_store,
};
use maho_omo_gateway::thread::store_api::GatewayStoreApi;
use maho_omo_gateway::thread::store_extension_facade::ThreadCreationRecord;

fn store(dir: &tempfile::TempDir) -> Arc<SqliteGatewayStore> {
    create_gateway_store(GatewayStoreOptions::new(
        dir.path().to_string_lossy().into_owned(),
    ))
    .expect("store")
}

fn record(store: &dyn GatewayStoreApi, creator: &str, created: &str) {
    store
        .record_thread_creation(
            &ThreadCreationRecord {
                creator_durable_id: creator.into(),
                created_durable_id: created.into(),
                creator_device: None,
                created_device: None,
            },
            store.now(),
        )
        .expect("record");
}

const HAND_OVER: &str =
    r#"{"op":"hand_over","created":"child","from":"lead","to":"heir","to_device":"dev-c"}"#;

fn rival() -> Value {
    json!({ "op": "hand_over", "created": "child", "from": "lead", "to": "rival", "to_device": "dev-d" })
}

#[test]
fn given_a_new_replica_with_one_worker_when_different_hand_overs_race_then_only_the_recorded_destination_is_acknowledged()
 {
    let dir = tempfile::tempdir().expect("temp dir");
    let first = store(&dir);
    let second = Arc::clone(&first);
    first.identity().expect("identity");
    second.identity().expect("identity");
    let hand_over: Value = serde_json::from_str(HAND_OVER).expect("json");
    let other = rival();
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| answer_ledger_request(first.as_ref(), &hand_over));
        let b = scope.spawn(|| answer_ledger_request(second.as_ref(), &other));
        (a.join().expect("join a"), b.join().expect("join b"))
    });
    assert_race(second.as_ref(), &a, &b);
}

#[test]
fn given_a_new_replica_with_two_workers_when_different_hand_overs_race_then_only_the_recorded_destination_is_acknowledged()
 {
    let dir = tempfile::tempdir().expect("temp dir");
    let first = store(&dir);
    let second = store(&dir);
    first.identity().expect("identity");
    second.identity().expect("identity");
    let hand_over: Value = serde_json::from_str(HAND_OVER).expect("json");
    let other = rival();
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| answer_ledger_request(first.as_ref(), &hand_over));
        let b = scope.spawn(|| answer_ledger_request(second.as_ref(), &other));
        (a.join().expect("join a"), b.join().expect("join b"))
    });
    assert_race(second.as_ref(), &a, &b);
}

fn assert_race(store: &dyn GatewayStoreApi, first: &Value, second: &Value) {
    let answers = [first, second];
    assert_eq!(
        answers
            .iter()
            .filter(|answer| answer["kind"] == "ok")
            .count(),
        1,
        "{first} {second}"
    );
    assert_eq!(
        answers
            .iter()
            .find(|answer| answer["kind"] == "refused")
            .map(|answer| answer["code"].clone()),
        Some(json!("not_creator")),
        "{first} {second}"
    );
    let recorded = if first["kind"] == "ok" {
        ("heir", "dev-c")
    } else {
        ("rival", "dev-d")
    };
    let opener = store.thread_opener("child").expect("opener").expect("some");
    assert_eq!(opener.creator_durable_id, recorded.0, "{first} {second}");
    assert_eq!(opener.creator_device.as_deref(), Some(recorded.1));
}

#[test]
fn given_a_known_opener_when_identical_hand_overs_race_then_both_deliveries_acknowledge_the_same_change()
 {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = store(&dir);
    record(store.as_ref(), "lead", "child");
    let hand_over: Value = serde_json::from_str(HAND_OVER).expect("json");
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| answer_ledger_request(store.as_ref(), &hand_over));
        let b = scope.spawn(|| answer_ledger_request(store.as_ref(), &hand_over));
        (a.join().expect("join a"), b.join().expect("join b"))
    });
    assert_eq!(a, json!({ "kind": "ok" }));
    assert_eq!(b, json!({ "kind": "ok" }));
    let opener = store.thread_opener("child").expect("opener").expect("some");
    assert_eq!(opener.creator_durable_id, "heir");
    assert_eq!(opener.creator_device.as_deref(), Some("dev-c"));
}
