//! Port of senpi `packages/coding-agent/src/core/host-restart-continuation.ts` (senpi#7063, senpi#7080,
//! senpi#8500, senpi#8959).

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::engine_turn_hold::SessionHold;
use crate::engine_turn_limit::{
    ENGINE_TURN_START_ENTRY_TYPE, is_user_directed_turn, resets_engine_turn_history,
};
use crate::extensions::session_control_types::session_control_sender_of;
use crate::stop_resume_directive::STOP_RESUME_CUSTOM_TYPE;

pub const HOST_DRAIN_HOLD_KEY: &str = "host-drain";
pub const INTERRUPTED_RUN_HOLD_KEY: &str = "interrupted-run";
pub const SESSION_CONTROL_DELIVERY_TYPE: &str = "session_control_delivery";
/// The message a compaction handoff leaves to go on with the run it stopped (senpi#9537).
pub const REDUCTION_RESUME_TYPE: &str = "senpi.context-reduction.resume";
/// A TTSR rule injection entry (kept as a string here: maho-core cannot depend on the builtin extension).
pub const TTSR_INJECTION_CUSTOM_TYPE: &str = "ttsr-injection";
/// The messages that start a stopped run again: a person who ends the run while one is on its way takes it back.
pub const CONTINUATION_TYPES: [&str; 2] = [REDUCTION_RESUME_TYPE, STOP_RESUME_CUSTOM_TYPE];
/// Engine turns that go on with the run they interrupted, whoever started that: no new origin, no new budget.
const SAME_RUN_TURNS: [&str; 2] = [REDUCTION_RESUME_TYPE, TTSR_INJECTION_CUSTOM_TYPE];

pub fn is_continuation_type(custom_type: &str) -> bool {
    CONTINUATION_TYPES.contains(&custom_type)
}

/// An engine turn that starts a run of its own, not a same-run continuation.
pub fn starts_engine_run(entry: &Value) -> bool {
    entry.get("type").and_then(Value::as_str) == Some("custom")
        && entry.get("customType").and_then(Value::as_str) == Some(ENGINE_TURN_START_ENTRY_TYPE)
        && !entry
            .get("data")
            .and_then(|data| data.get("customType"))
            .and_then(Value::as_str)
            .is_some_and(|custom_type| SAME_RUN_TURNS.contains(&custom_type))
}
/// Productive continuations without a person's input or a peer delivery in between (senpi#7079, senpi#8959).
pub const RESTART_CONTINUATION_LIMIT: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartHoldReason {
    /// The run's newest model response had already failed on its own (a provider 429, senpi#7449).
    EndedOnProviderError,
    RepeatedRestartNoProgress,
    RepeatedRestartLimit,
}

