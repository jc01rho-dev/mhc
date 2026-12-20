//! What keeps a thread in use (#15901): work an unload would lose.
//!
//! Upstream counterpart: `thread/control/in-use.ts`. A turn in flight, a compaction, messages queued in the engine
//! (its own memory, not the gateway's), or background jobs and children its last turn left running. `thread_restart`
//! reads it through `SessionControl::in_use`, on this device's endpoint and on another device's engine alike.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::thread::wake::engine_state::read_engine_state;

/// What keeps a thread in use (#15901): work an unload would lose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadInUse {
    Turn,
    Compacting,
    QueuedMessages,
    BackgroundWork,
}

/// The work an engine's `get_state` reply reports, or the turn its listing reports running; `None` when idle. A
/// compaction outranks the turn it runs in, and a turn outranks the messages queued behind it.
pub fn in_use_of(state: &Value, listed_running: bool) -> Option<ThreadInUse> {
    let data = state.as_object();
    let field = |key: &str| data.and_then(|object| object.get(key));
    if field("isCompacting") == Some(&Value::Bool(true)) {
        return Some(ThreadInUse::Compacting);
    }
    let lifecycle_running = field("lifecycle")
        .and_then(Value::as_object)
        .and_then(|lifecycle| lifecycle.get("state"))
        .and_then(Value::as_str)
        == Some("running");
    if listed_running || field("isStreaming") == Some(&Value::Bool(true)) || lifecycle_running {
        return Some(ThreadInUse::Turn);
    }
    if let Some(pending) = field("pendingMessageCount").and_then(Value::as_f64)
        && pending > 0.0
    {
        return Some(ThreadInUse::QueuedMessages);
    }
    read_engine_state(state)
        .working
        .then_some(ThreadInUse::BackgroundWork)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_work_an_engine_reports_names_the_in_use_kind() {
        for (state, expected) in [
            (json!({ "isCompacting": true }), ThreadInUse::Compacting),
            (
                json!({ "pendingMessageCount": 2 }),
                ThreadInUse::QueuedMessages,
            ),
            (
                json!({ "lifecycle": { "state": "waiting_background", "waitingOn": { "background": [{ "kind": "bash" }] } } }),
                ThreadInUse::BackgroundWork,
            ),
            (
                json!({ "lifecycle": { "state": "waiting_children", "waitingOn": { "children": 1 } } }),
                ThreadInUse::BackgroundWork,
            ),
            (json!({ "isStreaming": true }), ThreadInUse::Turn),
            (
                json!({ "lifecycle": { "state": "running" } }),
                ThreadInUse::Turn,
            ),
        ] {
            assert_eq!(in_use_of(&state, false), Some(expected), "{state}");
        }
    }

    #[test]
    fn an_idle_engine_and_an_empty_row_are_not_in_use() {
        assert_eq!(in_use_of(&json!({ "isStreaming": false }), false), None);
        assert_eq!(in_use_of(&json!({ "pendingMessageCount": 0 }), false), None);
        assert_eq!(
            in_use_of(
                &json!({ "lifecycle": { "state": "done", "waitingOn": { "children": 0, "background": [] } } }),
                false
            ),
            None
        );
        assert_eq!(in_use_of(&json!(null), false), None);
        assert_eq!(in_use_of(&json!([]), false), None);
    }

    #[test]
    fn a_listing_that_reports_a_running_turn_is_in_use_even_when_the_engine_looks_idle() {
        assert_eq!(
            in_use_of(&json!({ "isStreaming": false }), true),
            Some(ThreadInUse::Turn)
        );
        // The listing's turn is read only when the caller did not ask for the engine alone.
        assert_eq!(
            in_use_of(&json!({ "isCompacting": true }), true),
            Some(ThreadInUse::Compacting)
        );
        assert_eq!(
            in_use_of(&json!({ "pendingMessageCount": 1 }), true),
            Some(ThreadInUse::Turn)
        );
    }

    #[test]
    fn the_in_use_kinds_serialize_in_fap_names() {
        for (kind, name) in [
            (ThreadInUse::Turn, "turn"),
            (ThreadInUse::Compacting, "compacting"),
            (ThreadInUse::QueuedMessages, "queued_messages"),
            (ThreadInUse::BackgroundWork, "background_work"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap_or_default(), json!(name));
        }
    }
}
