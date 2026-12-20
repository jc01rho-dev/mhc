//! The public admission authority on the supervisor's loop (senpi `host-admission.ts`). A ready probe is
//! informational: every open must still pass this gate, including on held sockets.
use serde_json::{Map, Value, json};
use std::sync::Mutex;

/// The `reclaim_reason` a ready protocol report carries when the supervisor lost its owner and sees no remaining
/// lease or work (senpi `host-admission.ts`, #8645); observation only, never permission to stop the host.
pub const RECLAIM_REASON_OWNER_GONE: &str = "owner_gone";

pub struct HostAdmission {
    info: Mutex<Map<String, Value>>,
    stopped: tokio::sync::watch::Sender<bool>,
    /// Refusals the stop listeners started; `flush` awaits them within a bound.
    replies: Mutex<Vec<tokio::sync::oneshot::Receiver<()>>>,
    /// Clients refused `host_unavailable` since the last hop to the host that connected (senpi#7388).
    hop_refused: std::sync::atomic::AtomicUsize,
    /// senpi `HostAdmission.reclaimable`: whether the protocol report names `reclaim_reason: "owner_gone"` (#8645).
    reclaimable: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl HostAdmission {
    pub fn new(info: Map<String, Value>) -> Self {
        Self::with_reclaimable(info, None)
    }

    pub fn with_reclaimable(
        info: Map<String, Value>,
        reclaimable: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Self {
        Self {
            info: Mutex::new(info),
            stopped: tokio::sync::watch::channel(false).0,
            replies: Mutex::new(Vec::new()),
            hop_refused: std::sync::atomic::AtomicUsize::new(0),
            reclaimable,
        }
    }

    /// One client's hop to the host failed; `true` for the first failure of an outage, the one the supervisor logs.
    pub fn hop_failed(&self) -> bool {
        self.hop_refused
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            == 0
    }

    /// A hop to the host connected: the outage, if any, is over. Answers how many clients it refused.
    pub fn hop_succeeded(&self) -> Option<usize> {
        match self
            .hop_refused
            .swap(0, std::sync::atomic::Ordering::SeqCst)
        {
            0 => None,
            refused => Some(refused),
        }
    }

    pub fn stopping(&self) -> bool {
        *self.stopped.borrow()
    }

    pub fn protocol(&self) -> Map<String, Value> {
        let mut info = self
            .info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let stopping = self.stopping();
        info.insert(
            "lifecycle".into(),
            if stopping { "stopping" } else { "ready" }.into(),
        );
        if !stopping
            && self
                .reclaimable
                .as_ref()
                .is_some_and(|reclaimable| reclaimable())
        {
            info.insert("reclaim_reason".into(), RECLAIM_REASON_OWNER_GONE.into());
        }
        info
    }

    pub fn observe(&self, info: Map<String, Value>) {
        *self
            .info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = info;
    }

    /// Synchronous and monotonic; runs before any child signal or awaited teardown.
    pub fn stop(&self) {
        self.stopped
            .send_if_modified(|stopped| !std::mem::replace(stopped, true));
    }

    /// A stop listener (senpi `onStop`): resolves when admission stops.
    pub fn on_stop(&self) -> tokio::sync::watch::Receiver<bool> {
        self.stopped.subscribe()
    }

    /// Registers a stop listener's refusal so `flush` can wait for it.
    pub fn track_reply(&self) -> tokio::sync::oneshot::Sender<()> {
        let (done, wait) = tokio::sync::oneshot::channel();
        self.replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(wait);
        done
    }

    /// Flush within the caller's existing five-second cleanup allowance; a stalled reader cannot pin exit.
    pub async fn flush(&self) {
        let replies = std::mem::take(
            &mut *self
                .replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(2_000),
            futures::future::join_all(replies),
        )
        .await;
    }
}

/// senpi `hostStoppingResponse`.
pub fn host_stopping_response(
    id: Option<&Value>,
    command: &str,
    admission: &HostAdmission,
) -> Value {
    let mut response = Map::new();
    if let Some(id) = id.filter(|id| id.is_string()) {
        response.insert("id".into(), id.clone());
    }
    response.insert("type".into(), "response".into());
    response.insert("command".into(), command.into());
    response.insert("success".into(), false.into());
    response.insert("error".into(), "host_stopping".into());
    response.insert("errorCode".into(), "host_stopping".into());
    response.insert(
        "errorData".into(),
        json!({"instanceId": admission.protocol().get("instanceId").cloned().unwrap_or(Value::Null)}),
    );
    Value::Object(response)
}

/// Why a connection has no hop to the host; `retry_after_ms` when the host answered that it is busy (senpi#7168).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HopFailure {
    pub detail: String,
    pub retry_after_ms: Option<u64>,
}

/// senpi `hostBusyResponse` (senpi#7168): the host is alive but could not take this connection in its pre-auth budget,
/// so the request was never delivered and the same request may be retried after `retry_after_ms`.
pub fn host_busy_response(
    id: Option<&Value>,
    command: &str,
    detail: &str,
    retry_after_ms: u64,
) -> Value {
    let mut response = Map::new();
    if let Some(id) = id.filter(|id| id.is_string()) {
        response.insert("id".into(), id.clone());
    }
    response.insert("type".into(), "response".into());
    response.insert("command".into(), command.into());
    response.insert("success".into(), false.into());
    response.insert("error".into(), format!("host_busy: {detail}").into());
    response.insert("errorCode".into(), "host_busy".into());
    response.insert(
        "errorData".into(),
        json!({"reason": "internal_connection_busy", "detail": detail, "retry_after_ms": retry_after_ms}),
    );
    Value::Object(response)
}

/// senpi `hostUnavailableResponse` (senpi#7388): the supervisor could not reach its host for this connection, so the
/// request was never delivered.
pub fn host_unavailable_response(id: Option<&Value>, command: &str, detail: &str) -> Value {
    let mut response = Map::new();
    if let Some(id) = id.filter(|id| id.is_string()) {
        response.insert("id".into(), id.clone());
    }
    response.insert("type".into(), "response".into());
    response.insert("command".into(), command.into());
    response.insert("success".into(), false.into());
    response.insert("error".into(), format!("host_unavailable: {detail}").into());
    response.insert("errorCode".into(), "host_unavailable".into());
    response.insert(
        "errorData".into(),
        json!({"reason": "internal_connection_failed", "detail": detail}),
    );
    Value::Object(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_reclaimable_ready_host_names_owner_gone_and_a_stopping_one_does_not() {
        let info = json!({"instanceId":"i","capabilities":[]})
            .as_object()
            .cloned()
            .unwrap_or_default();
        let admission =
            HostAdmission::with_reclaimable(info.clone(), Some(std::sync::Arc::new(|| true)));
        assert_eq!(admission.protocol()["lifecycle"], "ready");
        assert_eq!(
            admission.protocol()["reclaim_reason"],
            RECLAIM_REASON_OWNER_GONE
        );
        // A stopping host is never offered as reclaimable.
        admission.stop();
        assert_eq!(admission.protocol()["lifecycle"], "stopping");
        assert!(!admission.protocol().contains_key("reclaim_reason"));
        // A host whose owner still holds it names nothing either.
        let held = HostAdmission::with_reclaimable(info, Some(std::sync::Arc::new(|| false)));
        assert!(!held.protocol().contains_key("reclaim_reason"));
    }

    #[test]
    fn stop_is_monotonic_and_reported_in_protocol_and_refusals() {
        let admission = HostAdmission::new(
            json!({"instanceId":"i","capabilities":[]})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        assert_eq!(admission.protocol()["lifecycle"], "ready");
        admission.stop();
        admission.stop();
        assert!(admission.stopping());
        assert_eq!(admission.protocol()["lifecycle"], "stopping");
        assert_eq!(
            host_stopping_response(Some(&json!(7)), "open_session", &admission),
            json!({"type":"response","command":"open_session","success":false,"error":"host_stopping","errorCode":"host_stopping","errorData":{"instanceId":"i"}})
        );
    }
}
