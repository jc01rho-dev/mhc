//! Cross-device command state, probe decision and refusal mapping (`thread/remote/outcome.ts`,
//! `relay-transport.ts`; omo #14320, #14333, #14358, #14428, senpi#7014).

use device_service_core::local_api::CommandOutcome;
use serde_json::{Map, Value, json};

use super::ports::{RemoteCommandOutcome, escape_for_display};
use super::remote_ops::not_signed_in_failure;
use super::{RemoteAddress, remote_failure};
use crate::thread::adapter::RuntimePhase;
use crate::thread::decision::{DeliveryDecision, Expect, TargetState, decide_delivery};
use crate::thread::errors::{
    ThreadToolFailure, pair_loop_guard_message, pair_loop_guard_next_action, thread_tool_failure,
};
use crate::thread::remote::agentd::AGENTD_REFUSAL;
use crate::thread::types::GatewayDeliveryMode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEngineState {
    pub phase: RuntimePhase,
    pub turn_epoch: Option<i64>,
    pub pending: Option<i64>,
    pub parked_on_approval: bool,
    pub held: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedRemoteSend {
    pub method: &'static str,
    pub planned_lane: &'static str,
    pub expected_turn_id: Option<i64>,
}

fn non_empty_array(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
}

fn parse_turn_epoch(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text))
            if !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()) =>
        {
            text.parse::<i64>().ok()
        }
        _ => None,
    }
}

pub fn engine_state_of(reply: &Value) -> RemoteEngineState {
    let body = reply
        .get("state")
        .filter(|state| state.is_object())
        .unwrap_or(reply);
    let parked_on_approval = non_empty_array(body.get("pendingQuestions"))
        || non_empty_array(body.get("pendingDialogs"));
    let compacting = body.get("isCompacting").and_then(Value::as_bool) == Some(true);
    let streaming = body.get("isStreaming").and_then(Value::as_bool) == Some(true);
    let phase = if parked_on_approval {
        RuntimePhase::WaitingQuestion
    } else if compacting {
        RuntimePhase::Compacting
    } else if streaming {
        RuntimePhase::MidTurn
    } else {
        RuntimePhase::Idle
    };
    let turn_epoch = parse_turn_epoch(body.get("currentTurnId"));
    let pending = body
        .get("pendingMessageCount")
        .and_then(Value::as_i64)
        .filter(|count| *count >= 1);
    let held = body.get("held").and_then(Value::as_bool) == Some(true);
    RemoteEngineState {
        phase,
        turn_epoch,
        pending,
        parked_on_approval,
        held,
    }
}

pub fn plan_delivery(
    state: &RemoteEngineState,
    mode: GatewayDeliveryMode,
    expected_turn_id: Option<i64>,
    device: &str,
    session: &str,
) -> Result<PlannedRemoteSend, Value> {
    match decide_delivery(
        TargetState::Phase(state.phase),
        mode,
        expected_turn_id,
        state.turn_epoch,
    ) {
        DeliveryDecision::Admit {
            deliver_as: GatewayDeliveryMode::Steer,
            expected_turn_id,
            ..
        } => Ok(PlannedRemoteSend {
            method: "steer",
            planned_lane: "steer",
            expected_turn_id,
        }),
        DeliveryDecision::Admit {
            expect: Expect::Started,
            ..
        } if !state.held => Ok(PlannedRemoteSend {
            method: "prompt",
            planned_lane: "start",
            expected_turn_id: None,
        }),
        DeliveryDecision::Admit { .. } => Ok(PlannedRemoteSend {
            method: "follow_up",
            planned_lane: "follow_up",
            expected_turn_id: None,
        }),
        DeliveryDecision::Refuse { reason } => {
            let mut details = Map::new();
            details.insert("device".into(), Value::String(device.to_owned()));
            if let Some(epoch) = state.turn_epoch {
                details.insert("current_turn_id".into(), Value::String(epoch.to_string()));
            }
            let (code, message, next) = match reason.as_str() {
                "not_steerable" => (
                    "not_steerable",
                    format!("{session} on device {device} has no running turn to steer."),
                    "Send with delivery auto or follow_up; a steer needs a running turn.",
                ),
                _ => (
                    "turn_conflict",
                    format!(
                        "Turn {} is no longer the running turn of {session} on device {device}.",
                        expected_turn_id.map_or_else(|| "?".to_owned(), |id| id.to_string())
                    ),
                    "Read the target again and retry with its current turn id, or send with delivery auto.",
                ),
            };
            Err(remote_failure(
                code,
                message,
                next,
                Some(Value::Object(details)),
            ))
        }
        DeliveryDecision::QueuedOffline => Ok(PlannedRemoteSend {
            method: "follow_up",
            planned_lane: "follow_up",
            expected_turn_id: None,
        }),
    }
}

pub fn steer_conflict(outcome: &CommandOutcome) -> Option<(&'static str, Option<String>)> {
    if outcome.state == "engine_applied" {
        let receipt = outcome.receipt.as_ref()?;
        let kind = receipt
            .get("kind")
            .or_else(|| receipt.get("disposition"))
            .and_then(Value::as_str);
        if kind == Some("turn_conflict") {
            let turn_id = receipt
                .get("turnId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            return Some(("turn_conflict", turn_id));
        }
        return None;
    }
    if outcome.state == "engine_refused" {
        return match outcome.reason.as_deref() {
            Some("turn_conflict") => Some(("turn_conflict", None)),
            Some("not_steerable") => Some(("not_steerable", None)),
            _ => None,
        };
    }
    None
}

const UNANSWERED_REMOTE_REASONS: &[&str] = &[
    "closed",
    "protocol_violation",
    "internal",
    "read_failed",
    "request_timeout",
    "handshake_timeout",
    "attach_failed",
    "reply_lost",
    "delivered_unconfirmed",
    "host_not_answering",
    "peer_not_found",
    "engine_stale",
    "request_gone",
    "no_receipt",
    "engine_restarted",
    "recipient_revoked",
    "transport_expired",
    "unconfirmed",
    "lease_expired",
    "cancelled",
    "hand_restarted",
    "result_expired",
    "result_undecodable",
];

// The causes an `engine_capability_missing` refusal can name that pass on their own: an attach the device no longer
// counts (after this device re-attached once), or no omo engine came up there. No cause is an engine that never takes it.
const ENGINE_NOT_READY: [&str; 2] = ["attach_required", "daemon_unavailable"];

fn not_ready_cause<'a>(reason: &str, detail: Option<&'a str>) -> Option<&'a str> {
    detail.filter(|cause| reason == "engine_capability_missing" && ENGINE_NOT_READY.contains(cause))
}

