//! Thread tool failure taxonomy.
//!
//! Upstream counterpart: `thread/errors.ts`. Every thread tool returns failures as data
//! (`kind: "error"`), never as an exception, and every failure names the next action so the caller
//! can recover in one step.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Wire vocabulary for receiving and replaying failures. Use `ThreadOperationErrorCode` /
/// `THREAD_OPERATION_ERROR_CODES` for new refusals.
///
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
    "target_retired",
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadToolFailure {
    pub code: ThreadErrorCode,
    pub message: String,
    pub next_action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// True when the call left this device and its effect could not be read back (#14939); absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertain: Option<bool>,
    /// Template id and slots when `control::refusal_texts::refusal` rendered this failure (#14951); invisible to serde
    /// and equality, carried out of band like upstream's WeakMap until `finish_in` hands it to `ToolReceipts`.
    #[serde(skip)]
    pub(crate) template: Option<(String, std::collections::BTreeMap<String, String>)>,
}

impl PartialEq for ThreadToolFailure {
    fn eq(&self, other: &Self) -> bool {
        self.code == other.code
            && self.message == other.message
            && self.next_action == other.next_action
            && self.details == other.details
            && self.uncertain == other.uncertain
    }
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
        template: None,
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

/// What a logger port did with an unexpected failure's details (upstream `omo-sdk/unexpected-port.ts`): wrote them to a
/// local file it names, kept a file it could not write, or names nothing (a log line, or no port at all).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnexpectedLogged {
    Nothing,
    Unwritten,
    Written(String),
}

/// Where a surface records an unexpected failure (security ruling B8, #14951): the engine's local log, the SDK's own port.
/// The only place the failure's text may go; never into an answer.
pub type UnexpectedPort = Arc<dyn Fn(&str) -> UnexpectedLogged + Send + Sync>;

/// The one fixed text every thread surface answers for an unexpected failure (security ruling B8).
pub const UNEXPECTED_FAILURE_MESSAGE: &str = "The thread operation failed unexpectedly.";

pub const UNEXPECTED_LOG_UNWRITTEN: &str = " Its details could not be written to the local log.";

pub fn unexpected_log_named(path: &str) -> String {
    format!(" The details are in {path}.")
}

/// Hands a failure to the logger port, isolated from the outcome: a port that panics changes no answer.
pub fn report_unexpected(port: Option<&UnexpectedPort>, error: &str) -> UnexpectedLogged {
    let Some(port) = port else {
        return UnexpectedLogged::Nothing;
    };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| port(error))) {
        Ok(UnexpectedLogged::Written(path)) if path.is_empty() => UnexpectedLogged::Nothing,
        Ok(logged) => logged,
        // The port's own failure is dropped on purpose: reporting it would need the very sink that just failed.
        Err(_) => UnexpectedLogged::Nothing,
    }
}

pub fn with_unexpected_log(message: &str, logged: &UnexpectedLogged) -> String {
    match logged {
        UnexpectedLogged::Nothing => message.to_owned(),
        UnexpectedLogged::Unwritten => format!("{message}{UNEXPECTED_LOG_UNWRITTEN}"),
        UnexpectedLogged::Written(path) => format!("{message}{}", unexpected_log_named(path)),
    }
}

/// The fixed answer text of an unexpected failure; `error` reaches the port alone.
pub fn unexpected_message(port: Option<&UnexpectedPort>, error: &str) -> String {
    with_unexpected_log(UNEXPECTED_FAILURE_MESSAGE, &report_unexpected(port, error))
}

/// The fixed sentence of an rpc host dial refused for its identity or its key record (senpi-task `socket-auth.ts`
/// `RpcIdentityError`), one per code. Never the endpoint or a key record's path (B8).
const IDENTITY_TEXT: [(&str, &str); 4] = [
    (
        "host_identity_unproven",
        "no usable key record names this endpoint; set SENPI_RPC_KEY_ROOT to the host's agent dir",
    ),
    (
        "auth_required",
        "the host requires authentication and no usable key record was found; set SENPI_RPC_KEY_ROOT to the host's agent dir",
    ),
    ("auth_failed", "the host refused this device's key record"),
    (
        "unsafe_key_record",
        "a key record for this endpoint is not safe to use (owner or mode); fix its owner and mode",
    ),
];

