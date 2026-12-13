//! A successor's route connection to a predecessor, and the predecessor's handoff close of it
//! (senpi `predecessor-peer.ts` + `route-handoff-close.ts`, senpi#8043).
//!
//! NATIVE-DIVERGENCE(senpi#8043): the mhc host never forwards a client command over a
//! predecessor route connection, so the successor-side replay loop ("still pending after the
//! handoff record means it was never read — replay it locally") has nothing to replay here. What
//! does transfer is the predecessor's side of the contract, which the host's own connection close
//! already exposes: a deliberate handoff close answers every routed request it read, then writes
//! `socket_closing {code: "host_handoff"}` before half-closing. A client that does not know the
//! record ignores it and sees the close, exactly as before.
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The record a predecessor writes last before half-closing a route connection (senpi
/// `ROUTE_HANDOFF_CLOSING`): every request it read is answered, so one still pending at its
/// successor was never read there.
pub const ROUTE_HANDOFF_CLOSING_TYPE: &str = "socket_closing";
pub const ROUTE_HANDOFF_CLOSING_CODE: &str = "host_handoff";

/// The `socket_closing {code: "host_handoff"}` record, with its code's fixed retryability (senpi
/// `SOCKET_CLOSING_CODES.host_handoff`: a new connection may succeed, so it is retryable).
pub fn route_handoff_closing_record() -> Value {
    json!({
        "type": ROUTE_HANDOFF_CLOSING_TYPE,
        "code": ROUTE_HANDOFF_CLOSING_CODE,
        "retryable": true,
    })
}

/// Whether `record` is a predecessor's handoff announcement (senpi `value.type === "socket_closing"
/// && value.code === "host_handoff"` in `PredecessorPeer`).
pub fn is_route_handoff_closing(record: &Value) -> bool {
    record.get("type").and_then(Value::as_str) == Some(ROUTE_HANDOFF_CLOSING_TYPE)
        && record.get("code").and_then(Value::as_str) == Some(ROUTE_HANDOFF_CLOSING_CODE)
}

/// Why a successor's request to a predecessor has no answer (senpi `RouteDisconnected`).
///
/// `handed_off` is the #8043 distinction: the predecessor announced its handoff close after
/// answering every request it read, so a request still pending was never read — reporting it as
/// not sent is what lets the caller replay it locally exactly once. An abrupt close reports the
/// outcome unknown instead, because a mutation may have been committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteDisconnected {
    pub sent: bool,
    pub handed_off: bool,
}

impl RouteDisconnected {
    /// An outcome-unknown disconnect (senpi `new RouteDisconnected(true)`): the request was
    /// written, so it must never be replayed.
    pub const fn outcome_unknown() -> Self {
        Self {
            sent: true,
            handed_off: false,
        }
    }

    /// A not-sent disconnect (senpi `new RouteDisconnected(false)`): nothing reached the predecessor.
    pub const fn not_sent() -> Self {
        Self {
            sent: false,
            handed_off: false,
        }
    }
}

impl std::fmt::Display for RouteDisconnected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(if self.sent {
            "predecessor_delivery_outcome_unknown"
        } else {
            "predecessor_not_sent"
        })
    }
}

impl std::error::Error for RouteDisconnected {}

/// The successor's pending route requests: what a close leaves unanswered, and how the handoff
/// announcement reclassifies it (senpi `PredecessorPeer.pending` + its `socket_closing` watch).
#[derive(Default)]
pub struct RoutePending {
    handed_off: AtomicBool,
}

impl RoutePending {
    /// Records the predecessor's `socket_closing {host_handoff}` announcement (senpi: the record
    /// arrives after every read request was answered, so anything still pending was never read).
    pub fn observe_record(&self, record: &Value) {
        if is_route_handoff_closing(record) {
            self.handed_off.store(true, Ordering::SeqCst);
        }
    }

    /// The disconnect a request still pending at the close settles with.
    pub fn disconnected(&self) -> RouteDisconnected {
        let handed_off = self.handed_off.load(Ordering::SeqCst);
        RouteDisconnected {
            sent: !handed_off,
            handed_off,
        }
    }

    /// Whether the handoff announcement was seen.
    pub fn handed_off(&self) -> bool {
        self.handed_off.load(Ordering::SeqCst)
    }
}

impl std::fmt::Debug for RoutePending {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RoutePending")
            .field("handed_off", &self.handed_off())
            .finish()
    }
}

