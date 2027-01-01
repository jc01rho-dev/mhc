//! `child-handle-outcome.test.ts`, `child-handle-restored.test.ts`, `child-handle-revive.test.ts`.

use serde_json::{Value, json};

use super::fake_session::FakeSession;
use crate::manager::child_handle::{ManagedChildHandle, WorkpoolChildIdentity};
use crate::runners::in_process::child_handle::{
    ChildCompletionPolicy, InProcessChildHandle, RunnerFailureKind, RunnerOutcome,
};

fn assistant_end(text: &str, stop_reason: &str, error_message: Option<&str>) -> Value {
    let content = if text.is_empty() {
        json!([])
    } else {
        json!([{ "type": "text", "text": text }])
    };
    let mut message = json!({ "role": "assistant", "content": content, "stopReason": stop_reason });
    if let Some(error_message) = error_message {
        message["errorMessage"] = json!(error_message);
    }
    json!({ "type": "message_end", "message": message })
}

fn failure_message(outcome: &RunnerOutcome) -> &str {
    match outcome {
        RunnerOutcome::Error { failure, .. } => &failure.message,
        other => panic!("expected error outcome, got {other:?}"),
    }
}

#[test]
fn resident_handle_forwards_captured_workpool_identity_to_child_session() {
    let fake = FakeSession::new("workpool-session");
    let handle = InProcessChildHandle::restored("st_00000019", fake.clone());
    let identity = WorkpoolChildIdentity {
        task_id: "st_00000019".into(),
        state_dir: "/state/children/st_00000019".into(),
        run_epoch: 6,
    };
    assert!(
        handle
            .rebind_workpool_identity(identity.clone())
            .expect("in-process session supports rebinding")
            .is_ok()
    );
    assert_eq!(
        fake.workpool_identity(),
        Some(
            crate::runners::in_process::child_handle::WorkpoolChildIdentity {
                task_id: identity.task_id,
                state_dir: identity.state_dir,
                run_epoch: identity.run_epoch,
            }
        )
    );
}

#[test]
fn given_a_turn_ending_with_a_stop_reason_error_message_when_the_prompt_resolves_then_the_outcome_is_an_error_carrying_the_provider_message()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "review this");
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end(
        "",
        "error",
        Some("upstream gateway timeout"),
    ));
    fake.resolve_prompt();
    assert!(failure_message(&handle.wait_for_idle()).contains("upstream gateway timeout"));
}

#[test]
fn given_a_turn_that_produces_no_assistant_output_at_all_when_the_prompt_resolves_then_the_outcome_is_an_error_never_completed_with_empty_text()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "review this");
    fake.resolve_prompt();
    assert!(failure_message(&handle.wait_for_idle()).contains("no assistant output"));
}

#[test]
fn given_a_revived_child_whose_new_turn_produces_nothing_when_the_revive_turn_resolves_then_the_stale_previous_response_is_not_reused_as_a_fresh_completion()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "first run");
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("first verdict", "stop", None));
    fake.set_last_text("first verdict");
    fake.resolve_prompt();
    assert_eq!(
        handle.wait_for_idle(),
        RunnerOutcome::completed("first verdict")
    );
    handle
        .follow_up_turn("re-emit your verdict")
        .expect("follow up");
    fake.resolve_prompt();
    assert!(matches!(
        handle.wait_for_idle(),
        RunnerOutcome::Error { .. }
    ));
}

#[test]
fn given_a_healthy_turn_with_assistant_text_when_the_prompt_resolves_then_the_outcome_completes_with_this_turns_text()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "do the work");
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("all done", "stop", None));
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed("all done"));
}

#[test]
fn given_a_restored_session_with_prior_assistant_output_when_the_handle_is_created_then_no_prompt_is_replayed_and_wait_for_idle_drains_the_transcript_outcome()
 {
    let fake = FakeSession::new("child-session-1");
    fake.set_last_text("previous result");
    let handle = InProcessChildHandle::restored("task-1", fake.clone());
    assert_eq!(fake.prompt_calls(), 0);
    assert_eq!(
        handle.wait_for_idle(),
        RunnerOutcome::completed("previous result")
    );
}

