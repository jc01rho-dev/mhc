use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::task::{Context, Poll};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, oneshot};

use super::super::protocol::{DEVICE_PRESENCES, DevicePresence, DeviceRow, Welcome};
use super::super::vocabulary::{ERROR_CODES, REFUSED_BEFORE_SENDING};
use super::{DevicesListOptions, ListingQuery, LocalApiClient, Pending, PendingRequest, Shared};

fn shared_with_waiting(waiting: HashMap<String, super::Settle>, next_id: u64) -> Arc<Shared> {
    Arc::new(Shared {
        writer: tokio::sync::Mutex::new(None),
        pending: Mutex::new(Pending {
            waiting,
            expired: HashMap::new(),
        }),
        subscribers: Mutex::new(Vec::new()),
        next_id: AtomicU64::new(next_id),
        listings: AtomicUsize::new(0),
        ended: AtomicBool::new(false),
        oversized: AtomicU64::new(0),
        request_timeout: Duration::from_secs(30),
        expired_id_hold: None,
    })
}

#[test]
fn cancelled_request_releases_waiter_and_keeps_nothing_for_its_late_answer() {
    let (sender, mut receiver) = oneshot::channel();
    let mut waiting = HashMap::new();
    waiting.insert("1".to_owned(), sender);
    let shared = shared_with_waiting(waiting, 2);
    {
        let _request = PendingRequest {
            shared: &shared,
            id: "1".into(),
        };
    }
    assert!(matches!(
        receiver.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
    assert!(shared.pending().waiting.is_empty());
    for _ in 0..3 {
        shared
            .settle(&json!({ "id": "1", "ok": true, "data": {} }))
            .expect("a late answer is dropped");
    }
    assert!(shared.pending().waiting.is_empty());
}

#[test]
fn an_answer_to_an_id_never_sent_is_a_violation() {
    let shared = shared_with_waiting(HashMap::new(), 3);
    for id in ["1", "2"] {
        shared
            .settle(&json!({ "id": id, "ok": true, "data": {} }))
            .expect("sent ids are late answers");
    }
    for id in ["3", "42", "0", "01", "+1", "", "x"] {
        let error = shared
            .settle(&json!({ "id": id, "ok": true, "data": {} }))
            .expect_err("never sent");
        assert_eq!(error.code, "protocol_violation", "id {id:?}");
    }
}

// ---------------------------------------------------------------------------
// Row 18: device/session listing options and the device row vocabulary.
// ---------------------------------------------------------------------------

/// An in-memory writer that captures every request line the client sends, so a test can act as the
/// owner without a real socket. The receiver is the exact-event signal: no sleeps, a bounded read.
struct CaptureWriter {
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

impl AsyncWrite for CaptureWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        match this.tx.send(buf.to_vec()) {
            Ok(()) => Poll::Ready(Ok(buf.len())),
            Err(_) => Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "capture channel closed",
            ))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// A client whose only transport is an in-memory capture channel. The test keeps the receiver and
/// an `Arc<Shared>` so it can read the outgoing request and settle the response like the owner.
fn fake_client() -> (
    LocalApiClient,
    Arc<Shared>,
    mpsc::UnboundedReceiver<Vec<u8>>,
) {
    fake_client_with_hold(None)
}

fn fake_client_with_hold(
    hold: Option<Duration>,
) -> (
    LocalApiClient,
    Arc<Shared>,
    mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared {
        writer: tokio::sync::Mutex::new(Some(Box::new(CaptureWriter { tx }))),
        pending: Mutex::new(Pending {
            waiting: HashMap::new(),
            expired: HashMap::new(),
        }),
        subscribers: Mutex::new(Vec::new()),
        next_id: AtomicU64::new(1),
        listings: AtomicUsize::new(0),
        ended: AtomicBool::new(false),
        oversized: AtomicU64::new(0),
        request_timeout: Duration::from_secs(5),
        expired_id_hold: hold,
    });
    let welcome = Welcome::parse(&json!({
        "v": 1,
        "service_version": "0.1.57",
        "owner": "test-owner",
        "server_proof": "",
        "server_nonce": "",
        "capabilities": [],
    }))
    .expect("welcome parses");
    // The read loop is not driven in these unit tests; the no-op handle only satisfies the field.
    let reader = tokio::spawn(async {});
    let client = LocalApiClient {
        shared: shared.clone(),
        welcome,
        endpoint: "test-endpoint".to_owned(),
        reader,
    };
    (client, shared, rx)
}

/// Waits, bounded, for the one request line the spawned client call writes and parses it.
async fn recv_request(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Value {
    let bytes = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for the client to write a request")
        .expect("capture channel open");
    serde_json::from_slice(&bytes).expect("request line is valid JSON")
}

#[tokio::test]
async fn default_devices_list_request_is_empty_and_rows_return() {
    let (client, shared, mut rx) = fake_client();
    let handle = tokio::spawn(async move { client.devices().await });

    let request = recv_request(&mut rx).await;
    assert_eq!(request["type"].as_str(), Some("devices.list"));
    assert!(request.get("managed").is_none());
    assert!(request.get("presence").is_none());
    assert!(request.get("own").is_none());
    // With no options the parameters stay empty: the message carries only the envelope id/type.
    assert_eq!(request.as_object().unwrap().len(), 2, "{request}");

    let id = request["id"]
        .as_str()
        .expect("minted request id")
        .to_owned();
    let devices = json!([
        {"device": "dev-self", "label": "W", "kind": "desktop", "platform": "linux", "online": true, "presence": "online", "current": true},
        {"device": "dev-asleep", "label": "W", "kind": "desktop", "platform": "linux", "online": false, "presence": "asleep"},
        {"device": "dev-off", "label": "W", "kind": "desktop", "platform": "linux", "online": false, "presence": "offline"},
        {"device": "dev-legacy", "label": "W", "kind": "desktop", "platform": "linux", "online": false}
    ]);
    shared
        .settle(&json!({"id": id, "type": "response", "ok": true, "data": {"devices": devices}}))
        .expect("settles the devices.list response");

    let rows = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("client task joins in time")
        .expect("spawned task does not panic")
        .expect("devices() succeeds");
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["presence"].as_str(), Some("online"));
    assert_eq!(rows[0]["current"].as_bool(), Some(true));
    assert_eq!(rows[1]["presence"].as_str(), Some("asleep"));
    assert_eq!(rows[2]["presence"].as_str(), Some("offline"));
    assert!(rows[3].get("presence").is_none());
}

#[tokio::test]
async fn devices_list_options_send_literal_true_when_set() {
    let (client, shared, mut rx) = fake_client();
    let handle = tokio::spawn(async move {
        client
            .devices_with(DevicesListOptions {
                managed: true,
                presence: true,
                own: true,
            })
            .await
    });

    let request = recv_request(&mut rx).await;
    assert_eq!(request["type"].as_str(), Some("devices.list"));
    assert_eq!(request["managed"].as_bool(), Some(true));
    assert_eq!(request["presence"].as_bool(), Some(true));
    assert_eq!(request["own"].as_bool(), Some(true));

    let id = request["id"]
        .as_str()
        .expect("minted request id")
        .to_owned();
    shared
        .settle(&json!({"id": id, "type": "response", "ok": true, "data": {"devices": []}}))
        .expect("settles the devices.list response");
    let rows = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("client task joins in time")
        .expect("spawned task does not panic")
        .expect("devices_with succeeds");
    assert!(rows.is_empty());
}

#[tokio::test]
async fn sessions_list_own_is_sent_when_set() {
    let (client, _, mut rx) = fake_client();
    let handle = tokio::spawn(async move {
        client
            .sessions_list_with(ListingQuery {
                own: true,
                rows: Some(7),
                ..ListingQuery::default()
            })
            .await
    });

    let request = recv_request(&mut rx).await;
    assert_eq!(request["type"].as_str(), Some("sessions.list"));
    assert_eq!(request["own"].as_bool(), Some(true));
    assert_eq!(request["rows"].as_u64(), Some(7));

    // The outgoing request is what is under test; the multi-event listing round is not driven.
    handle.abort();
}

#[tokio::test]
async fn default_sessions_list_sends_no_own() {
    let (client, _, mut rx) = fake_client();
    let handle =
        tokio::spawn(async move { client.sessions_list_with(ListingQuery::default()).await });

    let request = recv_request(&mut rx).await;
    assert_eq!(request["type"].as_str(), Some("sessions.list"));
    assert!(request.get("own").is_none());
    assert!(request.get("filter").is_none());
    assert!(request.get("rows").is_none());
    assert!(request.get("unlisted").is_none());
    assert_eq!(request.as_object().unwrap().len(), 2, "{request}");

    handle.abort();
}

fn device_row_fixture() -> Value {
    json!({
        "device": "dev-peer",
        "label": "Workstation",
        "kind": "desktop",
        "platform": "linux",
        "last_seen_ms": 1234,
        "online": false,
    })
}

#[test]
fn device_row_decodes_presence_current_and_legacy() {
    assert_eq!(DEVICE_PRESENCES, ["online", "asleep", "offline"]);
    for presence in DEVICE_PRESENCES {
        let mut value = device_row_fixture();
        value["presence"] = json!(presence);
        let row: DeviceRow = serde_json::from_value(value).expect("known presence decodes");
        let serialized = serde_json::to_value(&row).expect("row serializes");
        assert_eq!(serialized["presence"].as_str(), Some(presence));
    }

    let online = json!({
        "device": "dev-self",
        "label": "W",
        "kind": "desktop",
        "platform": "linux",
        "last_seen_ms": 1234,
        "online": true,
        "presence": "online",
        "current": true
    });
    let row: DeviceRow = serde_json::from_value(online).expect("online current row decodes");
    assert_eq!(row.presence, Some(DevicePresence::Online));
    assert_eq!(row.current, Some(true));
    assert_eq!(row.managed, None);

    // A legacy row without the new optional fields decodes with them absent and re-serializes
    // unchanged (the optional fields are skipped when None).
    let legacy = device_row_fixture();
    let row: DeviceRow = serde_json::from_value(legacy.clone()).expect("legacy row decodes");
    assert_eq!(row.managed, None);
    assert_eq!(row.presence, None);
    assert_eq!(row.current, None);
    let serialized = serde_json::to_value(&row).expect("legacy row serializes");
    assert_eq!(serialized, legacy);
}

#[test]
fn device_row_rejects_unknown_presence_and_wrong_current_type() {
    let mut away = device_row_fixture();
    away["presence"] = json!("away");
    assert!(
        serde_json::from_value::<DeviceRow>(away).is_err(),
        "an unknown presence value fails to decode"
    );

    let mut yes = device_row_fixture();
    yes["current"] = json!("yes");
    assert!(
        serde_json::from_value::<DeviceRow>(yes).is_err(),
        "a non-boolean current fails to decode"
    );
}

#[test]
fn device_row_ignores_an_unknown_future_field() {
    let mut with_future = device_row_fixture();
    with_future["future"] = json!("v2");
    let row: DeviceRow = serde_json::from_value(with_future)
        .expect("an unrelated future field is ignored, not denied");
    let serialized = serde_json::to_value(&row).expect("row serializes");
    // The closed typed row does not retain the unknown field, but it did not refuse to decode.
    assert!(serialized.get("future").is_none());
    assert_eq!(serialized, device_row_fixture());
}

#[test]
fn device_offline_is_known_and_not_refused_before_sending() {
    assert_eq!(ERROR_CODES.len(), 33);
    let unknown_delivery = ERROR_CODES
        .iter()
        .position(|code| *code == "unknown_delivery")
        .expect("unknown_delivery is an error code");
    assert_eq!(ERROR_CODES[unknown_delivery + 1], "device_offline");
    assert!(ERROR_CODES.contains(&"device_offline"));
    assert!(
        !REFUSED_BEFORE_SENDING.contains(&"device_offline"),
        "device_offline is a relay answer, not a code refused before sending"
    );
}

#[tokio::test(start_paused = true)]
async fn expired_hold_accepts_late_answer_within_hold() {
    let (client, shared, mut rx) = fake_client_with_hold(Some(Duration::from_secs(10)));
    let handle = tokio::spawn(async move { client.request("test", json!({})).await });
    let request = recv_request(&mut rx).await;
    let id = request["id"].as_str().expect("request id").to_owned();
    let error = handle
        .await
        .expect("request task")
        .expect_err("request times out");
    assert_eq!(error.code, "request_timeout");
    let reply = json!({"id": id, "ok": true, "data": {}});
    shared.settle(&reply).expect("late answer within hold");
    tokio::time::advance(Duration::from_secs(11)).await;
    let err = shared.settle(&reply).expect_err("hold has expired");
    assert_eq!(err.code, "protocol_violation");
}

#[tokio::test]
async fn expired_hold_rejects_completed_duplicate() {
    let (client, shared, mut rx) = fake_client_with_hold(Some(Duration::from_secs(10)));
    let handle = tokio::spawn(async move { client.request("test", json!({})).await });
    let request = recv_request(&mut rx).await;
    let id = request["id"].as_str().expect("request id").to_owned();
    let reply = json!({"id": id, "ok": true, "data": {}});
    shared.settle(&reply).expect("first answer");
    handle
        .await
        .expect("request task")
        .expect("request succeeds");
    let err = shared
        .settle(&reply)
        .expect_err("duplicate is not a timeout");
    assert_eq!(err.code, "protocol_violation");
}

#[tokio::test(start_paused = true)]
async fn default_hold_accepts_late_answer_forever() {
    let (client, shared, mut rx) = fake_client();
    let handle = tokio::spawn(async move { client.request("test", json!({})).await });
    let request = recv_request(&mut rx).await;
    let id = request["id"].as_str().expect("request id").to_owned();
    let error = handle
        .await
        .expect("request task")
        .expect_err("request times out");
    assert_eq!(error.code, "request_timeout");
    tokio::time::advance(Duration::from_secs(60)).await;
    shared
        .settle(&json!({"id": id, "ok": true, "data": {}}))
        .expect("default keeps the late id");
}

#[tokio::test(start_paused = true)]
async fn expired_hold_cancelled_request_spares_unrelated_and_expires() {
    let (client, shared, mut rx) = fake_client_with_hold(Some(Duration::from_secs(10)));
    let client = Arc::new(client);
    let cancelled = {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.request("cancelled", json!({})).await })
    };
    let cancelled_id = recv_request(&mut rx).await["id"]
        .as_str()
        .expect("cancelled request id")
        .to_owned();
    let unrelated = {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.request("unrelated", json!({})).await })
    };
    let unrelated_id = recv_request(&mut rx).await["id"]
        .as_str()
        .expect("unrelated request id")
        .to_owned();

    cancelled.abort();
    assert!(
        cancelled
            .await
            .expect_err("aborted request task is cancelled")
            .is_cancelled()
    );

    {
        let pending = shared.pending();
        assert!(!pending.waiting.contains_key(&cancelled_id));
        assert!(pending.waiting.contains_key(&unrelated_id));
        assert!(pending.expired.contains_key(&cancelled_id));
    }
    assert_eq!(client.open_work().requests, 1);

    shared
        .settle(&json!({"id": cancelled_id, "ok": true, "data": {}}))
        .expect("late answer to a cancelled request is dropped within the hold");
    assert_eq!(client.open_work().requests, 1);

    shared
        .settle(&json!({"id": unrelated_id, "ok": true, "data": {"answer": 7}}))
        .expect("unrelated request settles on the same connection");
    let answer = unrelated
        .await
        .expect("unrelated task joins")
        .expect("unrelated request succeeds");
    assert_eq!(answer["answer"].as_u64(), Some(7));

    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::task::yield_now().await;
    assert!(shared.pending().expired.is_empty());
    let error = shared
        .settle(&json!({"id": cancelled_id, "ok": true, "data": {}}))
        .expect_err("the hold for a cancelled request has expired");
    assert_eq!(error.code, "protocol_violation");
}

#[tokio::test(start_paused = true)]
async fn default_hold_cancelled_request_keeps_its_late_answer_quiet() {
    let (client, shared, mut rx) = fake_client();
    let client = Arc::new(client);
    let cancelled = {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.request("cancelled", json!({})).await })
    };
    let cancelled_id = recv_request(&mut rx).await["id"]
        .as_str()
        .expect("cancelled request id")
        .to_owned();

    cancelled.abort();
    assert!(
        cancelled
            .await
            .expect_err("aborted request task is cancelled")
            .is_cancelled()
    );
    assert!(shared.pending().waiting.is_empty());
    assert!(shared.pending().expired.is_empty());

    tokio::time::advance(Duration::from_secs(60)).await;
    shared
        .settle(&json!({"id": cancelled_id, "ok": true, "data": {}}))
        .expect("default keeps the late answer to a cancelled id quiet");
}
