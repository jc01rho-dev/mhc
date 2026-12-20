//! The codes a thread operation chooses, apart from the codes only a peer or a stored receipt can carry.
//!
//! Upstream counterpart: `thread/operation-errors.ts`. A peer or a stored receipt can carry a wire-only code; a new
//! thread operation does not choose one. The SDK contract (`omo_sdk_contract::HELD_CODES`) lists why it holds each of
//! them; a scenario test checks the two surfaces agree.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::errors::{ThreadErrorCode, ThreadToolFailure};

/// The thread codes a peer or a stored receipt can carry that a new thread operation does not choose.
pub const THREAD_WIRE_ONLY_CODES: [&str; 5] = [
    "orphaned",
    "no_active_turn",
    "approval_unavailable",
    "approval_route_locked",
    "transport_closed",
];

/// The codes thread operations produce, in wire order.
pub const THREAD_OPERATION_ERROR_CODES: &[&str] = &[
    "invalid_arguments",
    "caller_context_missing",
    "not_found",
    "reply_target_mismatch",
    "ambiguous_target",
    "scope_denied",
    "name_conflict",
    "not_resumable",
    "target_retired",
    "foreign_live_owner",
    "turn_conflict",
    "turn_active",
    "not_steerable",
    "message_too_large",
    "queue_full",
    "cursor_invalid",
    "cursor_stale",
    "idempotency_conflict",
    "idempotency_in_progress",
    "idempotency_uncertain",
    "delivered_unconfirmed",
    "prompt_not_started",
    "partial_commit",
    "unsupported",
    "overloaded",
    "device_unavailable",
    "internal_error",
    "model_not_found",
    "model_ambiguous",
    "thinking_level_unsupported",
    "loop_detected",
    "pair_loop_guard",
    "chain_count_limit",
    "device_offline",
    "relay_requires_paid_plan",
    "alias_taken",
    "gateway_schema_too_new",
    "not_creator",
    "metadata_too_large",
    "not_applied",
];

/// A thread operation error code: a `ThreadErrorCode` that is not wire-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ThreadOperationErrorCode(String);

impl ThreadOperationErrorCode {
    pub fn parse(value: &str) -> Option<Self> {
        THREAD_OPERATION_ERROR_CODES
            .contains(&value)
            .then(|| Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ThreadOperationErrorCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

pub fn is_thread_operation_error_code(value: &str) -> bool {
    THREAD_OPERATION_ERROR_CODES.contains(&value)
}

impl From<ThreadOperationErrorCode> for ThreadErrorCode {
    fn from(code: ThreadOperationErrorCode) -> Self {
        ThreadErrorCode::parse(code.as_str())
            .unwrap_or_else(|| panic!("operation code is not a wire code: {}", code.as_str()))
    }
}

/// Builds a failure for a code an operation may emit (never wire-only); panics on unknown or wire-only codes.
pub fn thread_operation_failure(
    code: &str,
    message: impl Into<String>,
    next_action: impl Into<String>,
    details: Option<Value>,
) -> ThreadToolFailure {
    let parsed = ThreadOperationErrorCode::parse(code)
        .unwrap_or_else(|| panic!("not a thread operation error code: {code}"));
    ThreadToolFailure {
        code: parsed.into(),
        message: message.into(),
        next_action: next_action.into(),
        details,
        uncertain: None,
        template: None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::errors::THREAD_ERROR_CODES;
    use super::*;

    #[test]
    fn operation_codes_are_the_wire_codes_without_the_wire_only_ones() {
        let expected: Vec<&str> = THREAD_ERROR_CODES
            .iter()
            .copied()
            .filter(|code| !THREAD_WIRE_ONLY_CODES.contains(code))
            .collect();
        assert_eq!(expected, THREAD_OPERATION_ERROR_CODES);
        for code in THREAD_WIRE_ONLY_CODES {
            assert!(THREAD_ERROR_CODES.contains(&code));
            assert!(!is_thread_operation_error_code(code));
            assert!(ThreadOperationErrorCode::parse(code).is_none());
        }
    }

    #[test]
    fn thread_operation_failure_allows_operation_codes_and_rejects_wire_only_codes() {
        let retired = thread_operation_failure(
            "target_retired",
            "Session retired.",
            "Send to successor.",
            None,
        );
        assert_eq!(retired.code.as_str(), "target_retired");

        for wire_only in THREAD_WIRE_ONLY_CODES {
            let rejected =
                std::panic::catch_unwind(|| thread_operation_failure(wire_only, "m", "n", None));
            assert!(rejected.is_err(), "{wire_only} must be refused");
        }
    }
}