#[test]
fn given_a_restored_session_whose_last_assistant_turn_was_tool_calls_only_when_created_then_both_policies_restore_cleanly()
 {
    // The real failure shape (st_01a1b46a): the model checkpoint ends in tool calls, so the
    // session's last assistant TEXT is absent while the transcript itself is complete. The restore
    // verdict is not a turn verdict, so neither policy may turn it into a failure.
    for completion in [
        ChildCompletionPolicy::FinalText,
        ChildCompletionPolicy::Turn,
    ] {
        let fake = FakeSession::new("child-session-1");
        let handle =
            InProcessChildHandle::restored_with_completion("task-1", fake.clone(), completion);
        assert_eq!(fake.prompt_calls(), 0);
        assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed(""));
    }
}

#[test]
fn given_an_idle_restored_handle_when_a_follow_up_arrives_then_a_fresh_tracked_turn_starts_from_the_follow_up_text()
 {
    let fake = FakeSession::new("child-session-1");
    fake.set_last_text("previous result");
    let handle = InProcessChildHandle::restored("task-1", fake.clone());
    handle
        .follow_up_turn("continue the work")
        .expect("follow up");
    fake.wait_prompt_calls(1);
    assert!(fake.follow_up_calls().is_empty());
    fake.set_last_text("new result");
    fake.resolve_prompt();
    assert_eq!(
        handle.wait_for_idle(),
        RunnerOutcome::completed("new result")
    );
}

#[test]
fn given_a_restored_handle_with_a_turn_in_flight_when_a_follow_up_arrives_then_it_queues_on_the_session_exactly_like_a_live_resident()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::restored("task-1", fake.clone());
    handle.follow_up_turn("first").expect("first");
    handle.follow_up_turn("second").expect("second");
    fake.wait_prompt_calls(1);
    assert_eq!(fake.follow_up_calls(), vec!["second".to_string()]);
    fake.set_last_text("done");
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed("done"));
}

#[test]
fn given_a_running_child_when_followed_up_mid_turn_then_it_queues_via_follow_up_without_starting_a_new_turn()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "do the work");
    handle.follow_up_turn("more context").expect("follow up");
    assert_eq!(fake.follow_up_calls(), vec!["more context".to_string()]);
    fake.wait_prompt_calls(1);
    fake.set_last_text("done");
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed("done"));
}

#[test]
fn given_a_completed_resident_child_when_revived_with_a_follow_up_then_a_fresh_turn_is_tracked_and_wait_for_idle_reflects_the_new_outcome()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "do the work");
    fake.set_last_text("first");
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed("first"));
    assert_eq!(fake.prompt_calls(), 1);
    handle.follow_up_turn("again").expect("follow up");
    fake.set_last_text("second");
    fake.wait_prompt_calls(2);
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed("second"));
}

// manager/child-handle.test.ts (`adaptInProcessHandle`): the in-process handle implements the
// managed seam directly.

#[test]
fn given_in_process_handle_when_managed_then_pid_absent_and_outcome_forwarded() {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("st_00000001", fake.clone(), "work");
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("done", "stop", None));
    fake.resolve_prompt();

    let outcome = ManagedChildHandle::wait_for_outcome(handle.as_ref());

    assert_eq!(ManagedChildHandle::pid(handle.as_ref()), None);
    assert_eq!(
        ManagedChildHandle::session_id(handle.as_ref()).as_deref(),
        Some("child-session-1")
    );
    assert_eq!(outcome, RunnerOutcome::completed("done"));
}

#[test]
fn given_in_process_handle_when_disposed_via_seam_then_dispose_succeeds_and_outcome_stays() {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("st_00000001", fake.clone(), "work");
    fake.wait_prompt_calls(1);
    handle.abort_turn().expect("abort");
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::Cancelled);

    ManagedChildHandle::dispose(handle.as_ref()).expect("dispose");

    assert_eq!(
        ManagedChildHandle::wait_for_outcome(handle.as_ref()),
        RunnerOutcome::Cancelled
    );
    assert_eq!(fake.disposed(), 1);
}

