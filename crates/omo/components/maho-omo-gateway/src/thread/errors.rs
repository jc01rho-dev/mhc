//! Thread tool failure taxonomy.
//!
//! Upstream counterpart: `thread/errors.ts`. Every thread tool returns failures as data
//! (`kind: "error"`), never as an exception, and every failure names the next action so the caller
//! can recover in one step.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `THREAD_ERROR_CODES`, in upstream order.
pub const THREAD_ERROR_CODES: &[&str] = &[
    "invalid_arguments",
    "caller_context_missing",
    "not_found",
    "reply_target_mismatch",
    "ambiguous_target",
    "scope_denied",
    "name_conflict",
    "not_resumable",
    "orphaned",
    "foreign_live_owner",
    "no_active_turn",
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
    "approval_unavailable",
    "approval_route_locked",
    "partial_commit",
    "unsupported",
    "overloaded",
    "transport_closed",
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ThreadErrorCode(String);

impl ThreadErrorCode {
    pub fn parse(value: &str) -> Option<Self> {
        THREAD_ERROR_CODES
            .contains(&value)
            .then(|| Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ThreadErrorCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

pub fn is_thread_error_code(value: &str) -> bool {
    THREAD_ERROR_CODES.contains(&value)
}

/// The data-shaped failure every thread tool returns on the error branch of its result union.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadToolFailure {
    pub code: ThreadErrorCode,
    pub message: String,
    pub next_action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// True when the call left this device and its effect could not be read back (#14939); absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertain: Option<bool>,
}

/// Builds a failure for a known code; an unknown code panics exactly as upstream throws.
pub fn thread_tool_failure(
    code: &str,
    message: impl Into<String>,
    next_action: impl Into<String>,
    details: Option<Value>,
) -> ThreadToolFailure {
    let parsed =
        ThreadErrorCode::parse(code).unwrap_or_else(|| panic!("unknown thread error code: {code}"));
    ThreadToolFailure {
        code: parsed,
        message: message.into(),
        next_action: next_action.into(),
        details,
        uncertain: None,
    }
}

/// The one command that updates any omo build: a release updates itself, a source build answers with its own rebuild
/// command (omo-native `compile-entry.ts`).
pub const UPDATE_COMMAND: &str = "omo update";

/// The gateway store refuses to open because a newer omo build on this machine already migrated it past the schema this
/// build knows (`GatewaySchemaVersionError`). The refusal stands, since reading a newer schema could corrupt it; this is
/// the one failure that names both versions and the remedy (`gatewaySchemaRefusal`).
pub fn gateway_schema_refusal(found: i64, supported: i64) -> ThreadToolFailure {
    thread_tool_failure(
        "gateway_schema_too_new",
        format!(
            "This omo build reads gateway schema {supported}, but this machine's gateway store is at schema {found}: a newer omo build already upgraded it. Nothing was sent or changed."
        ),
        format!("Update omo with `{UPDATE_COMMAND}`, restart this session, then retry."),
        Some(serde_json::json!({
            "gateway_schema": found,
            "binary_schema": supported,
            "update_command": UPDATE_COMMAND,
        })),
    )
}

/// Host admission's refusal of a draining or unserved host, as the wire names it (senpi-task `host-refusal.ts`
/// `RPC_HOST_UNAVAILABLE`). The thread tools' public name for it is `device_unavailable`; this code is never a thread
/// tool code (#16510).
pub const RPC_HOST_UNAVAILABLE: &str = "host_unavailable";

/// The host's admission refused the handshake as `host_unavailable` (a draining or unserved host): the wire code of
/// what the thread tools name `device_unavailable` (#16510, `hostUnavailableRefusal`). A transport failure reaches the
/// tools as text, so the refusal is read by its code at the start: answers what the refusal says after its code (the
/// endpoint and why), the whole text when it is the bare code, or none for any other failure.
pub fn host_unavailable_refusal(error: &str) -> Option<&str> {
    if error == RPC_HOST_UNAVAILABLE {
        return Some(error);
    }
    error
        .strip_prefix(RPC_HOST_UNAVAILABLE)
        .and_then(|rest| rest.strip_prefix(':'))
}

/// The pair loop guard (`store_ops.rs` `take_pair_token`): one sender spent its burst to one target within the
/// bucket's refill window, which only a send loop between two sessions does. The message names both ends and the
/// burst; the next action names when the next send to that target is accepted.
pub fn pair_loop_guard_message(sender: &str, target: &str, burst: i64, window_ms: i64) -> String {
    format!(
        "{burst} sends from {sender} to {target} within {} s; this one was not delivered.",
        window_ms as f64 / 1000.0
    )
}

pub fn pair_loop_guard_next_action(retry_after_ms: i64) -> String {
    format!(
        "This looks like a send loop between these two sessions; the next send to this target is accepted after {} s.",
        (retry_after_ms as f64 / 1000.0).ceil() as i64
    )
}

/// A details object built from one key, as most call sites need.
pub fn details_of(entries: impl IntoIterator<Item = (&'static str, Value)>) -> Option<Value> {
    let mut map = Map::new();
    for (key, value) in entries {
        map.insert(key.to_owned(), value);
    }
    (!map.is_empty()).then_some(Value::Object(map))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_round_trips_and_unknown_codes_are_refused() {
        for code in THREAD_ERROR_CODES {
            assert_eq!(
                ThreadErrorCode::parse(code).map(|parsed| parsed.to_string()),
                Some((*code).to_owned())
            );
        }
        assert!(ThreadErrorCode::parse("nope").is_none());
    }

    #[test]
    fn device_unavailable_replaces_the_retired_host_code() {
        // Upstream code-yeongyu/oh-my-openagent#16510: the device-facing code is
        // `device_unavailable` with no compatibility alias; the retired name parses
        // as unknown and is not declared.
        assert!(THREAD_ERROR_CODES.contains(&"device_unavailable"));
        assert!(!THREAD_ERROR_CODES.contains(&"host_unavailable"));
        assert!(ThreadErrorCode::parse("device_unavailable").is_some());
        assert!(ThreadErrorCode::parse("host_unavailable").is_none());
    }

    #[test]
    fn the_hosts_wire_host_unavailable_refusal_is_read_by_its_code() {
        // #16510: the handshake refusal names the endpoint and why after its code; any other failure is not one.
        assert_eq!(
            host_unavailable_refusal("host_unavailable:/run/h.sock: draining"),
            Some("/run/h.sock: draining")
        );
        assert_eq!(
            host_unavailable_refusal("host_unavailable"),
            Some("host_unavailable")
        );
        assert_eq!(
            host_unavailable_refusal("device_unavailable:/run/h.sock"),
            None
        );
        assert_eq!(host_unavailable_refusal("host_unavailable_soon"), None);
        assert_eq!(
            host_unavailable_refusal("thread RPC request timed out"),
            None
        );
    }

    #[test]
    fn failure_carries_details_only_when_given() {
        let plain = thread_tool_failure("not_found", "gone", "call thread_list", None);
        assert!(plain.details.is_none());
        let detailed = thread_tool_failure(
            "ambiguous_target",
            "two",
            "pick one",
            details_of([("candidates", Value::Array(vec![]))]),
        );
        assert_eq!(
            detailed.details.unwrap()["candidates"],
            Value::Array(vec![])
        );
    }
}
