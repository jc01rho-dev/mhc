//! The query-only read of the caller's own delivery: `thread_read { thread, delivery_id }` (omo#14623).
//!
//! Upstream counterpart: `thread/remote/receipt.ts`. Only the authenticated caller's own send is answered. A remote
//! send's retained receipt answers through its reconciliation; any other delivery answers from the gateway store's
//! receipt outcome. Upstream's reconciliation also asks the peer device for its receipt over the sessions port; this
//! build's port has no such query, so the peer is never asked and the retained outcome stands, as it does upstream when
//! the peer does not know the query.

use serde_json::Value;

use crate::thread::contracts_results::ThreadReceiptOk;
use crate::thread::control::operations::{error_json, ok_json};
use crate::thread::errors::thread_tool_failure;
use crate::thread::store_api::GatewayStoreApi;
use crate::thread::store_ops::{ReceiptOutcomeRequest, StoreError};
use crate::thread::store_tool_receipts::ReconcileRemoteReceiptRequest;
use crate::thread::types::ReceiptOutcome;

/// What became of `delivery_id`, which `caller` sent to exactly `thread`, as the tool's answer.
pub fn read_receipt(
    store: &dyn GatewayStoreApi,
    caller: &str,
    thread: &str,
    delivery_id: &str,
) -> Value {
    match outcome_of(store, caller, thread, delivery_id) {
        Ok(outcome) => ok_json(&ThreadReceiptOk {
            thread: thread.to_owned(),
            delivery_id: delivery_id.to_owned(),
            outcome,
        }),
        Err(error) => error_json(thread_tool_failure(
            "internal_error",
            format!("The gateway store could not answer: {error}"),
            "Retry the call; if it keeps failing, check the gateway store.",
            None,
        )),
    }
}

fn outcome_of(
    store: &dyn GatewayStoreApi,
    caller: &str,
    thread: &str,
    delivery_id: &str,
) -> Result<ReceiptOutcome, StoreError> {
    let principal = format!("session:{caller}");
    let Some(retained) = store.remote_receipt(store.now(), &principal, delivery_id)? else {
        return store.receipt_outcome(&ReceiptOutcomeRequest {
            now: store.now(),
            principal,
            delivery_id: delivery_id.to_owned(),
            target_durable_id: thread.to_owned(),
            session_path: None,
        });
    };
    let sent = &retained.result;
    if sent["thread_id"].as_str() != Some(thread) {
        return Ok(ReceiptOutcome::OutcomeUnavailable);
    }
    let reconciled = reconcile_remote_receipt(store, caller, &retained.idempotency_key, sent)?;
    Ok(serde_json::from_value(reconciled["outcome"].clone())
        .unwrap_or(ReceiptOutcome::OutcomeUnavailable))
}

/// A remote send answered from its own retained receipt, as the sender's relay transport answers a keyed repeat and
/// `thread_read { delivery_id }` reads the outcome: `first` is the send's recorded success. A success whose peer gave
/// no usable delivery id already proves the key was used, so it is marked deduplicated with the outcome unavailable
/// and the receipt is not consulted (omo 6ca0716463). Otherwise the retained outcome is reconciled; this build's
/// sessions port has no receipt query to the peer, so the peer is never asked and what the receipt holds stands.
pub fn reconcile_remote_receipt(
    store: &dyn GatewayStoreApi,
    caller: &str,
    key: &str,
    first: &Value,
) -> Result<Value, StoreError> {
    let unavailable =
        || serde_json::to_value(ReceiptOutcome::OutcomeUnavailable).unwrap_or(Value::Null);
    let mut answer = first.clone();
    let Some(delivery_id) = first["delivery_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
    else {
        if let Some(object) = answer.as_object_mut() {
            object.insert("deduplicated".to_owned(), Value::Bool(true));
            object.insert("outcome".to_owned(), unavailable());
        }
        return Ok(answer);
    };
    let outcome = store.reconcile_remote_receipt(&ReconcileRemoteReceiptRequest {
        now: store.now(),
        principal: format!("session:{caller}"),
        idempotency_key: key.to_owned(),
        delivery_id: delivery_id.to_owned(),
        target_durable_id: first["thread_id"].as_str().unwrap_or_default().to_owned(),
        device: first["device"].as_str().unwrap_or_default().to_owned(),
        outcome: ReceiptOutcome::OutcomeUnavailable,
    })?;
    if let Some(object) = answer.as_object_mut() {
        object.insert("deduplicated".to_owned(), Value::Bool(true));
        object.insert(
            "outcome".to_owned(),
            serde_json::to_value(outcome).unwrap_or_else(|_| unavailable()),
        );
    }
    Ok(answer)
}
