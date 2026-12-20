//! The one send book: a keyed send to a thread on this device admits here before any transport.
//!
//! Upstream counterpart: `thread/sdk-core/send-book.ts` (omo#15021, #14951). The book is scoped by (resolved thread,
//! key, principal class), so one key sent to one thread delivers once across the thread tools and the SDK. A person, a
//! script and a session are one class (`Local`); a connector and a service keep a book of their own. A replay answers
//! the outcome and identifiers only, never the message; a different message under the key is `idempotency_conflict`
//! with no text from either. Until the engine shares one id space between prompts and deliveries (senpi#7479) the
//! guarantee holds for sends from ONE device.
//!
//! A send to another device is not admitted here: the relay transport's own receipt answers it
//! (`remote/receipt.rs`, `reconcile_remote_receipt`), one hand-off per sender.
//!
//! The book rides the gateway store's tool receipts under the principal `send:<class>:here/<thread>` and the
//! operation `thread_send`; the stored key is a hash over the scope, so the store cannot list anyone's keys.

use serde_json::{Map, Value, json};

use super::engine::{GatewayDeliverRequest, GatewayEngine, GatewayResolution, sender_principal};
use super::errors::{ThreadToolFailure, thread_tool_failure};
use super::store_api::GatewayStoreApi;
use super::store_ops::{ReceiptOutcomeRequest, hash_args};
use super::store_tool_receipts::{
    ToolReceiptBegin, ToolReceiptBeginRequest, ToolReceiptScope, ToolReceiptSettleRequest,
    ToolReceiptSettlement,
};
use super::types::{GatewayDeliveryResult, GatewaySender};

/// The operation every book receipt is stored under.
pub const SEND_BOOK_OPERATION: &str = "thread_send";

/// Who may share a send's idempotency key (security owner's ruling, #15021).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendClass {
    /// A person, a script and a session.
    Local,
    Connector,
    Service,
}

impl SendClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Connector => "connector",
            Self::Service => "service",
        }
    }
}

fn refusal(
    code: &str,
    message: &str,
    next_action: &str,
    details: Option<Value>,
) -> GatewayDeliveryResult {
    GatewayDeliveryResult::Error {
        error: thread_tool_failure(code, message, next_action, details),
    }
}

fn store_failure(what: &str, message: String) -> GatewayDeliveryResult {
    refusal(
        "internal_error",
        &format!("{what}: {message}"),
        "Retry the call; if it keeps failing, check the gateway store.",
        None,
    )
}

/// Fields of a recorded send a replay keeps. `delivery` is read through [`repeated_delivery_kind`] and `outcome` is
/// read afresh, so neither is copied here.
const IDENTIFIERS: [&str; 7] = [
    "kind",
    "delivery_id",
    "thread_id",
    "effective_mode",
    "message_seq",
    "endpoint_kind",
    "collapsed",
];

/// The delivery kind a repeated send reports: the recorded kind (the current kind from slice D1, #14941, which changes
/// this one function to ask the holder).
pub fn repeated_delivery_kind(recorded: &Value) -> Option<Value> {
    recorded.get("delivery").cloned()
}

/// A replayed send: its identifiers and delivery kind marked deduplicated, with the delivery's current outcome read as
/// the repeating sender (another principal's delivery answers `outcome_unavailable`), as the gateway's own replay
/// reports it. A refusal replays as recorded.
fn replayed(
    store: &dyn GatewayStoreApi,
    sender: &GatewaySender,
    recorded: Value,
) -> GatewayDeliveryResult {
    if recorded.get("kind").and_then(Value::as_str) != Some("ok") {
        return serde_json::from_value(recorded).unwrap_or_else(|error| {
            store_failure("The recorded answer could not be read", error.to_string())
        });
    }
    let mut kept = Map::new();
    for field in IDENTIFIERS {
        if let Some(value) = recorded.get(field) {
            kept.insert(field.to_owned(), value.clone());
        }
    }
    if let Some(delivery) = repeated_delivery_kind(&recorded) {
        kept.insert("delivery".to_owned(), delivery);
    }
    kept.insert("deduplicated".to_owned(), Value::Bool(true));
    match serde_json::from_value::<GatewayDeliveryResult>(Value::Object(kept)) {
        Ok(GatewayDeliveryResult::Ok {
            thread_id,
            delivery_id,
            message_seq,
            delivery,
            effective_mode,
            endpoint_kind,
            collapsed,
            ..
        }) => {
            let outcome = match store.receipt_outcome(&ReceiptOutcomeRequest {
                now: store.now(),
                principal: sender_principal(sender),
                delivery_id: delivery_id.clone(),
                target_durable_id: thread_id.clone(),
                session_path: None,
            }) {
                Ok(outcome) => outcome,
                Err(error) => {
                    return store_failure("The gateway store could not answer", error.message());
                }
            };
            GatewayDeliveryResult::Ok {
                thread_id,
                delivery_id,
                message_seq,
                delivery,
                effective_mode,
                endpoint_kind,
                deduplicated: true,
                collapsed,
                outcome: Some(outcome),
            }
        }
        Ok(other) => other,
        Err(error) => store_failure("The recorded answer could not be read", error.to_string()),
    }
}

fn is_uncertain(error: &ThreadToolFailure) -> bool {
    error.code.as_str().ends_with("_uncertain")
}