#[test]
fn given_an_explicit_final_text_policy_and_a_textless_turn_when_it_settles_then_the_outcome_is_a_child_turn_failed_error()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start_with_completion(
        "task-1",
        fake.clone(),
        "review this",
        ChildCompletionPolicy::FinalText,
    );
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("", "stop", None));
    fake.resolve_prompt();
    match handle.wait_for_idle() {
        RunnerOutcome::Error { failure, .. } => {
            assert_eq!(failure.kind, RunnerFailureKind::ChildTurnFailed);
        }
        other => panic!("expected error, got {other:?}"),
    }
}

#[test]
fn given_the_turn_policy_and_a_textless_normally_settled_turn_when_it_settles_then_the_outcome_is_a_completed_empty_turn()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start_with_completion(
        "task-1",
        fake.clone(),
        "run the tool",
        ChildCompletionPolicy::Turn,
    );
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("", "stop", None));
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed(""));
}

#[test]
fn given_a_restored_handle_with_no_transcript_text_when_the_turn_policy_drains_it_then_the_outcome_is_a_completed_empty_turn()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::restored_with_completion(
        "task-1",
        fake.clone(),
        ChildCompletionPolicy::Turn,
    );
    assert_eq!(fake.prompt_calls(), 0);
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed(""));
}

#[test]
fn given_the_turn_policy_and_a_live_turn_that_emits_a_stop_reason_error_when_it_settles_then_the_failure_still_wins()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start_with_completion(
        "task-1",
        fake.clone(),
        "run the tool",
        ChildCompletionPolicy::Turn,
    );
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("", "error", Some("provider exploded")));
    fake.resolve_prompt();
    match handle.wait_for_idle() {
        RunnerOutcome::Error { failure, .. } => {
            assert_eq!(failure.kind, RunnerFailureKind::ChildTurnFailed);
            assert!(failure.message.contains("provider exploded"));
        }
        other => panic!("expected error, got {other:?}"),
    }
}

#[test]
fn given_the_turn_policy_and_a_live_turn_that_emits_a_stop_reason_aborted_when_it_settles_then_the_failure_still_wins()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start_with_completion(
        "task-1",
        fake.clone(),
        "run the tool",
        ChildCompletionPolicy::Turn,
    );
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("", "aborted", None));
    fake.resolve_prompt();
    match handle.wait_for_idle() {
        RunnerOutcome::Error { failure, .. } => {
            assert_eq!(failure.kind, RunnerFailureKind::ChildTurnFailed);
        }
        other => panic!("expected error, got {other:?}"),
    }
}

#[test]
fn given_the_turn_policy_and_a_prompt_that_rejects_when_the_turn_settles_then_the_outcome_is_a_child_prompt_failed_error()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start_with_completion(
        "task-1",
        fake.clone(),
        "run the tool",
        ChildCompletionPolicy::Turn,
    );
    fake.wait_prompt_calls(1);
    fake.reject_prompt("prompt transport failed");
    match handle.wait_for_idle() {
        RunnerOutcome::Error { failure, .. } => {
            assert_eq!(failure.kind, RunnerFailureKind::ChildPromptFailed);
            assert!(failure.message.contains("prompt transport failed"));
        }
        other => panic!("expected error, got {other:?}"),
    }
}

#[test]
fn given_the_turn_policy_and_an_aborted_turn_when_the_prompt_resolves_then_cancellation_wins_over_the_turn_policy()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start_with_completion(
        "task-1",
        fake.clone(),
        "run the tool",
        ChildCompletionPolicy::Turn,
    );
    fake.wait_prompt_calls(1);
    handle.abort_turn().expect("abort");
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::Cancelled);
}