/// The transient cause an `engine_capability_missing` refusal names, if it names one (#14358).
pub fn engine_not_ready(outcome: &RemoteCommandOutcome) -> Option<&str> {
    match outcome {
        RemoteCommandOutcome::Refused { reason, detail } => {
            not_ready_cause(reason, detail.as_deref())
        }
        _ => None,
    }
}

/// The other device lists the session on a route that takes no delegated connections and holds no attach of this
/// device to it: nothing ran, and the command runs once this device attaches again (#14358).
pub fn attach_required(outcome: &RemoteCommandOutcome) -> bool {
    engine_not_ready(outcome) == Some("attach_required")
}

/// [`engine_not_ready`] for a local API command outcome, whose cause is the refusal receipt's `reason`.
pub fn command_not_ready(outcome: &CommandOutcome) -> Option<&str> {
    if outcome.state != "engine_refused" {
        return None;
    }
    not_ready_cause(
        outcome.reason.as_deref().unwrap_or_default(),
        outcome
            .receipt
            .as_ref()
            .and_then(|receipt| receipt.get("reason"))
            .and_then(Value::as_str),
    )
}

/// Whether a device's engine named a refusal reason it does not know at all (an older build, #14181).
const ENGINE_LACKS_RECORD: [&str; 6] = [
    "method_unclassified",
    "delegation_unclassified",
    "unknown_command",
    "engine_capability_missing",
    "unsupported_command",
    "method_unknown",
];

/// Whether a refusal reason names an engine that lacks the record it was asked for (#14181).
pub fn engine_lacks_record(reason: &str) -> bool {
    ENGINE_LACKS_RECORD.contains(&reason) || reason.starts_with("Unknown command")
}

/// The refusals an omo update can change; every other reason the device sent is answered as its own refusal.
const SERVICE_LACKS_LOCATE: [&str; 4] = [
    "unsupported",
    "unknown_type",
    "unknown_method",
    "not_supported",
];

/// Whether a locate refusal names a device service that lacks `session.locate` (an older build, #14181).
pub fn service_lacks_locate(reason: &str) -> bool {
    SERVICE_LACKS_LOCATE.contains(&reason) || engine_lacks_record(reason)
}

fn not_ready_failure(device: &str, cause: &str) -> ThreadToolFailure {
    thread_tool_failure(
        "device_unavailable",
        format!("Device {device} did not take the command now ({cause}); nothing ran there."),
        if cause == "daemon_unavailable" {
            "Start omo on that device, then retry."
        } else {
            "Retry in a few seconds."
        },
        Some(json!({
            "device": device,
            "reason": "engine_capability_missing",
            "cause": cause,
        })),
    )
}

fn chain_count_limit_failure(device: &str) -> Box<ThreadToolFailure> {
    Box::new(thread_tool_failure(
        "chain_count_limit",
        format!(
            "Device {device} refused this thread call: the chain has made more hops than its user's thread chain limit (threads.chainCountLimit on device {device})."
        ),
        format!(
            "Do not retry or extend this chain; finish with what you have. Only the user of device {device} can allow more hops, by raising or unsetting threads.chainCountLimit there."
        ),
        Some(json!({
            "device": device,
            "reason": "chain_count_limit",
            "setting": "threads.chainCountLimit",
        })),
    ))
}

/// A refused record sent to another device's engine endpoint (`endpointCommand`: an open, a `find_session`).
/// A `route_unlisted` there names the endpoint, not a session: the engine went away before the record reached it (omo#14233).
pub fn endpoint_outcome_failure(
    outcome: &RemoteCommandOutcome,
    device: &str,
) -> Box<ThreadToolFailure> {
    if matches!(outcome, RemoteCommandOutcome::Refused { reason, .. } if reason == "route_unlisted")
    {
        return Box::new(thread_tool_failure(
            "device_unavailable",
            format!(
                "Device {device} no longer lists the engine it named (route_unlisted); nothing was sent there."
            ),
            "Retry; if it repeats, restart omo on that device.",
            Some(json!({ "device": device, "reason": "route_unlisted" })),
        ));
    }
    relay_outcome_failure(outcome, device)
}

/// The reason a device service names beside a grant refusal while it installs or still verifies its own update:
/// it takes no new command until the update settles, then serves again with no grant changed. The device answered
/// and nothing was dispatched there, so it is a wait with a delay like a busy device's (#14938), never a grant to
/// audit.
pub const DEVICE_UPDATING: &str = "draining";

const BUSY_DEVICE_NEXT_ACTION: &str = "Retry after details.retry_after_ms under the same idempotency_key, or give up on that device for now: nothing was sent, so a retry delivers once.";

/// The undispatched refusals a send's retry under the same key is a fresh send (#15004): the device service's own
/// refusals of a send before any engine there took it. A busy device answers `overloaded` (#14938).
pub const ROUTE_UNLISTED: &str = "route_unlisted";

/// Whether a send's failure means nothing was dispatched on the other device, so retrying under the same key
/// delivers once instead of replaying the refusal.
pub fn undispatched(failure: &ThreadToolFailure) -> bool {
    matches!(
        failure.code.as_str(),
        "overloaded" | "device_unavailable" | "not_resumable"
    ) && failure
        .details
        .as_ref()
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
        .is_some_and(|reason| {
            reason == ROUTE_UNLISTED || reason == "host_not_answering" || reason == DEVICE_UPDATING
        })
}

