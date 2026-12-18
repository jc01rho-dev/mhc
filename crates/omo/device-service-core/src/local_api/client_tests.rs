use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::time::Duration;

use serde_json::json;
use tokio::sync::oneshot;

use super::{Pending, PendingRequest, Shared};

fn shared_with_waiting(waiting: HashMap<String, super::Settle>, next_id: u64) -> Shared {
    Shared {
        writer: tokio::sync::Mutex::new(None),
        pending: Mutex::new(Pending { waiting }),
        subscribers: Mutex::new(Vec::new()),
        next_id: AtomicU64::new(next_id),
        listings: AtomicUsize::new(0),
        ended: AtomicBool::new(false),
        oversized: AtomicU64::new(0),
        request_timeout: Duration::from_secs(30),
    }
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