#[test]
fn given_the_turn_policy_when_an_idle_child_is_revived_with_a_follow_up_then_the_new_textless_turn_is_also_completed_empty()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start_with_completion(
        "task-1",
        fake.clone(),
        "run the tool",
        ChildCompletionPolicy::Turn,
    );
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("", "stop", None));
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed(""));
    handle.follow_up_turn("run it again").expect("follow up");
    fake.wait_prompt_calls(2);
    fake.emit(&assistant_end("", "stop", None));
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed(""));
}

#[test]
fn staged_exact_turn_retains_first_result_after_a_later_turn_starts() {
    let fake = FakeSession::new("staged-session");
    let handle = InProcessChildHandle::restored("staged-task", fake.clone());
    let first = handle.start_initial_turn("first").unwrap();
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("first result", "stop", None));
    fake.resolve_prompt();
    assert_eq!(
        handle.wait_for_idle(),
        RunnerOutcome::completed("first result")
    );
    handle.follow_up_turn("second").unwrap();
    fake.wait_prompt_calls(2);
    assert_eq!((first.outcome)(), RunnerOutcome::completed("first result"));
    fake.emit(&assistant_end("second result", "stop", None));
    fake.resolve_prompt();
    assert_eq!(
        handle.wait_for_idle(),
        RunnerOutcome::completed("second result")
    );
}

/// `runners/in-process/child-handle.ts` (#2838): a queued steer's id reaches the session for a
/// mid-turn steer and follow-up, and an idle follow-up revives the child with the id on its prompt.
#[test]
fn given_identified_inputs_when_delivered_then_the_session_receives_each_id() {
    use crate::manager::child_handle::{InputIdentity, ManagedChildHandle};
    let id = |value: &str| InputIdentity {
        client_message_id: value.to_string(),
    };
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "do the work");
    handle
        .steer_with_identity("nudge", &id("ps-1"))
        .expect("steer");
    handle
        .follow_up_with_identity("more", &id("ps-2"))
        .expect("follow up");
    fake.wait_prompt_calls(1);
    fake.set_last_text("done");
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed("done"));
    handle
        .follow_up_with_identity("revive", &id("ps-3"))
        .expect("revive");
    fake.wait_prompt_calls(2);
    fake.resolve_prompt();
    handle.wait_for_idle();
    assert_eq!(
        fake.identities(),
        vec!["steer:ps-1", "followUp:ps-2", "prompt:ps-3"]
    );
}

/// omo 98849868d2: a parent's message that starts with `/` reaches the session as text, keeping its id.
#[test]
fn given_a_slash_message_when_delivered_then_the_session_reads_it_as_text_with_its_id() {
    use crate::manager::child_handle::{InputIdentity, ManagedChildHandle};
    let id = |value: &str| InputIdentity {
        client_message_id: value.to_string(),
    };
    let fake = FakeSession::new("slash-session");
    let handle =
        InProcessChildHandle::start("task-1", fake.clone(), "/initial prompt keeps defaults");
    fake.wait_prompt_calls(1);
    handle
        .steer_with_identity("/goal pause", &id("ps-1"))
        .expect("steer");
    handle
        .follow_up_with_identity("/skill:ulw-loop", &id("ps-2"))
        .expect("follow up");
    fake.set_last_text("done");
    fake.resolve_prompt();
    handle.wait_for_idle();
    assert_eq!(
        fake.text_options(),
        vec![
            "steer:Some(false):false:ps-1".to_string(),
            "followUp:None:true:ps-2".to_string(),
        ]
    );
    assert_eq!(fake.identities(), vec!["steer:ps-1", "followUp:ps-2"]);
}

#[test]
fn given_an_idle_child_when_a_slash_follow_up_revives_it_then_the_session_reads_it_as_text() {
    use crate::manager::child_handle::InputIdentity;
    let fake = FakeSession::new("slash-idle");
    let handle = InProcessChildHandle::restored("task-1", fake.clone());
    handle.start_initial_turn("do the work").unwrap();
    fake.wait_prompt_calls(1);
    fake.set_last_text("done");
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed("done"));
    handle.follow_up_turn("/goal pause").expect("revive");
    fake.wait_prompt_calls(2);
    fake.set_last_text("first");
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed("first"));
    handle
        .follow_up_turn_as(
            "/skill:ulw-loop",
            &InputIdentity {
                client_message_id: "ps-9".to_string(),
            },
        )
        .expect("revive with id");
    fake.wait_prompt_calls(3);
    assert_eq!(
        fake.text_options(),
        vec![
            "prompt:Some(false):false:none".to_string(),
            "prompt:None:true:ps-9".to_string(),
        ]
    );
    fake.resolve_prompt();
    handle.wait_for_idle();
}