/// `<code>: <fixed sentence>` for a failure the rpc host client raised for its identity: the thread surface carries it
/// as `<code>:<endpoint>[: <detail>]` (`maho-omo-remote` `open_failure`), of which only the code is kept.
pub fn identity_refusal_text(message: &str) -> Option<String> {
    let code = message.split_once(':').map_or(message, |(code, _)| code);
    IDENTITY_TEXT
        .iter()
        .find(|(known, _)| *known == code)
        .map(|(code, fixed)| format!("{code}: {fixed}"))
}

/// How a surface words the refusals a thrown failure maps to; the codes, fields and fixed text are the mapping's own.
pub struct ThrownWording {
    pub host_unavailable: &'static str,
    pub unsupported: fn(&str) -> String,
    pub unsupported_next: &'static str,
    pub unexpected_next: &'static str,
}

/// The ONE mapping of a thrown failure on every thread surface (B8, #14951; upstream `sdk-core/failures.ts` `thrown`).
/// A known typed refusal keeps its approved fields: a host the surface names unavailable, a command an endpoint does not
/// take, an rpc host refused for its identity (its code and one fixed sentence, never a path). Anything else answers the
/// fixed failure, and its text reaches only `port`.
pub fn thrown_failure(
    message: &str,
    port: Option<&UnexpectedPort>,
    wording: &ThrownWording,
) -> ThreadToolFailure {
    if let Some(socket) = message.strip_prefix("device_unavailable:") {
        return thread_tool_failure(
            "device_unavailable",
            format!("The thread host is unavailable at {socket}."),
            wording.host_unavailable,
            None,
        );
    }
    if let Some(refused) = host_unavailable_refusal(message) {
        return thread_tool_failure(
            "device_unavailable",
            format!("The thread host is unavailable: {refused}."),
            wording.host_unavailable,
            None,
        );
    }
    if let Some(command) = message.strip_prefix("unsupported:") {
        return thread_tool_failure(
            "unsupported",
            (wording.unsupported)(command),
            wording.unsupported_next,
            Some(json!({ "command": command })),
        );
    }
    if let Some(identity) = identity_refusal_text(message) {
        return thread_tool_failure(
            "internal_error",
            format!("Thread operation failed: {identity}"),
            wording.unexpected_next,
            None,
        );
    }
    thread_tool_failure(
        "internal_error",
        unexpected_message(port, message),
        wording.unexpected_next,
        None,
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

    fn no_command(command: &str) -> String {
        format!("no {command}")
    }

    const WORDING: ThrownWording = ThrownWording {
        host_unavailable: "retry",
        unsupported: no_command,
        unsupported_next: "read",
        unexpected_next: "list",
    };

    fn capturing() -> (Arc<std::sync::Mutex<Vec<String>>>, UnexpectedPort) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let port: UnexpectedPort = Arc::new(move |error: &str| {
            sink.lock().expect("lock").push(error.to_owned());
            UnexpectedLogged::Nothing
        });
        (seen, port)
    }

    #[test]
    fn an_unexpected_failure_answers_fixed_text_and_its_value_reaches_only_the_port() {
        let (seen, port) = capturing();
        let failure = thrown_failure("boom at /secret/agent/dir", Some(&port), &WORDING);
        assert_eq!(failure.code.as_str(), "internal_error");
        assert_eq!(failure.message, UNEXPECTED_FAILURE_MESSAGE);
        assert_eq!(failure.next_action, "list");
        assert!(
            !serde_json::to_string(&failure)
                .expect("json")
                .contains("/secret")
        );
        assert_eq!(
            *seen.lock().expect("lock"),
            vec!["boom at /secret/agent/dir".to_owned()]
        );
    }

    #[test]
    fn the_fixed_text_names_the_file_a_port_wrote_or_that_it_could_not() {
        let written: UnexpectedPort = Arc::new(|_: &str| {
            UnexpectedLogged::Written("/home/u/.omo/logs/thread-unexpected.log".into())
        });
        assert_eq!(
            unexpected_message(Some(&written), "x"),
            "The thread operation failed unexpectedly. The details are in /home/u/.omo/logs/thread-unexpected.log."
        );
        let unwritten: UnexpectedPort = Arc::new(|_: &str| UnexpectedLogged::Unwritten);
        assert_eq!(
            unexpected_message(Some(&unwritten), "x"),
            "The thread operation failed unexpectedly. Its details could not be written to the local log."
        );
        let panicking: UnexpectedPort =
            Arc::new(|_: &str| -> UnexpectedLogged { panic!("sink down") });
        assert_eq!(
            unexpected_message(Some(&panicking), "x"),
            UNEXPECTED_FAILURE_MESSAGE
        );
        assert_eq!(unexpected_message(None, "x"), UNEXPECTED_FAILURE_MESSAGE);
    }

    #[test]
    fn every_identity_code_answers_its_fixed_sentence_with_no_endpoint_or_key_record_path() {
        let (seen, port) = capturing();
        for (code, fixed) in IDENTITY_TEXT {
            let failure = thrown_failure(
                &format!("{code}:/run/u/rpc.sock: no key record /home/u/.omo/rpc/keys/abc"),
                Some(&port),
                &WORDING,
            );
            assert_eq!(failure.code.as_str(), "internal_error");
            assert_eq!(
                failure.message,
                format!("Thread operation failed: {code}: {fixed}")
            );
            let text = serde_json::to_string(&failure).expect("json");
            assert!(
                !text.contains("rpc.sock") && !text.contains("rpc/keys"),
                "{text}"
            );
        }
        assert!(seen.lock().expect("lock").is_empty());
    }

    #[test]
    fn known_prefixes_keep_their_typed_refusals() {
        let unavailable = thrown_failure("device_unavailable:/run/rpc.sock", None, &WORDING);
        assert_eq!(unavailable.code.as_str(), "device_unavailable");
        let unsupported = thrown_failure("unsupported:interrupt", None, &WORDING);
        assert_eq!(unsupported.code.as_str(), "unsupported");
        assert_eq!(unsupported.details, Some(json!({ "command": "interrupt" })));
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
    fn a_wire_host_unavailable_refusal_translates_to_device_unavailable_without_logging() {
        let (seen, port) = capturing();
        let failure = thrown_failure(
            "host_unavailable:/run/h.sock: draining",
            Some(&port),
            &WORDING,
        );
        assert_eq!(failure.code.as_str(), "device_unavailable");
        assert_eq!(
            failure.message,
            "The thread host is unavailable: /run/h.sock: draining."
        );
        assert_eq!(failure.next_action, "retry");
        let bare = thrown_failure("host_unavailable", Some(&port), &WORDING);
        assert_eq!(bare.code.as_str(), "device_unavailable");
        assert_eq!(
            bare.message,
            "The thread host is unavailable: host_unavailable."
        );
        assert!(seen.lock().expect("lock").is_empty());
    }

    #[test]
    fn transport_closed_stays_a_wire_code() {
        // A dropped device connection carries `transport_closed` on the wire; a thread operation
        // reports `device_unavailable` before dispatch or an uncertain outcome after it.
        use super::super::operation_errors::{
            THREAD_OPERATION_ERROR_CODES, ThreadOperationErrorCode, is_thread_operation_error_code,
        };

        assert!(THREAD_ERROR_CODES.contains(&"transport_closed"));
        assert_eq!(
            ThreadErrorCode::parse("transport_closed").map(|parsed| parsed.to_string()),
            Some("transport_closed".to_owned())
        );
        assert!(!is_thread_operation_error_code("transport_closed"));
        assert!(ThreadOperationErrorCode::parse("transport_closed").is_none());
        assert!(!THREAD_OPERATION_ERROR_CODES.contains(&"transport_closed"));
    }

    #[test]
    fn operation_codes_preserve_wire_order() {
        use super::super::operation_errors::THREAD_OPERATION_ERROR_CODES;

        let positions: Vec<usize> = THREAD_OPERATION_ERROR_CODES
            .iter()
            .map(|code| {
                THREAD_ERROR_CODES
                    .iter()
                    .position(|wire| wire == code)
                    .unwrap_or_else(|| panic!("operation code not in the wire list: {code}"))
            })
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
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