// The refusals that mean the other side runs a build without the record (senpi#6240): the device service refuses a record
// the engine's method classes do not name before it leaves the device (`method_unclassified`), senpi's delegated
// connection refuses an unclassified type (`delegation_unclassified`), and an older engine refuses an unknown command.
const ENGINE_LACKS_RECORD: [&str; 6] = [
    "method_unclassified",
    "delegation_unclassified",
    "unknown_command",
    "engine_capability_missing",
    "unsupported_command",
    "method_unknown",
];

/// Whether `reason` says the other device's engine has no such record, as an older build answers (`engineLacksRecord`).
pub fn engine_lacks_record(reason: &str) -> bool {
    ENGINE_LACKS_RECORD.contains(&reason) || reason.starts_with("Unknown command")
}

// #15887: the device service's own answers for a record or a type it does not take. With the reasons above, the only
// refusals an omo update can change; every other reason the device sent is answered as its own refusal.
const SERVICE_LACKS_RECORD: [&str; 2] = ["unsupported", "unknown_type"];

// #15887: the engine's typed refusals of a prompt whose session's provider cannot authenticate on that device (a missing
// key or an expired login it could not refresh, as senpi-task's start-failure-cause reads them). Nothing ran there.
const NO_CREDENTIALS: [&str; 2] = [
    "provider_credentials_missing",
    "provider_credentials_expired",
];

/// Whether `reason` is the engine's refusal of a prompt whose session has no model credential on that device (#15887).
pub fn no_credentials(reason: &str) -> bool {
    NO_CREDENTIALS.contains(&reason)
}

/// `relay.engine_no_credentials` (#15887): nothing ran there; the remedy is a provider sign-in on that device.
pub fn engine_no_credentials_failure(device: &str, reason: &str) -> ThreadToolFailure {
    thread_tool_failure(
        "prompt_not_started",
        format!(
            "Device {device} refused the command ({reason}): the session there has no model credential it can use, so nothing ran."
        ),
        format!(
            "Sign in to a model provider on device {device}, or set that session's model to one whose provider is signed in there, then send again; or address another thread."
        ),
        Some(json!({ "device": device, "reason": reason, "remedy": "provider_sign_in" })),
    )
}

/// An engine refusal of a command no earlier rule named, by what its reason names (#15887): a missing provider
/// credential there (`relay.engine_no_credentials`), an older build there (`relay.engine_outdated`, the only answer that
/// says to update omo), or that device's own refusal (`relay.engine_refused`). `raw_reason` is compared as received;
/// `reason` is its escaped form, the one printed.
fn engine_refusal(device: &str, raw_reason: &str, reason: &str) -> ThreadToolFailure {
    if no_credentials(raw_reason) {
        return engine_no_credentials_failure(device, reason);
    }
    if engine_lacks_record(raw_reason) || SERVICE_LACKS_RECORD.contains(&raw_reason) {
        return thread_tool_failure(
            "unsupported",
            format!("Device {device} refused the command ({reason})."),
            "Update omo on that device, or address a thread on this device.",
            Some(json!({ "device": device, "reason": reason, "remedy": "update_omo" })),
        );
    }
    thread_tool_failure(
        "unsupported",
        format!("Device {device} refused the command ({reason})."),
        format!("Act on that reason on device {device}, or address another thread."),
        Some(json!({ "device": device, "reason": reason })),
    )
}