#[test]
fn given_a_running_child_when_marked_stopping_then_queued_input_is_cleared_without_aborting_the_turn()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start_with_completion(
        "task-1",
        fake.clone(),
        "run the tool",
        ChildCompletionPolicy::Turn,
    );
    fake.wait_prompt_calls(1);
    handle
        .follow_up_turn("queued while running")
        .expect("follow up");
    ManagedChildHandle::mark_stopping(handle.as_ref());
    assert_eq!(fake.cleared_queues(), 1);
    assert_eq!(fake.abort_calls(), 0);
    fake.emit(&assistant_end("partial", "stop", None));
    fake.resolve_prompt();
    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed("partial"));
}

fn pending_monitor() -> crate::runners::async_work_hold::PendingAsyncWork {
    crate::runners::async_work_hold::PendingAsyncWork {
        sources: vec![crate::runners::async_work_hold::PendingAsyncWorkSource {
            source: "monitor".to_string(),
            active_count: 1,
            labels: vec!["build".to_string()],
        }],
        children: 0,
    }
}

fn quick_hold(wake_grace_ms: u64) -> crate::runners::async_work_hold::HoldTiming {
    crate::runners::async_work_hold::HoldTiming {
        interval_ms: 5,
        stale_limit_ms: 60_000,
        wake_grace_ms,
        max_unreadable: 3,
    }
}

/// A child whose turn ends while its own background work runs is held, not completed with its
/// progress note (omo#10487).
fn start_held_child(
    fake: &std::sync::Arc<FakeSession>,
    wake_grace_ms: u64,
) -> std::sync::Arc<InProcessChildHandle> {
    fake.set_pending_work(Some(pending_monitor()));
    fake.set_idle(Some(false));
    fake.set_hold_timing(quick_hold(wake_grace_ms));
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "watch the build");
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("still watching the build", "stop", None));
    fake.resolve_prompt();
    // The hold read the pending work and confirmed it once: it is running its confirmations.
    crate::manager::manager_tests::fakes::wait_until("the turn to be held", || {
        handle.holding() && fake.pending_polls() >= 2
    });
    handle
}

#[test]
fn given_a_turn_ending_while_its_background_work_runs_when_the_work_wakes_the_child_then_the_woken_turn_answers()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = start_held_child(&fake, 60_000);

    fake.set_pending_work(None);
    fake.emit(&json!({ "type": "agent_start" }));
    fake.emit(&assistant_end("the build is green", "stop", None));
    fake.emit(&json!({ "type": "agent_end" }));

    assert_eq!(
        handle.wait_for_idle(),
        RunnerOutcome::completed("the build is green")
    );
}

#[test]
fn given_a_turn_ending_while_its_background_work_runs_when_the_work_ends_without_waking_the_child_then_the_task_ends_as_async_work_pending()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = start_held_child(&fake, 20);

    fake.set_pending_work(None);
    fake.set_idle(Some(true));

    let outcome = handle.wait_for_idle();
    let RunnerOutcome::Error { failure, .. } = outcome else {
        panic!("expected async_work_pending, got {outcome:?}");
    };
    assert_eq!(failure.kind, RunnerFailureKind::AsyncWorkPending);
    assert!(
        failure.message.contains("nothing woke the child"),
        "{}",
        failure.message
    );
    assert!(
        failure.message.contains("monitor: 1 [build]"),
        "{}",
        failure.message
    );
}

