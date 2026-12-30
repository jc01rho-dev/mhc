use maho_ext_compaction::degradation_monitor::*;
use maho_ext_compaction::speculative::SpeculativeCompactionResult;
use serde_json::json;
use std::cell::{Cell, RefCell};
fn state() -> DegradationMonitorState {
    let mut state = create_degradation_monitor_state();
    reset_on_session_compact(&mut state);
    state
}
async fn deliver_with(
    state: &mut DegradationMonitorState,
    stop_reason: Option<&str>,
    kind: &str,
    text: Option<&str>,
    applied: bool,
    reason: &str,
) -> (usize, Vec<String>) {
    let calls = Cell::new(0);
    let notices = RefCell::new(Vec::new());
    let content = [MonitoredMessageContentPart { kind, text }];
    handle_message_end(
        state,
        MonitoredMessageEvent {
            role: "assistant",
            stop_reason,
            content: &content,
        },
        |_| {
            calls.set(calls.get() + 1);
            async {
                RecoveryResult {
                    applied,
                    reason: reason.to_owned(),
                }
            }
        },
        |line| notices.borrow_mut().push(line.to_owned()),
    )
    .await;
    (calls.get(), notices.into_inner())
}
async fn deliver(
    state: &mut DegradationMonitorState,
    text: Option<&str>,
    applied: bool,
    reason: &str,
) -> (usize, Vec<String>) {
    deliver_with(
        state,
        Some("stop"),
        if text.is_some() { "text" } else { "step-start" },
        text,
        applied,
        reason,
    )
    .await
}
#[tokio::test]
async fn text_does_not_increment_counter() {
    let mut s = state();
    assert_eq!(
        deliver(&mut s, Some("answer"), true, "ok").await,
        (0, vec![])
    );
    assert_eq!(s.no_text_counter, 0);
}
#[tokio::test]
async fn first_no_text_message_counts_once() {
    let mut s = state();
    assert_eq!(deliver(&mut s, None, true, "ok").await, (0, vec![]));
    assert_eq!(s.no_text_counter, 1);
}
#[tokio::test]
async fn third_no_text_message_triggers_recovery() {
    let mut s = state();
    s.no_text_counter = 2;
    assert_eq!(deliver(&mut s, None, true, "ok").await.0, 1);
    assert!(s.recovery_triggered_this_cycle);
}
#[tokio::test]
async fn text_resets_consecutive_counter() {
    let mut s = state();
    s.no_text_counter = 2;
    deliver(&mut s, Some("answer"), true, "ok").await;
    assert_eq!(s.no_text_counter, 0);
}
#[tokio::test]
async fn recovery_clears_counter_and_notifies() {
    let mut s = state();
    s.no_text_counter = 2;
    assert_eq!(
        deliver(&mut s, None, true, "ok").await,
        (1, vec![RECOVERY_NOTIFICATION.to_owned()])
    );
    assert_eq!(s.no_text_counter, 0);
}
#[tokio::test]
async fn recovery_never_recurses_within_cycle() {
    let mut s = state();
    s.no_text_counter = 2;
    s.recovery_attempts = 1;
    s.recovery_triggered_this_cycle = true;
    assert_eq!(deliver(&mut s, None, true, "ok").await, (0, vec![]));
    assert_eq!(s.recovery_attempts, 1);
}
#[tokio::test]
async fn outside_monitor_window_does_not_track() {
    let mut s = state();
    s.post_compaction_turns_remaining = 0;
    assert_eq!(deliver(&mut s, None, true, "ok").await, (0, vec![]));
    assert_eq!(s.no_text_counter, 0);
}
#[tokio::test]
async fn failed_recovery_does_not_duplicate_error_notice() {
    let mut s = state();
    s.no_text_counter = 2;
    assert_eq!(deliver(&mut s, None, false, "failed").await, (1, vec![]));
}
#[tokio::test]
async fn rejected_recovery_stays_quiet() {
    let mut s = state();
    s.no_text_counter = 2;
    assert_eq!(deliver(&mut s, None, false, "rejected").await, (1, vec![]));
}
#[tokio::test]
async fn unavailable_recovery_says_compaction_could_not_run() {
    let mut s = state();
    s.no_text_counter = 2;
    assert_eq!(
        deliver(&mut s, None, false, "unavailable").await,
        (1, vec![RECOVERY_UNAVAILABLE_NOTIFICATION.to_owned()])
    );
    assert_eq!(s.recovery_attempts, 1);
}
#[tokio::test]
async fn a_turn_that_stopped_for_a_tool_is_progress() {
    let mut s = state();
    s.no_text_counter = 2;
    for stop_reason in ["toolUse", "error", "aborted", "length"] {
        assert_eq!(
            deliver_with(&mut s, Some(stop_reason), "step-start", None, true, "ok").await,
            (0, vec![])
        );
        assert_eq!(s.no_text_counter, 0);
        s.no_text_counter = 2;
    }
    assert_eq!(
        deliver_with(&mut s, None, "step-start", None, true, "ok")
            .await
            .0,
        1
    );
    let mut s = state();
    s.no_text_counter = 2;
    assert_eq!(deliver(&mut s, None, true, "ok").await.0, 1);
}
#[test]
fn the_message_json_and_the_compaction_result_reach_the_monitor() {
    let content = [MonitoredMessageContentPart {
        kind: "step-start",
        text: None,
    }];
    let tool = json!({"role": "assistant", "stopReason": "toolUse", "content": []});
    let event = monitored_message_event(&tool, &content);
    assert_eq!(event.role, "assistant");
    assert_eq!(event.stop_reason, Some("toolUse"));
    let plain = json!({"role": "assistant", "content": []});
    assert_eq!(monitored_message_event(&plain, &content).stop_reason, None);
    let unavailable = recovery_result(SpeculativeCompactionResult::Unavailable);
    assert_eq!(unavailable.reason, "unavailable");
    assert!(!unavailable.applied);
    assert_eq!(
        recovery_notification(&unavailable),
        Some(RECOVERY_UNAVAILABLE_NOTIFICATION)
    );
    let applied = recovery_result(SpeculativeCompactionResult::Applied);
    assert_eq!(applied.reason, "applied");
    assert_eq!(recovery_notification(&applied), Some(RECOVERY_NOTIFICATION));
    assert_eq!(
        recovery_notification(&recovery_result(SpeculativeCompactionResult::Rejected)),
        None
    );
    assert_eq!(
        recovery_notification(&recovery_result(SpeculativeCompactionResult::Failed)),
        None
    );
}
#[tokio::test]
async fn a_tool_call_part_is_progress_whatever_the_stop_reason() {
    for stop_reason in [Some("toolUse"), Some("stop"), None] {
        let mut s = state();
        s.no_text_counter = 2;
        assert_eq!(
            deliver_with(&mut s, stop_reason, "toolCall", None, true, "ok").await,
            (0, vec![])
        );
        assert_eq!(s.no_text_counter, 0);
    }
    let mut s = state();
    s.no_text_counter = 2;
    let content = [MonitoredMessageContentPart {
        kind: "toolCall",
        text: None,
    }];
    assert!(!begin_recovery(
        &mut s,
        &MonitoredMessageEvent {
            role: "assistant",
            stop_reason: None,
            content: &content
        }
    ));
}
#[test]
fn new_cycle_preserves_session_recovery_ceiling() {
    let mut s = state();
    s.recovery_attempts = 3;
    s.no_text_counter = 2;
    s.recovery_triggered_this_cycle = true;
    reset_on_session_compact(&mut s);
    assert_eq!(s.recovery_attempts, 3);
    assert_eq!(s.no_text_counter, 0);
    assert!(!s.recovery_triggered_this_cycle);
}
#[test]
fn turn_end_expires_window_without_underflow() {
    let mut s = state();
    for _ in 0..6 {
        handle_turn_end(&mut s);
    }
    assert_eq!(s.post_compaction_turns_remaining, 0);
}
#[test]
fn begin_recovery_decides_without_running_the_compaction() {
    let mut s = state();
    s.no_text_counter = 2;
    let content = [MonitoredMessageContentPart {
        kind: "step-start",
        text: None,
    }];
    assert!(begin_recovery(
        &mut s,
        &MonitoredMessageEvent {
            role: "assistant",
            stop_reason: Some("stop"),
            content: &content
        }
    ));
    assert!(s.recovery_triggered_this_cycle);
    assert_eq!(s.recovery_attempts, 1);
    assert!(!begin_recovery(
        &mut s,
        &MonitoredMessageEvent {
            role: "assistant",
            stop_reason: Some("stop"),
            content: &content
        }
    ));
}
