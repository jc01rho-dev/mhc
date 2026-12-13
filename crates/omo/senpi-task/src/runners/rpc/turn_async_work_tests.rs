use serde_json::json;

use super::*;
use crate::runners::async_work_hold::PendingAsyncWorkSource;

fn lifecycle(background: serde_json::Value) -> serde_json::Value {
    json!({ "type": "session_lifecycle", "lifecycle": { "state": "idle", "waitingOn": { "background": background, "children": 0 } } })
}

fn monitor() -> serde_json::Value {
    json!([{ "source": "monitor", "activeCount": 1, "items": [{ "id": "m1", "description": "build" }] }])
}

fn monitor_work() -> PendingAsyncWork {
    PendingAsyncWork {
        sources: vec![PendingAsyncWorkSource {
            source: "monitor".to_string(),
            active_count: 1,
            labels: vec!["build".to_string()],
        }],
        children: 0,
    }
}

fn agent_end() -> serde_json::Value {
    json!({ "type": "agent_end", "willRetry": false })
}

#[test]
fn given_no_lifecycle_ever_reported_then_the_evidence_is_unrecorded() {
    let tracker = TurnAsyncWork::default();

    assert_eq!(tracker.pending(), None);
    assert_eq!(tracker.evidence(), PendingWorkEvidence::Unrecorded);
}

#[test]
fn given_a_lifecycle_naming_work_then_it_is_pending_and_a_later_empty_one_drains_it() {
    let mut tracker = TurnAsyncWork::default();

    tracker.observe(&lifecycle(monitor()));
    assert_eq!(tracker.pending(), Some(monitor_work()));

    tracker.observe(&lifecycle(json!([])));
    assert_eq!(tracker.pending(), None);
    assert_eq!(tracker.evidence(), PendingWorkEvidence::NonePending);
}

/// The window: work pending when the turn ended stays evidence after it drains, until a new turn
/// starts.
#[test]
fn given_work_pending_at_the_turns_end_when_it_drains_then_the_answer_still_names_it_until_a_new_turn()
 {
    let mut tracker = TurnAsyncWork::default();
    tracker.observe(&lifecycle(monitor()));
    tracker.observe(&agent_end());

    tracker.observe(&lifecycle(json!([])));

    assert_eq!(tracker.pending(), None);
    assert_eq!(tracker.answer_work(), Some(monitor_work()));
    assert_eq!(
        tracker.evidence(),
        PendingWorkEvidence::Pending(monitor_work())
    );

    tracker.observe(&json!({ "type": "agent_start" }));
    assert_eq!(tracker.answer_work(), None);
    assert_eq!(tracker.evidence(), PendingWorkEvidence::NonePending);
}

/// Work that started and drained before the end is not evidence; work seen pending after the end is.
#[test]
fn given_work_that_drained_before_the_end_or_appeared_after_it_then_only_the_latter_is_evidence() {
    let mut drained_first = TurnAsyncWork::default();
    drained_first.observe(&lifecycle(monitor()));
    drained_first.observe(&lifecycle(json!([])));
    drained_first.observe(&agent_end());
    assert_eq!(drained_first.answer_work(), None);

    let mut appeared_after = TurnAsyncWork::default();
    appeared_after.observe(&lifecycle(json!([])));
    appeared_after.observe(&agent_end());
    appeared_after.observe(&lifecycle(monitor()));
    appeared_after.observe(&lifecycle(json!([])));
    assert_eq!(appeared_after.answer_work(), Some(monitor_work()));
}

/// An agent_end the engine sends without `willRetry` ends the turn like in-process `endsTurn`: the
/// window opens, so work that drains before the answer is settled is still evidence.
#[test]
fn given_an_agent_end_without_will_retry_when_the_work_drains_then_the_answer_still_names_it() {
    let mut tracker = TurnAsyncWork::default();
    tracker.observe(&lifecycle(monitor()));
    tracker.observe(&json!({ "type": "agent_end" }));

    tracker.observe(&lifecycle(json!([])));

    assert_eq!(tracker.pending(), None);
    assert_eq!(tracker.answer_work(), Some(monitor_work()));
}

/// An agent_end the engine will retry does not end the turn: no window opens.
#[test]
fn given_an_agent_end_that_will_retry_then_no_answer_window_opens() {
    let mut tracker = TurnAsyncWork::default();
    tracker.observe(&lifecycle(monitor()));
    tracker.observe(&json!({ "type": "agent_end", "willRetry": true }));

    tracker.observe(&lifecycle(json!([])));

    assert_eq!(tracker.answer_work(), None);
}

#[test]
fn given_a_get_state_answer_then_its_lifecycle_is_taken_and_its_idleness_read() {
    let mut tracker = TurnAsyncWork::default();
    let state = json!({
        "isStreaming": false,
        "isCompacting": false,
        "isBashRunning": false,
        "retryAttempt": 0,
        "lifecycle": { "state": "idle", "waitingOn": { "background": monitor(), "children": 0 } }
    });

    tracker.observe_state(&state);

    assert_eq!(tracker.pending(), Some(monitor_work()));
    assert!(session_is_idle(&state));
    assert!(!session_is_idle(&json!({ "isStreaming": true })));
    assert!(!session_is_idle(&json!({ "retryAttempt": 2 })));
}