#[test]
fn given_a_turn_held_for_its_background_work_when_the_task_is_cancelled_then_the_child_ends_at_once()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = start_held_child(&fake, 60_000);

    handle.abort_turn().expect("abort");

    assert_eq!(handle.wait_for_idle(), RunnerOutcome::Cancelled);
    assert_eq!(fake.abort_calls(), 1);
}

#[test]
fn given_a_turn_ending_with_no_background_work_when_it_completes_then_it_is_not_held() {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "review this");
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("all done", "stop", None));
    fake.resolve_prompt();

    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed("all done"));
    assert!(!handle.holding());
}

#[test]
fn given_a_turn_held_for_its_background_work_when_the_session_is_disposed_then_the_work_is_abandoned_not_the_progress_note_returned()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = start_held_child(&fake, 60_000);

    handle.dispose_handle();

    let outcome = handle.wait_for_idle();
    let RunnerOutcome::Error { failure, .. } = outcome else {
        panic!("expected async_work_pending, got {outcome:?}");
    };
    assert_eq!(failure.kind, RunnerFailureKind::AsyncWorkPending);
    assert!(
        failure.message.contains("stopped before that work settled"),
        "{}",
        failure.message
    );
}

/// #10487 (review): the work's wake can start and end in the gap between the turn's end (its
/// `agent_end`, after which `prompt()` returns) and the reply thread regaining the tracked lock. The
/// completion branch must not clear it: the wake's answer is adopted even though the work has
/// already drained.
#[test]
fn given_a_wake_that_ran_in_the_gap_before_the_reply_thread_regained_the_lock_when_the_work_has_drained_then_the_wake_answers()
 {
    let fake = FakeSession::new("child-session-1");
    fake.set_pending_work(Some(pending_monitor()));
    fake.set_idle(Some(false));
    fake.set_hold_timing(quick_hold(60_000));
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "watch the build");
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("still watching the build", "stop", None));
    fake.emit(&json!({ "type": "agent_end" }));
    // The wake runs after the turn ended and before the reply thread settles it: this is the gap
    // the completion branch must not clear (the ended turn is set aside, the wake's observation kept).
    fake.set_pending_work(None);
    fake.emit(&json!({ "type": "agent_start" }));
    fake.emit(&assistant_end("the build is green", "stop", None));
    fake.emit(&json!({ "type": "agent_end" }));
    fake.resolve_prompt();

    assert_eq!(
        handle.wait_for_idle(),
        RunnerOutcome::completed("the build is green")
    );
}

/// #10487 (review): a wake still running in that gap has already drained the pending work; the
/// progress note must not be returned as completed while it runs.
#[test]
fn given_a_wake_still_running_in_the_gap_before_the_reply_thread_regained_the_lock_then_the_progress_note_is_not_the_result()
 {
    let fake = FakeSession::new("child-session-1");
    fake.set_pending_work(Some(pending_monitor()));
    fake.set_idle(Some(false));
    fake.set_hold_timing(quick_hold(60_000));
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "watch the build");
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("still watching the build", "stop", None));
    fake.emit(&json!({ "type": "agent_end" }));
    // The wake starts after the turn ended and before the reply thread settles it, so it is
    // already running when the reply thread arms the hold.
    fake.set_pending_work(None);
    fake.emit(&json!({ "type": "agent_start" }));
    fake.resolve_prompt();

    // The hold is armed and following the running wake, not completed with the note.
    crate::manager::manager_tests::fakes::wait_until("the turn to be held", || handle.holding());
    // `wait_for_idle` would block here, so the armed hold (not a settled outcome) is the observable
    // fact: the note is held while the wake runs.
    assert!(handle.holding());

    fake.emit(&assistant_end("the build is green", "stop", None));
    fake.emit(&json!({ "type": "agent_end" }));

    assert_eq!(
        handle.wait_for_idle(),
        RunnerOutcome::completed("the build is green")
    );
}

