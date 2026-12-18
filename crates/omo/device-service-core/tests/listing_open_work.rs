#![cfg(unix)]

use std::collections::BTreeMap;
use std::pin::pin;

use crate::handshake_support::{Prove, fake_owner, options, private_state_dir};
use device_service_core::local_api::{
    EngineHealthState, ListingQuery, OpenWork, Status, connect_local_api,
};
use device_service_core::{CancelController, CancelSignal};
use serde_json::json;

#[tokio::test]
async fn an_aborted_listing_rejects_aborted_and_leaves_no_open_work() {
    let (_dir, state_dir, token) = private_state_dir();
    let owner = fake_owner(&state_dir, token, Prove::ThisBootToken, "0.0.0-test");
    let client = connect_local_api(options(&state_dir))
        .await
        .expect("connect");
    let controller = CancelController::new();
    let mut events = client.subscribe();
    let mut listing = pin!(client.sessions_list_with(ListingQuery {
        filter: Some(json!({ "device": "stall" })),
        signal: Some(controller.signal()),
        ..ListingQuery::default()
    }));
    let started = async {
        loop {
            let event = events.recv().await.expect("event");
            if event["kind"] == "test.listing_started" {
                return;
            }
        }
    };
    tokio::select! {
        biased;
        result = &mut listing => panic!("the stalled listing ended: {result:?}"),
        () = started => {}
    }
    assert_eq!(
        client.open_work(),
        OpenWork {
            requests: 0,
            listings: 1
        }
    );

    controller.cancel();
    let error = listing.await.expect_err("aborted");
    assert_eq!(error.code, "aborted");
    assert_eq!(client.open_work(), OpenWork::default());
    assert_eq!(client.status().await.expect("status")["state"], "connected");
    assert_eq!(client.open_work(), OpenWork::default());
    client.close().await;
    owner.await.expect("owner");
}

#[tokio::test]
async fn an_already_aborted_listing_sends_nothing() {
    let (_dir, state_dir, token) = private_state_dir();
    let owner = fake_owner(&state_dir, token, Prove::ThisBootToken, "0.0.0-test");
    let client = connect_local_api(options(&state_dir))
        .await
        .expect("connect");
    let error = client
        .sessions_list_with(ListingQuery {
            signal: Some(CancelSignal::aborted()),
            ..ListingQuery::default()
        })
        .await
        .expect_err("aborted");
    assert_eq!(error.code, "aborted");
    assert_eq!(client.open_work(), OpenWork::default());
    client.close().await;
    let seen = owner.await.expect("owner");
    let types: Vec<&str> = seen
        .iter()
        .filter_map(|line| line["type"].as_str())
        .collect();
    assert_eq!(types, vec!["hello", "authenticate"]);
}

#[tokio::test]
async fn a_listing_that_asks_unlisted_gets_each_device_count() {
    let (_dir, state_dir, token) = private_state_dir();
    let owner = fake_owner(&state_dir, token, Prove::ThisBootToken, "0.0.0-test");
    let client = connect_local_api(options(&state_dir))
        .await
        .expect("connect");
    let plain = client.sessions_list(None, None).await.expect("listing");
    assert!(plain.complete);
    assert_eq!(plain.unlisted, None);

    let asked = client
        .sessions_list_with(ListingQuery {
            unlisted: true,
            ..ListingQuery::default()
        })
        .await
        .expect("listing");
    assert!(asked.complete);
    assert_eq!(
        asked.unlisted,
        Some(BTreeMap::from([("dev-1".to_owned(), 3)]))
    );
    assert_eq!(client.open_work(), OpenWork::default());
    client.close().await;
    let seen = owner.await.expect("owner");
    let lists: Vec<_> = seen
        .iter()
        .filter(|line| line["type"] == "sessions.list")
        .map(|line| line.get("unlisted").cloned())
        .collect();
    assert_eq!(lists, vec![None, Some(json!(true))]);
}

#[test]
fn status_reads_each_engine_endpoint_health() {
    let status: Status = serde_json::from_value(json!({
        "state": "connected",
        "since_ms": 1,
        "device": null,
        "origin_configured": true,
        "enabled": true,
        "engines": [
            { "endpoint": "a", "state": "observed", "rows": 2, "listed": 2 },
            {
                "endpoint": "b",
                "state": "degraded",
                "rows": 0,
                "listed": 0,
                "failure": { "code": "ENOENT", "at_ms": 7 }
            }
        ]
    }))
    .expect("status");
    let engines = status.engines.expect("engines");
    assert_eq!(engines[0].state, EngineHealthState::Observed);
    assert_eq!(engines[1].state, EngineHealthState::Degraded);
    let failure = engines[1].failure.as_ref().expect("failure");
    assert_eq!((failure.code.as_str(), failure.at_ms), ("ENOENT", 7));

    let unknown_state = serde_json::from_value::<Status>(json!({
        "state": "connected",
        "since_ms": 1,
        "device": null,
        "origin_configured": true,
        "enabled": true,
        "engines": [{ "endpoint": "a", "state": "lost", "rows": 0, "listed": 0 }]
    }));
    assert!(unknown_state.is_err());
}