/// One route connection's close, as the predecessor drives it (senpi `RouteHandoffConnection`).
pub trait RouteHandoffConnection: Send {
    /// Stops reading the socket: a line not read by now is never handled.
    fn stop_reading(&mut self);
    /// Settles every request already read (its real result, or the parked refusal).
    fn answered(&mut self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    /// Flushes those answers.
    fn flush(&mut self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    /// Writes one already-serialized line.
    fn write_raw(&mut self, chunk: &str);
    /// Half-closes, so the closing record flushes before the end.
    fn half_close(&mut self);
}

/// The predecessor's handoff close of a successor's route connection (senpi `closeRouteForHandoff`,
/// senpi#8043): stop reading, settle and flush every request already read, write
/// `socket_closing {code: "host_handoff"}`, then half-close. A request that outlives the grace stays
/// unanswered and the record is withheld, so the close stays an unknown outcome — the announcement
/// is only ever written when this host knows the outcome of everything it read.
pub async fn close_route_for_handoff(
    connection: &mut (dyn RouteHandoffConnection + Send),
    grace_ms: u64,
) {
    connection.stop_reading();
    let settled = tokio::time::timeout(
        std::time::Duration::from_millis(grace_ms),
        connection.answered(),
    )
    .await
    .is_ok();
    connection.flush().await;
    if settled {
        let record = route_handoff_closing_record().to_string();
        connection.write_raw(&format!("{record}\n"));
    }
    connection.half_close();
}

/// Whether a timed-out route request must still report its outcome unknown even though its own
/// write was rejected as not sent (senpi: "this command was written, so its outcome is unknown
/// even when a liveness probe found the connection already cut").
pub fn route_outcome_unknown(cause: &RouteDisconnected) -> bool {
    !cause.sent && !cause.handed_off
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Sequence {
        steps: Arc<Mutex<Vec<String>>>,
        answered: Arc<(tokio::sync::Notify, AtomicBool)>,
    }

    impl RouteHandoffConnection for Sequence {
        fn stop_reading(&mut self) {
            self.steps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("stop".into());
        }
        fn answered(
            &mut self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            let steps = Arc::clone(&self.steps);
            let gate = Arc::clone(&self.answered);
            Box::pin(async move {
                steps
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("await-answers".into());
                gate.0.notified().await;
            })
        }
        fn flush(
            &mut self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            let steps = Arc::clone(&self.steps);
            Box::pin(async move {
                steps
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("flush".into());
            })
        }
        fn write_raw(&mut self, chunk: &str) {
            self.steps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!("write {}", chunk.trim()));
        }
        fn half_close(&mut self) {
            self.steps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("half-close".into());
        }
    }

    fn sequence() -> (Sequence, Arc<(tokio::sync::Notify, AtomicBool)>) {
        let gate = Arc::new((tokio::sync::Notify::new(), AtomicBool::new(false)));
        (
            Sequence {
                steps: Arc::new(Mutex::new(Vec::new())),
                answered: Arc::clone(&gate),
            },
            gate,
        )
    }

    /// senpi#8043: reading stops before anything is answered, and the closing record is written
    /// only after every read request is flushed.
    #[tokio::test(start_paused = true)]
    async fn a_handoff_close_stops_reading_then_writes_socket_closing_after_flushing() {
        let (mut connection, gate) = sequence();
        let closing = tokio::spawn(async move {
            close_route_for_handoff(&mut connection, 60_000).await;
            connection
        });
        tokio::task::yield_now().await;
        gate.0.notify_one();
        let connection = closing
            .await
            .unwrap_or_else(|cause| panic!("close: {cause}"));
        assert_eq!(
            *connection
                .steps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [
                "stop".to_owned(),
                "await-answers".to_owned(),
                "flush".to_owned(),
                format!(
                    "write {}",
                    crate::jsonl::serialize_json_line(&route_handoff_closing_record())
                        .unwrap_or_default()
                        .trim()
                ),
                "half-close".to_owned(),
            ]
        );
    }

    /// senpi#8043: a request that outlives the grace withholds the announcement, so the close stays
    /// an unknown outcome rather than a safe replay.
    #[tokio::test(start_paused = true)]
    async fn a_request_outliving_the_grace_withholds_the_closing_record() {
        struct Never {
            steps: Arc<Mutex<Vec<String>>>,
        }
        impl RouteHandoffConnection for Never {
            fn stop_reading(&mut self) {
                self.steps
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("stop".into());
            }
            fn answered(
                &mut self,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                Box::pin(std::future::pending())
            }
            fn flush(
                &mut self,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                Box::pin(std::future::ready(()))
            }
            fn write_raw(&mut self, chunk: &str) {
                self.steps
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(chunk.to_owned());
            }
            fn half_close(&mut self) {
                self.steps
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("half-close".into());
            }
        }
        let steps = Arc::new(Mutex::new(Vec::new()));
        let mut connection = Never {
            steps: Arc::clone(&steps),
        };
        close_route_for_handoff(&mut connection, 1_000).await;
        assert_eq!(
            *steps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ["stop".to_owned(), "half-close".to_owned()]
        );
    }

    /// senpi#8043: a still-pending request after the announcement was never read, so it replays;
    /// an abrupt close keeps reporting an unknown outcome instead.
    #[test]
    fn a_pending_request_after_the_announcement_replays_and_an_abrupt_close_does_not() {
        let pending = RoutePending::default();
        assert_eq!(pending.disconnected(), RouteDisconnected::outcome_unknown());
        pending.observe_record(
            &json!({"type":"socket_closing","code":"unknown_future_code","retryable":true}),
        );
        assert!(!pending.handed_off());
        pending.observe_record(&route_handoff_closing_record());
        assert!(pending.handed_off());
        assert_eq!(pending.disconnected().sent, false);
        assert_eq!(pending.disconnected().handed_off, true);
        assert_eq!(pending.disconnected().to_string(), "predecessor_not_sent");
        assert!(route_outcome_unknown(&RouteDisconnected::not_sent()));
        assert!(!route_outcome_unknown(&pending.disconnected()));
        assert!(!route_outcome_unknown(&RouteDisconnected::outcome_unknown()));
    }

    /// The record's exact wire shape, and the one client that ignores an unknown code is unaffected:
    /// only `host_handoff` is an announcement, every other record passes through. This is the
    /// pre-#8043 successor's path, which keeps serving.
    #[test]
    fn only_the_handoff_code_is_an_announcement_and_the_record_names_it() {
        let record = route_handoff_closing_record();
        assert_eq!(record["type"], "socket_closing");
        assert_eq!(record["code"], "host_handoff");
        assert_eq!(record["retryable"], true);
        assert!(is_route_handoff_closing(&record));
        assert!(!is_route_handoff_closing(
            &json!({"type":"socket_closing","code":"unknown_future_code","retryable":true})
        ));
        assert!(!is_route_handoff_closing(
            &json!({"type":"response","code":"host_handoff"})
        ));
    }
}