/// omo#17785: an open-todo reminder continues a turn that ended with no work pending. The prompt covers every
/// continuation, and the last answer is its outcome.
#[test]
fn given_a_turn_continued_twice_before_its_prompt_returned_when_it_settles_then_the_last_answer_is_the_outcome()
 {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "finish the list");
    fake.wait_prompt_calls(1);
    fake.emit(&json!({ "type": "agent_start" }));
    fake.emit(&assistant_end("one task left", "stop", None));
    fake.emit(&json!({ "type": "agent_end" }));
    for answer in ["still one left", "stopped: the task is blocked"] {
        fake.emit(&json!({ "type": "agent_start" }));
        fake.emit(&assistant_end(answer, "stop", None));
        fake.emit(&json!({ "type": "agent_end" }));
    }
    fake.resolve_prompt();

    assert_eq!(
        handle.wait_for_idle(),
        RunnerOutcome::completed("stopped: the task is blocked")
    );
    assert!(!handle.holding());
}

#[test]
fn given_a_continuation_still_running_when_the_prompt_returns_then_its_answer_is_awaited() {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "finish the list");
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("one task left", "stop", None));
    fake.emit(&json!({ "type": "agent_end" }));
    fake.emit(&json!({ "type": "agent_start" }));
    fake.resolve_prompt();
    fake.emit(&assistant_end("all done", "stop", None));
    fake.emit(&json!({ "type": "agent_end" }));

    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed("all done"));
}

#[test]
fn given_a_continuation_running_when_the_task_is_cancelled_then_it_ends_cancelled() {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::start("task-1", fake.clone(), "finish the list");
    fake.wait_prompt_calls(1);
    fake.emit(&assistant_end("one task left", "stop", None));
    fake.emit(&json!({ "type": "agent_end" }));
    fake.emit(&json!({ "type": "agent_start" }));
    fake.resolve_prompt();

    handle.abort_turn().expect("abort");

    assert_eq!(handle.wait_for_idle(), RunnerOutcome::Cancelled);
}

#[test]
fn given_a_woken_turn_that_is_continued_when_it_settles_then_the_continuation_answers() {
    let fake = FakeSession::new("child-session-1");
    let handle = start_held_child(&fake, 60_000);

    fake.set_settling(true);
    fake.set_pending_work(None);
    let turn = |answer: &str| {
        fake.emit(&json!({ "type": "agent_start" }));
        fake.emit(&assistant_end(answer, "stop", None));
        fake.emit(&json!({ "type": "agent_end" }));
    };
    turn("the build is green, one task left");
    // The hold took the woken answer and is waiting for the turn to settle: the reminder's turn starts now.
    fake.wait_settle_waits(1);
    turn("all done");
    fake.set_settling(false);

    assert_eq!(handle.wait_for_idle(), RunnerOutcome::completed("all done"));
}

#[test]
fn given_an_idle_child_when_steered_then_a_tracked_turn_starts_instead_of_queueing() {
    let fake = FakeSession::new("child-session-1");
    fake.set_last_text("previous result");
    let handle = InProcessChildHandle::restored("task-1", fake.clone());
    handle.steer_turn("change direction", None).expect("steer");
    fake.wait_prompt_calls(1);
    assert!(fake.steer_calls().is_empty());
    fake.set_last_text("new result");
    fake.resolve_prompt();
    assert_eq!(
        handle.wait_for_idle(),
        RunnerOutcome::completed("new result")
    );
}

#[test]
fn given_a_session_reporting_a_run_when_steered_then_the_steer_joins_it() {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::restored("task-1", fake.clone());
    fake.set_streaming(Some(true));
    handle.steer_turn("join the run", None).expect("steer");
    assert_eq!(fake.steer_calls(), vec!["join the run".to_string()]);
    assert_eq!(fake.prompt_calls(), 0);
}

#[test]
fn given_a_session_reporting_a_run_when_followed_up_then_the_follow_up_joins_it() {
    let fake = FakeSession::new("child-session-1");
    let handle = InProcessChildHandle::restored("task-1", fake.clone());
    fake.set_streaming(Some(true));
    handle.follow_up_turn("more context").expect("follow up");
    assert_eq!(fake.follow_up_calls(), vec!["more context".to_string()]);
    assert_eq!(fake.prompt_calls(), 0);
}