/// Admits one keyed send to the local thread `thread` through the book, then runs `deliver` once and records its answer.
pub async fn through_send_book(
    store: &dyn GatewayStoreApi,
    sender: &GatewaySender,
    thread: &str,
    key: &str,
    class: SendClass,
    hashed: &Value,
    deliver: super::adapter::BoxFuture<GatewayDeliveryResult>,
) -> GatewayDeliveryResult {
    let principal = format!("send:{}:here/{thread}", class.as_str());
    let scope = ToolReceiptScope {
        idempotency_key: hash_args(&json!([principal, SEND_BOOK_OPERATION, key])),
        principal,
        operation: SEND_BOOK_OPERATION.to_owned(),
    };
    let begun = store.tool_receipt_begin(&ToolReceiptBeginRequest {
        scope: scope.clone(),
        now: store.now(),
        args_hash: hash_args(hashed),
        retry_uncertain: false,
    });
    match begun {
        Err(error) => {
            return store_failure(
                "The gateway store could not record the call; nothing ran",
                error.message(),
            );
        }
        Ok(ToolReceiptBegin::Replay { result }) => return replayed(store, sender, result),
        Ok(ToolReceiptBegin::Conflict) => {
            return refusal(
                "idempotency_conflict",
                "The idempotency key was already used with different arguments.",
                "Retry with a new idempotency_key.",
                None,
            );
        }
        Ok(ToolReceiptBegin::InProgress { .. }) => {
            return refusal(
                "idempotency_in_progress",
                "The same operation is already in progress.",
                "Wait for the earlier call to settle, then retry.",
                None,
            );
        }
        Ok(ToolReceiptBegin::Uncertain { .. } | ToolReceiptBegin::Retry { .. }) => {
            return refusal(
                "idempotency_uncertain",
                "The earlier operation may have been delivered.",
                "Read the target transcript before deciding whether to retry.",
                None,
            );
        }
        Ok(ToolReceiptBegin::Accepted) => {}
    }
    let sent = deliver.await;
    // A refused send wrote nothing (the gateway's own rule, #12925): its receipt is dropped, so the same key runs again
    // and answers the refusal it meets then. An uncertain answer may have delivered, so it is recorded and replayed
    // like any send that may have acted.
    let refused = matches!(&sent, GatewayDeliveryResult::Error { error } if !is_uncertain(error));
    let settlement = if refused {
        if matches!(store.tool_receipt_release(&scope), Ok(true)) {
            return sent;
        }
        // A receipt that cannot be dropped must not replay the refusal as final: it stays uncertain.
        ToolReceiptSettlement::Uncertain {
            error_note: "the refused send's receipt could not be released".to_owned(),
        }
    } else {
        ToolReceiptSettlement::Completed {
            result: serde_json::to_value(&sent).unwrap_or(Value::Null),
        }
    };
    // A receipt this call cannot settle stays prepared under this instance: a repeat answers in progress.
    let _ = store.tool_receipt_settle(&ToolReceiptSettleRequest {
        scope,
        now: store.now(),
        settlement,
    });
    sent
}

/// One keyed send, admitted through the book when it goes to a thread on this device. A send with no key, a notice
/// send, and a target the engine cannot resolve (it answers that refusal itself) go straight to the engine.
pub async fn deliver_through_book(
    engine: &GatewayEngine,
    request: GatewayDeliverRequest,
    class: SendClass,
) -> GatewayDeliveryResult {
    let key = request
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned);
    let Some(key) = key.filter(|_| request.notice.is_none()) else {
        return engine.deliver(request).await;
    };
    let options = engine.options();
    let target = match (options.resolve)(&request.target, request.all_scope).await {
        GatewayResolution::Ok(target) => target,
        GatewayResolution::Error(_) => return engine.deliver(request).await,
    };
    let mut hashed = Map::new();
    hashed.insert("message".to_owned(), Value::String(request.text.clone()));
    hashed.insert(
        "delivery".to_owned(),
        request
            .mode
            .map_or(Value::Null, |mode| Value::String(mode.as_str().to_owned())),
    );
    hashed.insert(
        "expected_turn_id".to_owned(),
        request.expected_turn_id.map_or(Value::Null, Value::from),
    );
    if let Some(collapse_key) = &request.collapse_key {
        hashed.insert(
            "collapse_key".to_owned(),
            Value::String(collapse_key.clone()),
        );
    }
    let sender = request.sender.clone();
    through_send_book(
        options.store.as_ref(),
        &sender,
        &target.durable_id,
        &key,
        class,
        &Value::Object(hashed),
        engine.deliver(request),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_repeated_send_reads_its_delivery_kind_from_the_record() {
        let recorded = json!({ "kind": "ok", "delivery": { "kind": "queued_offline" } });
        assert_eq!(
            repeated_delivery_kind(&recorded),
            Some(json!({ "kind": "queued_offline" }))
        );
        assert_eq!(repeated_delivery_kind(&json!({ "kind": "ok" })), None);
    }

    #[test]
    fn each_class_keeps_its_own_name() {
        assert_eq!(SendClass::Local.as_str(), "local");
        assert_eq!(SendClass::Connector.as_str(), "connector");
        assert_eq!(SendClass::Service.as_str(), "service");
    }
}