impl RestartHoldReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EndedOnProviderError => "ended_on_provider_error",
            Self::RepeatedRestartNoProgress => "repeated_restart_no_progress",
            Self::RepeatedRestartLimit => "repeated_restart_limit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RestartVerdict {
    should_continue: bool,
    reason: Option<RestartHoldReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewInput {
    Person,
    Peer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunOrigin {
    Person,
    Engine,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartRelease {
    Resume { interrupted_run: bool },
    Release { keys: Vec<String> },
}

fn is_restart_continuation(entry: &Value) -> bool {
    entry.get("type").and_then(Value::as_str) == Some("custom_message")
        && entry.get("customType").and_then(Value::as_str) == Some(STOP_RESUME_CUSTOM_TYPE)
        && entry
            .get("details")
            .and_then(|details| details.get("resumeCause"))
            .and_then(Value::as_str)
            == Some("interrupted")
}

fn is_progress(entry: &Value) -> bool {
    if entry.get("type").and_then(Value::as_str) != Some("message") {
        return false;
    }
    let Some(message) = entry.get("message") else {
        return false;
    };
    match message.get("role").and_then(Value::as_str) {
        Some("assistant") => matches!(
            message.get("stopReason").and_then(Value::as_str),
            Some("stop" | "length" | "toolUse")
        ),
        Some("toolResult") => message
            .get("details")
            .and_then(|details| details.get("interrupted"))
            .is_none_or(Value::is_null),
        _ => false,
    }
}

/// A delivery a person sent: a terminal command, or a client or connector sending for them. It starts a person's
/// run, which a restart leaves held for that person; another agent's delivery starts an engine run (senpi#7768).
fn is_person_delivery(entry: &Value) -> bool {
    if entry.get("type").and_then(Value::as_str) != Some("custom_message")
        || entry.get("customType").and_then(Value::as_str) != Some(SESSION_CONTROL_DELIVERY_TYPE)
    {
        return false;
    }
    let Some(details) = entry.get("details") else {
        return false;
    };
    session_control_sender_of(details)
        .and_then(|sender| {
            sender
                .get("kind")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .is_some_and(|kind| kind == "command_line" || kind == "external")
}

fn is_user_message(entry: &Value) -> bool {
    entry.get("type").and_then(Value::as_str) == Some("message")
        && entry
            .get("message")
            .and_then(|message| message.get("role"))
            .and_then(Value::as_str)
            == Some("user")
}

/// A person starts a new run. A peer resets the same budget but leaves the engine as the run's origin (senpi#7768).
pub fn new_input(entry: &Value) -> Option<NewInput> {
    match entry.get("type").and_then(Value::as_str) {
        Some("message") => is_user_message(entry).then_some(NewInput::Person),
        Some("custom_message") => {
            let custom_type = entry.get("customType").and_then(Value::as_str)?;
            if resets_engine_turn_history(custom_type, entry.get("details")) {
                return Some(NewInput::Person);
            }
            if custom_type != SESSION_CONTROL_DELIVERY_TYPE {
                return None;
            }
            Some(if is_person_delivery(entry) {
                NewInput::Person
            } else {
                NewInput::Peer
            })
        }
        _ => None,
    }
}

pub fn engine_started_last_run(branch: &[Value]) -> bool {
    for entry in branch.iter().rev() {
        match entry.get("type").and_then(Value::as_str) {
            Some("message") if is_user_message(entry) => return false,
            Some("custom_message") => {
                let custom_type = entry.get("customType").and_then(Value::as_str);
                if custom_type.is_some_and(|custom_type| {
                    custom_type == STOP_RESUME_CUSTOM_TYPE || is_user_directed_turn(custom_type)
                }) || is_person_delivery(entry)
                {
                    return false;
                }
            }
            Some("custom")
                if entry.get("customType").and_then(Value::as_str)
                    == Some(ENGINE_TURN_START_ENTRY_TYPE) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// `planned` is whether the superseded generation's drain recorded the change (its [`HOST_DRAIN_HOLD_KEY`] hold): the
/// host cut the run on purpose, so a run a person started continues too (senpi#8500). A crash leaves no such hold.
fn restart_verdict(branch: &[Value], planned: bool, overflowed: bool) -> RestartVerdict {
    let mut origin: Option<RunOrigin> = None;
    // The newest model response, fixed at the first assistant entry met: its absence of a stop reason is still a
    // response, so an older assistant's `error` is never mistaken for the newest (senpi#7449).
    let mut last_response: Option<Option<&str>> = None;
    let mut latest_progress: Option<bool> = None;
    let mut progressed = false;
    let mut since_input = 0usize;
    let mut saw_input = false;
    for entry in branch.iter().rev() {
        let entry_type = entry.get("type").and_then(Value::as_str);
        if let Some(input) = new_input(entry) {
            saw_input = true;
            if input == NewInput::Person && origin.is_none() {
                origin = Some(RunOrigin::Person);
            }
        } else if is_restart_continuation(entry) {
            // A directive has no engine-turn marker. Count it once for work before the next directive or independent
            // engine turn, even when other attempts died during admission (senpi#8959).
            if latest_progress.is_none() {
                latest_progress = Some(progressed);
            }
            if !saw_input && progressed {
                since_input += 1;
            }
            progressed = false;
        } else if starts_engine_run(entry) {
            origin = Some(RunOrigin::Engine);
            progressed = false;
        } else if entry_type == Some("message") {
            if origin.is_none()
                && last_response.is_none()
                && entry
                    .get("message")
                    .and_then(|message| message.get("role"))
                    .and_then(Value::as_str)
                    == Some("assistant")
            {
                last_response = Some(
                    entry
                        .get("message")
                        .and_then(|message| message.get("stopReason"))
                        .and_then(Value::as_str),
                );
            }
            progressed |= is_progress(entry);
        }
        // Only the budget can require looking behind the run's own start.
        if origin.is_some()
            && (latest_progress != Some(true)
                || saw_input
                || since_input >= RESTART_CONTINUATION_LIMIT)
        {
            break;
        }
    }
    if origin.is_none() {
        return RestartVerdict {
            should_continue: false,
            reason: None,
        };
    }
    // A run whose newest model response ended in an error was not cut by the restart: it had already stopped, so
    // continuing it only repeats that request (senpi#7449). A context that did not fit is not that: the engine
    // compacts first, so the next request is a different one (`overflowed`). Upstream's criterion is exactly the
    // newest assistant's `stopReason === "error"` - no `errorMessage` classification - so a reply the host's own
    // shutdown cut records as `aborted`, not `error`, and a request still awaiting its retry has no error assistant
    // yet: both still continue.
    if last_response == Some(Some("error")) && !overflowed {
        return RestartVerdict {
            should_continue: false,
            reason: Some(RestartHoldReason::EndedOnProviderError),
        };
    }
    if origin == Some(RunOrigin::Person) && !planned {
        return RestartVerdict {
            should_continue: false,
            reason: None,
        };
    }
    if latest_progress == Some(false) {
        return RestartVerdict {
            should_continue: false,
            reason: Some(RestartHoldReason::RepeatedRestartNoProgress),
        };
    }
    if since_input >= RESTART_CONTINUATION_LIMIT {
        RestartVerdict {
            should_continue: false,
            reason: Some(RestartHoldReason::RepeatedRestartLimit),
        }
    } else {
        RestartVerdict {
            should_continue: true,
            reason: None,
        }
    }
}

pub fn restart_hold_data(continued: bool, branch: &[Value], planned: bool) -> Option<Value> {
    restart_hold_data_with_overflow(continued, branch, planned, false)
}

pub fn restart_hold_data_with_overflow(
    continued: bool,
    branch: &[Value],
    planned: bool,
    overflowed: bool,
) -> Option<Value> {
    if !continued {
        return None;
    }
    let verdict = restart_verdict(branch, planned, overflowed);
    if verdict.should_continue {
        return None;
    }
    verdict
        .reason
        .map(|reason| json!({ "reason": reason.as_str() }))
}

pub fn restart_release(holds: &[SessionHold], branch: &[Value]) -> Option<RestartRelease> {
    restart_release_with_overflow(holds, branch, false)
}

pub fn restart_release_with_overflow(
    holds: &[SessionHold],
    branch: &[Value],
    overflowed: bool,
) -> Option<RestartRelease> {
    let mut restart_keys: HashSet<&str> = HashSet::from([HOST_DRAIN_HOLD_KEY]);
    let planned = holds.iter().any(|hold| hold.key == HOST_DRAIN_HOLD_KEY);
    if holds
        .iter()
        .any(|hold| hold.key == INTERRUPTED_RUN_HOLD_KEY)
        && restart_verdict(branch, planned, overflowed).should_continue
    {
        restart_keys.insert(INTERRUPTED_RUN_HOLD_KEY);
    }
    let restart_holds_count = holds
        .iter()
        .filter(|hold| restart_keys.contains(hold.key.as_str()))
        .count();
    if restart_holds_count == 0 {
        return None;
    }
    if restart_holds_count == holds.len() {
        return Some(RestartRelease::Resume {
            interrupted_run: restart_keys.contains(INTERRUPTED_RUN_HOLD_KEY),
        });
    }
    holds
        .iter()
        .any(|hold| hold.key == HOST_DRAIN_HOLD_KEY)
        .then(|| RestartRelease::Release {
            keys: vec![HOST_DRAIN_HOLD_KEY.to_owned()],
        })
}

#[cfg(test)]
mod overflow_tests {
    use super::*;

    fn assistant(stop_reason: &str) -> Value {
        json!({"type": "message", "message": {"role": "assistant", "stopReason": stop_reason, "timestamp": 1}})
    }

    /// senpi#9537: a context overflow is the one provider error a restart still continues, because the engine
    /// compacts before asking again; a same-run continuation is not a new run's origin.
    #[test]
    fn overflowed_error_continues_and_a_continuation_is_the_same_run() {
        let branch = vec![
            json!({
                "type": "custom",
                "customType": ENGINE_TURN_START_ENTRY_TYPE,
                "data": {"customType": "normal"}
            }),
            assistant("stop"),
            assistant("error"),
        ];
        assert_eq!(
            restart_hold_data_with_overflow(true, &branch, false, false),
            Some(json!({"reason": "ended_on_provider_error"}))
        );
        assert_eq!(
            restart_hold_data_with_overflow(true, &branch, false, true),
            None
        );
        let continuation = json!({
            "type": "custom",
            "customType": ENGINE_TURN_START_ENTRY_TYPE,
            "data": {"customType": REDUCTION_RESUME_TYPE}
        });
        assert!(!starts_engine_run(&continuation));
        let independent = json!({
            "type": "custom",
            "customType": ENGINE_TURN_START_ENTRY_TYPE,
            "data": {"customType": "normal"}
        });
        assert!(starts_engine_run(&independent));
    }
}