/// Maps a [`RemoteCommandOutcome`] failure (`Refused` / `Uncertain`) into a [`ThreadToolFailure`], escaping any
/// free-form reason text from the other device (#13304, `thread/remote/outcome.ts` `outcomeFailure`).
pub fn relay_outcome_failure(
    outcome: &RemoteCommandOutcome,
    device: &str,
) -> Box<ThreadToolFailure> {
    let raw_reason = match outcome {
        RemoteCommandOutcome::Refused { reason, .. }
        | RemoteCommandOutcome::Uncertain { reason } => reason.as_str(),
        RemoteCommandOutcome::Ok { .. } => "internal",
    };
    let reason = escape_for_display(raw_reason);
    if matches!(outcome, RemoteCommandOutcome::Uncertain { .. }) {
        if raw_reason == "delivered_unconfirmed" {
            return Box::new(thread_tool_failure(
                "delivered_unconfirmed",
                format!(
                    "The command left this device and the relay accepted it for device {device}, but no answer came back in time (delivered_unconfirmed)."
                ),
                "Do not resend it: it may have run, or may still run. Read the thread to see whether it did.",
                Some(json!({ "device": device, "reason": reason })),
            ));
        }
        return Box::new(thread_tool_failure(
            "idempotency_uncertain",
            format!("The command to device {device} may or may not have run ({reason})."),
            "Read the thread before deciding whether to retry.",
            Some(json!({ "device": device, "reason": reason })),
        ));
    }
    if let Some(not_signed_in) = not_signed_in_failure(raw_reason, device) {
        return not_signed_in;
    }
    if raw_reason == AGENTD_REFUSAL.reason {
        return Box::new(thread_tool_failure(
            "device_unavailable",
            format!(
                "Device {device} is not configured for agentd, so this op cannot be reached; the relay does not serve it."
            ),
            AGENTD_REFUSAL.fix,
            Some(AGENTD_REFUSAL.to_json(device)),
        ));
    }
    if let Some(cause) = engine_not_ready(outcome) {
        return Box::new(not_ready_failure(device, cause));
    }
    if raw_reason == "capability_missing"
        && matches!(outcome, RemoteCommandOutcome::Refused { detail, .. } if detail.as_deref() == Some(DEVICE_UPDATING))
    {
        return Box::new(thread_tool_failure(
            "overloaded",
            format!(
                "Device {device} is updating its device service and takes no new command until the update settles ({DEVICE_UPDATING}). This call changed nothing there."
            ),
            BUSY_DEVICE_NEXT_ACTION,
            Some(json!({
                "device": device,
                "reason": DEVICE_UPDATING,
                "state": "updating",
                "effect": "none",
                "retry_after_ms": 30_000,
            })),
        ));
    }
    match raw_reason {
        "capability_missing" => Box::new(thread_tool_failure(
            "scope_denied",
            format!("Device {device} does not grant this command."),
            "Allow commands from this device on the other device, then retry.",
            Some(json!({ "device": device, "reason": reason })),
        )),
        "host_detached" => Box::new(thread_tool_failure(
            "device_unavailable",
            format!("Device {device} is not attached to the relay."),
            "Retry when that device is signed in and online.",
            Some(json!({ "device": device, "reason": reason })),
        )),
        "no_primary_endpoint" => Box::new(thread_tool_failure(
            "device_unavailable",
            format!(
                "Device {device} does not list its own engine, so nothing was opened (no_primary_endpoint)."
            ),
            "Start or restart omo on that device; if that does not help, update the device service on both devices. Then retry.",
            Some(json!({
                "device": device,
                "reason": "no_primary_endpoint",
                "remedy": "restart_omo_or_update_device_service",
            })),
        )),
        r if UNANSWERED_REMOTE_REASONS.contains(&r) => Box::new(thread_tool_failure(
            "device_unavailable",
            format!("Device {device} did not answer ({reason}); this call changed nothing there."),
            "Retry; nothing needs to be checked first.",
            Some(json!({ "device": device, "reason": reason })),
        )),
        "unknown_session" | "session_not_found" | "route_unlisted" => {
            Box::new(thread_tool_failure(
                "not_resumable",
                format!("The thread is not running on device {device} ({raw_reason})."),
                "Call thread_list (tool.thread_list() in an eval cell) to see the thread's current state, then retry when it runs again.",
                Some(json!({ "device": device, "reason": raw_reason })),
            ))
        }
        "chain_count_limit" => chain_count_limit_failure(device),
        "turn_conflict" => Box::new(thread_tool_failure(
            "turn_conflict",
            format!("Device {device} refused the steer: turn_conflict."),
            "Read the target again and steer with its current turn_id, or send with delivery follow_up.",
            Some(json!({ "device": device, "reason": "turn_conflict" })),
        )),
        "not_steerable" => Box::new(thread_tool_failure(
            "not_steerable",
            format!("Device {device} refused the steer: not_steerable."),
            "Send with delivery auto or follow_up; a steer needs a running turn.",
            Some(json!({ "device": device, "reason": "not_steerable" })),
        )),
        "record_too_large" => Box::new(thread_tool_failure(
            "unsupported",
            format!(
                "The thread on device {device} is too large to send back in one relay record (record_too_large)."
            ),
            "Read it on that device, or ask that thread for a summary with thread_send (tool.thread_send() in an eval cell).",
            Some(json!({ "device": device, "reason": reason })),
        )),
        _ => Box::new(engine_refusal(device, raw_reason, &reason)),
    }
}

