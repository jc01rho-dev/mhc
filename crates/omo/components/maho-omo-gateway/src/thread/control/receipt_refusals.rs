//! The receipt protocol's own answers (`tool_receipts.rs`): fixed text, so a refusal before anything ran names no store
//! error (non-disclosure, #14995) and a repeat answers the same sentence.
//!
//! Upstream counterpart: `thread/control/receipt-refusals.ts`.

use serde_json::{Value, json};

use crate::thread::errors::thread_tool_failure;

use super::operations::error_json;
use super::refusal_texts::{Slots, refusal_result};

fn failure(code: &str, message: &str, next_action: &str) -> Value {
    error_json(thread_tool_failure(code, message, next_action, None))
}

/// Every recovery slot is held: the call is refused before its admission, so no recoverable key is ever dropped. The
/// bound is the surface's (`max_keys`), four thousand unless a test bounded it lower.
pub fn recovery_full_refusal(max_keys: usize) -> Value {
    let mut slots = Slots::new();
    slots.insert("max_keys".to_owned(), max_keys.to_string());
    refusal_result(
        "control.receipt_recovery_full",
        &slots,
        Some(json!({ "budget": "receipt_recovery", "max_keys": max_keys })),
    )
}

pub fn store_locked() -> Value {
    failure(
        "overloaded",
        "The gateway store is locked by another process; nothing ran.",
        "Wait a few seconds, then retry the call.",
    )
}

pub fn store_failed() -> Value {
    failure(
        "internal_error",
        "The gateway store could not record the call; nothing ran.",
        "Retry the call; if it keeps failing, check the gateway store.",
    )
}

pub fn key_conflict() -> Value {
    failure(
        "idempotency_conflict",
        "The idempotency key was already used with different arguments.",
        "Retry with a new idempotency_key.",
    )
}

/// The key is held by a running call, or by one this instance could not settle (`note`): that call may have acted.
pub fn key_busy(note: Option<&str>) -> Value {
    match note {
        Some(note) => error_json(thread_tool_failure(
            "idempotency_uncertain",
            "The earlier operation may have been delivered.",
            "Read the target transcript before deciding whether to retry.",
            Some(json!({ "error_note": note })),
        )),
        None => failure(
            "idempotency_in_progress",
            "The same operation is already in progress.",
            "Wait for the earlier call to settle, then retry.",
        ),
    }
}