pub fn outcome_failure(
    address: &RemoteAddress,
    device: &str,
    outcome: &CommandOutcome,
    expected_turn_id: Option<i64>,
) -> Value {
    if let Some((conflict, current_turn_id)) = steer_conflict(outcome) {
        let mut details = Map::new();
        details.insert("device".into(), Value::String(device.to_owned()));
        if let Some(turn_id) = current_turn_id {
            details.insert("current_turn_id".into(), Value::String(turn_id));
        }
        return if conflict == "turn_conflict" {
            remote_failure(
                "turn_conflict",
                format!(
                    "Turn {} is no longer the running turn of {} on device {device}.",
                    expected_turn_id.map_or_else(|| "?".to_owned(), |id| id.to_string()),
                    address.session
                ),
                "Read the target again and retry with its current turn id, or send with delivery auto.",
                Some(Value::Object(details)),
            )
        } else {
            remote_failure(
                "not_steerable",
                format!(
                    "A steer to {} on device {device} was refused: not_steerable.",
                    address.session
                ),
                "Send with delivery auto or follow_up; a steer needs a running turn.",
                Some(Value::Object(details)),
            )
        };
    }

    if let Some(cause) = command_not_ready(outcome) {
        return json!({ "kind": "error", "error": not_ready_failure(device, cause) });
    }
    let reason = outcome.reason.clone().unwrap_or_default();
    // A device service updating itself refuses with the grant reason naming `draining` beside it: nothing was
    // dispatched, so the retry is a wait, never scope_denied (#15004).
    // The endpoint form names the grant beside the reason in its `detail` too (an engine refusal's receipt
    // reason is the detail the relay leg read, `command_outcome`): either field naming `draining` is the update.
    let draining = outcome.receipt.as_ref().is_some_and(|receipt| {
        receipt.get("detail").and_then(Value::as_str) == Some(DEVICE_UPDATING)
            || receipt.get("reason").and_then(Value::as_str) == Some(DEVICE_UPDATING)
    });
    if outcome.state == "engine_refused" && reason == "capability_missing" && draining {
        return remote_failure(
            "overloaded",
            format!(
                "Device {device} is updating its device service and takes no new command until the update settles ({DEVICE_UPDATING}). This call changed nothing there."
            ),
            BUSY_DEVICE_NEXT_ACTION,
            Some(json!({
                "device": device,
                "reason": DEVICE_UPDATING,
                "state": "updating",
                "effect": "none",
                "retry_after_ms": 30_000,
            })),
        );
    }
    match outcome.state.as_str() {
        "engine_refused" => match reason.as_str() {
            "route_unlisted" => remote_failure(
                "not_resumable",
                format!(
                    "{}/{} is no longer listed on its device",
                    address.device, address.session
                ),
                "Call thread_list for the sessions that device runs now.",
                Some(json!({ "reason": reason })),
            ),
            "peer_unauthorized" => remote_failure(
                "scope_denied",
                format!(
                    "{}/{} refused the message ({reason})",
                    address.device, address.session
                ),
                "Ask the person on that device to turn remote control on (mhc remote control on).",
                Some(json!({ "reason": reason })),
            ),
            "pair_loop_guard" => {
                let data = outcome.receipt.as_ref();
                let burst = data.and_then(|d| d.get("burst")).and_then(Value::as_i64);
                let window_ms = data
                    .and_then(|d| d.get("window_ms"))
                    .and_then(Value::as_i64);
                let retry_after_ms = data
                    .and_then(|d| d.get("retry_after_ms"))
                    .and_then(Value::as_i64);
                let message = match (burst, window_ms) {
                    (Some(burst), Some(window_ms)) => pair_loop_guard_message(
                        "this device",
                        &format!("the session on device {device}"),
                        burst,
                        window_ms,
                    ),
                    _ => format!(
                        "Device {device} held this send back: this device sent that session its whole burst; it was not delivered."
                    ),
                };
                let next_action = match retry_after_ms {
                    Some(retry) => pair_loop_guard_next_action(retry),
                    None => "This looks like a send loop between these two sessions; wait before sending to that session again.".to_owned(),
                };
                let mut details = Map::new();
                details.insert("device".into(), Value::String(device.to_owned()));
                details.insert("guard".into(), Value::String("pair_loop".into()));
                if let Some(burst) = burst {
                    details.insert("burst".into(), json!(burst));
                }
                if let Some(window_ms) = window_ms {
                    details.insert("window_ms".into(), json!(window_ms));
                }
                if let Some(retry) = retry_after_ms {
                    details.insert("retry_after_ms".into(), json!(retry));
                }
                remote_failure(
                    "pair_loop_guard",
                    message,
                    &next_action,
                    Some(Value::Object(details)),
                )
            }
            "chain_count_limit" => remote_failure(
                "chain_count_limit",
                format!("Device {device} stopped the send: the delivery hop limit was reached."),
                "Break the cycle or start a new task instead of forwarding again.",
                Some(json!({ "device": device, "reason": reason })),
            ),
            // #15887: the session there has no model credential: nothing ran, and the remedy is a sign-in there.
            r if no_credentials(r) => json!({
                "kind": "error",
                "error": engine_no_credentials_failure(device, &escape_for_display(r)),
            }),
            "message_too_long" | "record_too_large" => remote_failure(
                "message_too_large",
                format!("The message exceeded device {device}'s limit ({reason})."),
                "Send a shorter message.",
                Some(json!({ "device": device, "reason": reason })),
            ),
            "method_unclassified"
            | "method_local_only"
            | "unsupported"
            | "engine_too_old"
            | "engine_capability_missing"
            | "capability_missing" => remote_failure(
                "unsupported",
                format!("Device {device} cannot take this message ({reason})."),
                "Update omo and mhc on that device, then retry.",
                Some(json!({ "device": device, "reason": reason })),
            ),
            _ => remote_failure(
                "scope_denied",
                format!(
                    "{}/{} refused the message ({reason})",
                    address.device, address.session
                ),
                "Ask the person on that device to turn remote control on (mhc remote control on).",
                Some(json!({ "reason": reason })),
            ),
        },
        "not delivered: never_sent" | "not confirmed" => remote_failure(
            "device_unavailable",
            format!("{} did not answer; nothing was sent", address.device),
            "Start this device's device service (mhc remote daemon) and retry.",
            None,
        ),
        _ => remote_failure(
            "idempotency_uncertain",
            format!(
                "the message to {}/{} may or may not have arrived ({reason})",
                address.device, address.session
            ),
            "Read the session before sending again.",
            Some(json!({ "command_id": outcome.command_id })),
        ),
    }
}

pub fn result_of(
    address: &RemoteAddress,
    device: &str,
    outcome: &CommandOutcome,
    method: &str,
    planned_lane: &str,
    expected_turn_id: Option<i64>,
) -> Value {
    if steer_conflict(outcome).is_some() || outcome.state != "engine_applied" {
        return outcome_failure(address, device, outcome, expected_turn_id);
    }
    let receipt = outcome.receipt.as_ref();
    let kind = receipt
        .and_then(|value| value.get("kind").or_else(|| value.get("disposition")))
        .and_then(Value::as_str)
        .unwrap_or("handled");
    let turn_id = receipt
        .and_then(|value| value.get("turnId"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    match kind {
        "held" => json!({
            "kind": "ok",
            "thread": address.session,
            "device": device,
            "delivery": {
                "kind": "follow_up",
                "queue_position": 1,
                "waiting_on": { "kind": "hold", "device": device },
            },
            "effective_mode": "follow_up",
            "command_id": outcome.command_id,
        }),
        "started" => json!({
            "kind": "ok",
            "thread": address.session,
            "device": device,
            "delivery": { "kind": "new_turn", "turn_id": turn_id },
            "effective_mode": "start",
            "command_id": outcome.command_id,
        }),
        "steered" => json!({
            "kind": "ok",
            "thread": address.session,
            "device": device,
            "delivery": { "kind": "steer", "turn_id": turn_id },
            "effective_mode": "steer",
            "command_id": outcome.command_id,
        }),
        "queued" => json!({
            "kind": "ok",
            "thread": address.session,
            "device": device,
            "delivery": { "kind": "follow_up", "queue_position": 1 },
            "effective_mode": "follow_up",
            "command_id": outcome.command_id,
        }),
        "already_admitted" => json!({
            "kind": "ok",
            "thread": address.session,
            "device": device,
            "delivery": { "kind": "follow_up", "queue_position": 1 },
            "deduplicated": true,
            "effective_mode": "follow_up",
            "command_id": outcome.command_id,
        }),
        "handled" if method == "steer" => json!({
            "kind": "ok",
            "thread": address.session,
            "device": device,
            "delivery": { "kind": "steer", "turn_id": turn_id },
            "effective_mode": "steer",
            "command_id": outcome.command_id,
        }),
        other => json!({
            "kind": "ok",
            "thread": address.session,
            "device": device,
            "delivery": { "kind": other },
            "effective_mode": planned_lane,
            "command_id": outcome.command_id,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr() -> RemoteAddress {
        RemoteAddress {
            device: "b".into(),
            session: "s-1".into(),
        }
    }

    fn applied(receipt: Value) -> CommandOutcome {
        CommandOutcome {
            command_id: "cmd-1".into(),
            state: "engine_applied".into(),
            reason: None,
            retryable: false,
            receipt: Some(receipt),
        }
    }

    fn refused(reason: &str, receipt: Option<Value>) -> CommandOutcome {
        CommandOutcome {
            command_id: "cmd-1".into(),
            state: "engine_refused".into(),
            reason: Some(reason.into()),
            retryable: false,
            receipt,
        }
    }

    #[test]
    fn engine_state_distinguishes_approval_compacting_mid_turn_and_idle() {
        let idle = engine_state_of(&json!({ "state": { "isStreaming": false } }));
        assert_eq!(idle.phase, RuntimePhase::Idle);
        let mid = engine_state_of(&json!({
            "state": { "isStreaming": true, "currentTurnId": "7", "pendingMessageCount": 2 }
        }));
        assert_eq!(mid.phase, RuntimePhase::MidTurn);
        assert_eq!(mid.turn_epoch, Some(7));
        assert_eq!(mid.pending, Some(2));
        let parked = engine_state_of(&json!({
            "state": { "isStreaming": true, "pendingQuestions": [{ "id": "q1" }] }
        }));
        assert_eq!(parked.phase, RuntimePhase::WaitingQuestion);
        let compacting = engine_state_of(&json!({
            "state": { "isStreaming": true, "isCompacting": true }
        }));
        assert_eq!(compacting.phase, RuntimePhase::Compacting);
    }

    #[test]
    fn plan_delivery_picks_steer_start_and_follow_up_across_states() {
        let mid =
            engine_state_of(&json!({ "state": { "isStreaming": true, "currentTurnId": "3" } }));
        let auto_steer = plan_delivery(&mid, GatewayDeliveryMode::Auto, None, "b", "s-1").unwrap();
        assert_eq!(auto_steer.method, "steer");
        assert_eq!(auto_steer.planned_lane, "steer");
        assert_eq!(auto_steer.expected_turn_id, Some(3));

        let idle = engine_state_of(&json!({ "state": { "isStreaming": false } }));
        let auto_start = plan_delivery(&idle, GatewayDeliveryMode::Auto, None, "b", "s-1").unwrap();
        assert_eq!(auto_start.method, "prompt");
        assert_eq!(auto_start.planned_lane, "start");

        let explicit_steer_idle =
            plan_delivery(&idle, GatewayDeliveryMode::Steer, Some(3), "b", "s-1").unwrap_err();
        assert_eq!(explicit_steer_idle["error"]["code"], "not_steerable");

        let waiting = engine_state_of(&json!({
            "state": { "isStreaming": true, "pendingQuestions": [{ "id": "q1" }] }
        }));
        let waiting_plan =
            plan_delivery(&waiting, GatewayDeliveryMode::Auto, None, "b", "s-1").unwrap();
        assert_eq!(waiting_plan.method, "follow_up");
        assert_eq!(waiting_plan.planned_lane, "follow_up");

        let compacting = engine_state_of(&json!({
            "state": { "isStreaming": true, "isCompacting": true }
        }));
        let compacting_steer =
            plan_delivery(&compacting, GatewayDeliveryMode::Steer, Some(3), "b", "s-1")
                .unwrap_err();
        assert_eq!(compacting_steer["error"]["code"], "not_steerable");
    }

    #[test]
    fn result_of_maps_held_started_queued_pair_loop_guard_and_steer_conflicts() {
        let held = result_of(
            &addr(),
            "b",
            &applied(json!({ "kind": "held", "holds": ["session_hold"] })),
            "prompt",
            "start",
            None,
        );
        assert_eq!(held["kind"], "ok");
        assert_eq!(held["effective_mode"], "follow_up");
        assert_eq!(held["delivery"]["kind"], "follow_up");
        assert_eq!(held["delivery"]["waiting_on"]["kind"], "hold");
        assert_eq!(held["delivery"]["waiting_on"]["device"], "b");

        let started = result_of(
            &addr(),
            "b",
            &applied(json!({ "disposition": "started", "turnId": "9" })),
            "prompt",
            "start",
            None,
        );
        assert_eq!(started["effective_mode"], "start");
        assert_eq!(started["delivery"]["kind"], "new_turn");

        let already = result_of(
            &addr(),
            "b",
            &applied(json!({ "kind": "already_admitted" })),
            "follow_up",
            "follow_up",
            None,
        );
        assert_eq!(already["deduplicated"], true);
        assert_eq!(already["effective_mode"], "follow_up");

        let conflict = result_of(
            &addr(),
            "b",
            &applied(json!({ "kind": "turn_conflict", "turnId": "4" })),
            "steer",
            "steer",
            Some(3),
        );
        assert_eq!(conflict["kind"], "error");
        assert_eq!(conflict["error"]["code"], "turn_conflict");
        assert_eq!(conflict["error"]["details"]["current_turn_id"], "4");

        let refused_not_steerable = result_of(
            &addr(),
            "b",
            &refused("not_steerable", None),
            "steer",
            "steer",
            Some(3),
        );
        assert_eq!(refused_not_steerable["error"]["code"], "not_steerable");

        let loop_guard = result_of(
            &addr(),
            "b",
            &refused(
                "pair_loop_guard",
                Some(json!({ "burst": 8, "window_ms": 10_000, "retry_after_ms": 5_000 })),
            ),
            "prompt",
            "start",
            None,
        );
        assert_eq!(loop_guard["error"]["code"], "pair_loop_guard");
        assert_eq!(loop_guard["error"]["details"]["guard"], "pair_loop");
        assert_eq!(loop_guard["error"]["details"]["burst"], 8);

        let unlisted = result_of(
            &addr(),
            "b",
            &refused("route_unlisted", None),
            "prompt",
            "start",
            None,
        );
        assert_eq!(unlisted["error"]["code"], "not_resumable");

        let chain_limit = result_of(
            &addr(),
            "b",
            &refused("chain_count_limit", None),
            "prompt",
            "start",
            None,
        );
        assert_eq!(chain_limit["error"]["code"], "chain_count_limit");

        let too_large = result_of(
            &addr(),
            "b",
            &refused("record_too_large", None),
            "prompt",
            "start",
            None,
        );
        assert_eq!(too_large["error"]["code"], "message_too_large");

        let unauthorized = result_of(
            &addr(),
            "b",
            &refused("peer_unauthorized", None),
            "prompt",
            "start",
            None,
        );
        assert_eq!(unauthorized["error"]["code"], "scope_denied");
    }

    #[test]
    fn relay_outcome_failure_escapes_free_reason_text_and_maps_unanswered_and_gone() {
        let free = RemoteCommandOutcome::Refused {
            reason: "bad\u{202e}line\n\x1b[31m".to_owned(),
            detail: None,
        };
        let mapped = relay_outcome_failure(&free, "b");
        assert_eq!(mapped.code.as_str(), "unsupported");
        assert!(mapped.message.contains("\\u202e"));
        assert!(!mapped.message.contains('\n'));
        assert_eq!(
            mapped.details.as_ref().and_then(|d| d["reason"].as_str()),
            Some("bad\\u202eline\\u000a\\u001b[31m")
        );

        let lost = RemoteCommandOutcome::Uncertain {
            reason: "delivered_unconfirmed".to_owned(),
        };
        assert_eq!(
            relay_outcome_failure(&lost, "b").code.as_str(),
            "delivered_unconfirmed"
        );

        let gone = RemoteCommandOutcome::Refused {
            reason: "route_unlisted".to_owned(),
            detail: None,
        };
        assert_eq!(
            relay_outcome_failure(&gone, "b").code.as_str(),
            "not_resumable"
        );
    }

    fn updating_outcome() -> RemoteCommandOutcome {
        RemoteCommandOutcome::Refused {
            reason: "capability_missing".to_owned(),
            detail: Some(DEVICE_UPDATING.to_owned()),
        }
    }

    #[test]
    fn a_grant_refusal_naming_draining_is_overloaded_never_scope_denied() {
        let failure = relay_outcome_failure(&updating_outcome(), "b");
        assert_eq!(failure.code.as_str(), "overloaded");
        assert_eq!(
            failure.details.clone().expect("details"),
            json!({
                "device": "b",
                "reason": "draining",
                "state": "updating",
                "effect": "none",
                "retry_after_ms": 30_000,
            })
        );
        assert!(undispatched(&failure));
    }

    #[test]
    fn an_endpoint_grant_refusal_naming_draining_in_its_detail_is_overloaded() {
        // The endpoint (CommandOutcome) form of the same refusal: the grant names `draining` beside
        // `capability_missing` in the receipt's `detail` (the relay leg's field), not only its `reason`.
        for receipt in [
            json!({ "detail": "draining" }),
            json!({ "reason": "draining" }),
            // Both fields present: either one naming the update is the update.
            json!({ "detail": "not_carried", "reason": "draining" }),
            json!({ "detail": "draining", "reason": "not_carried" }),
        ] {
            let failure = outcome_failure(
                &addr(),
                "b",
                &refused("capability_missing", Some(receipt)),
                None,
            );
            assert_eq!(failure["error"]["code"], "overloaded", "{failure}");
            assert_eq!(
                failure["error"]["details"],
                json!({
                    "device": "b",
                    "reason": "draining",
                    "state": "updating",
                    "effect": "none",
                    "retry_after_ms": 30_000,
                }),
                "{failure}"
            );
            let mapped: ThreadToolFailure =
                serde_json::from_value(failure["error"].clone()).expect("failure reads");
            assert!(undispatched(&mapped), "{mapped:?}");
        }
        // A grant refusal naming anything else on this leg stays unsupported here (never scope_denied).
        let other = outcome_failure(
            &addr(),
            "b",
            &refused(
                "capability_missing",
                Some(json!({ "detail": "not_carried" })),
            ),
            None,
        );
        assert_eq!(other["error"]["code"], "unsupported", "{other}");
    }

    #[test]
    fn a_real_grant_refusal_stays_scope_denied() {
        for detail in [None, Some("not_carried"), Some("remote_commands_off")] {
            let grant = RemoteCommandOutcome::Refused {
                reason: "capability_missing".to_owned(),
                detail: detail.map(str::to_owned),
            };
            assert_eq!(
                relay_outcome_failure(&grant, "b").code.as_str(),
                "scope_denied"
            );
        }
    }

    fn capability_missing(detail: Option<&str>) -> RemoteCommandOutcome {
        RemoteCommandOutcome::Refused {
            reason: "engine_capability_missing".to_owned(),
            detail: detail.map(str::to_owned),
        }
    }

    // #14358: a cause that passes on its own (an attach the device does not count even after this device re-attached,
    // no omo engine up there) is a retry, never an "update omo" unsupported device.
    #[test]
    fn an_engine_capability_missing_refusal_naming_a_transient_cause_is_device_unavailable() {
        for cause in ["attach_required", "daemon_unavailable"] {
            let failure = relay_outcome_failure(&capability_missing(Some(cause)), "b");
            assert_eq!(failure.code.as_str(), "device_unavailable");
            assert_eq!(
                failure.details,
                Some(
                    json!({ "device": "b", "reason": "engine_capability_missing", "cause": cause })
                )
            );
        }
        assert_eq!(
            relay_outcome_failure(&capability_missing(None), "b")
                .code
                .as_str(),
            "unsupported"
        );
        assert_eq!(
            relay_outcome_failure(&capability_missing(Some("engine_too_old")), "b")
                .code
                .as_str(),
            "unsupported"
        );
        assert!(attach_required(&capability_missing(Some(
            "attach_required"
        ))));
        assert!(!attach_required(&capability_missing(Some(
            "daemon_unavailable"
        ))));
        assert!(!attach_required(&RemoteCommandOutcome::Refused {
            reason: "unsupported".to_owned(),
            detail: Some("attach_required".to_owned()),
        }));
    }

    fn refused_for(reason: &str) -> RemoteCommandOutcome {
        RemoteCommandOutcome::Refused {
            reason: reason.to_owned(),
            detail: None,
        }
    }

    // outcome.test.ts (#15887): only a reason that names an older build there carries the update remedy; any other is
    // that device's refusal.
    #[test]
    fn a_refusal_that_names_an_older_build_is_unsupported_with_the_update_remedy() {
        for reason in ["method_unclassified", "unknown_type", "unsupported"] {
            let failure = relay_outcome_failure(&refused_for(reason), "b");
            assert_eq!(failure.code.as_str(), "unsupported", "{reason}");
            assert_eq!(
                failure.details,
                Some(json!({ "device": "b", "reason": reason, "remedy": "update_omo" })),
                "{reason}"
            );
        }
        let bare = relay_outcome_failure(&capability_missing(None), "b");
        assert_eq!(bare.code.as_str(), "unsupported");
        assert_eq!(
            bare.details.as_ref().and_then(|d| d.get("remedy")),
            Some(&json!("update_omo"))
        );
    }

    #[test]
    fn a_refusal_reason_this_device_does_not_know_names_the_reason_with_no_update_remedy() {
        let failure = relay_outcome_failure(&refused_for("admission_paused"), "b");
        assert_eq!(failure.code.as_str(), "unsupported");
        assert_eq!(
            failure.details,
            Some(json!({ "device": "b", "reason": "admission_paused" }))
        );
    }

    #[test]
    fn engine_lacks_record_reads_the_older_build_reasons() {
        for reason in [
            "method_unclassified",
            "delegation_unclassified",
            "unknown_command",
            "engine_capability_missing",
            "unsupported_command",
            "method_unknown",
            "Unknown command: admit_external_message",
        ] {
            assert!(engine_lacks_record(reason), "{reason}");
        }
        for reason in [
            "unsupported",
            "unknown_type",
            "admission_paused",
            "provider_credentials_missing",
        ] {
            assert!(!engine_lacks_record(reason), "{reason}");
        }
    }

    // refusal-texts.golden.test.ts (#15887): the three answers, byte for byte.
    #[test]
    fn the_engine_refusal_answers_render_their_golden_text() {
        let goldens = [
            (
                "method_unclassified",
                "unsupported",
                "Device dev-b refused the command (method_unclassified).",
                "Update omo on that device, or address a thread on this device.",
            ),
            (
                "provider_credentials_missing",
                "prompt_not_started",
                "Device dev-b refused the command (provider_credentials_missing): the session there has no model credential it can use, so nothing ran.",
                "Sign in to a model provider on device dev-b, or set that session's model to one whose provider is signed in there, then send again; or address another thread.",
            ),
            (
                "x-reason",
                "unsupported",
                "Device dev-b refused the command (x-reason).",
                "Act on that reason on device dev-b, or address another thread.",
            ),
        ];
        for (reason, code, message, next_action) in goldens {
            let failure = relay_outcome_failure(&refused_for(reason), "dev-b");
            assert_eq!(failure.code.as_str(), code, "{reason}");
            assert_eq!(failure.message, message, "{reason}");
            assert_eq!(failure.next_action, next_action, "{reason}");
        }
    }

    // relay-transport.test.ts (#15887): b's engine refuses the admission for a reason that is not a version gap. A
    // session with no model credential there is answered with the sign-in remedy, any other reason as b's own refusal;
    // neither carries the update remedy.
    #[test]
    fn an_admission_refused_for_a_reason_that_is_not_a_version_gap_never_says_update() {
        for (reason, code, remedy) in [
            (
                "provider_credentials_missing",
                "prompt_not_started",
                Some("provider_sign_in"),
            ),
            (
                "provider_credentials_expired",
                "prompt_not_started",
                Some("provider_sign_in"),
            ),
            ("admission_paused", "unsupported", None),
        ] {
            let failure = relay_outcome_failure(&refused_for(reason), "b");
            assert_eq!(failure.code.as_str(), code, "{reason}");
            let details = failure.details.clone().expect("details");
            assert_eq!(details["device"], "b", "{reason}");
            assert_eq!(details["reason"], reason, "{reason}");
            assert_eq!(
                details.get("remedy").and_then(Value::as_str),
                remedy,
                "{reason}"
            );

            // The device service send path answers the same for a missing credential.
            if remedy.is_some() {
                let sent = result_of(
                    &addr(),
                    "b",
                    &refused(reason, None),
                    "prompt",
                    "start",
                    None,
                );
                assert_eq!(sent["error"]["code"], "prompt_not_started", "{sent}");
                assert_eq!(
                    sent["error"]["details"],
                    json!({ "device": "b", "reason": reason, "remedy": "provider_sign_in" })
                );
            }
        }
    }

    #[test]
    fn a_command_refused_engine_capability_missing_names_its_cause_or_stays_unsupported() {
        for cause in ["attach_required", "daemon_unavailable"] {
            let failure = result_of(
                &addr(),
                "b",
                &refused(
                    "engine_capability_missing",
                    Some(json!({ "reason": cause, "endpoint_kind": "tui" })),
                ),
                "prompt",
                "start",
                None,
            );
            assert_eq!(failure["error"]["code"], "device_unavailable");
            assert_eq!(
                failure["error"]["details"],
                json!({ "device": "b", "reason": "engine_capability_missing", "cause": cause })
            );
        }
        let bare = result_of(
            &addr(),
            "b",
            &refused("engine_capability_missing", None),
            "prompt",
            "start",
            None,
        );
        assert_eq!(bare["error"]["code"], "unsupported");
        assert_eq!(
            command_not_ready(&refused(
                "engine_capability_missing",
                Some(json!({ "reason": "attach_required" }))
            )),
            Some("attach_required")
        );
        assert_eq!(
            command_not_ready(&refused(
                "peer_unauthorized",
                Some(json!({ "reason": "attach_required" }))
            )),
            None
        );
    }
}
