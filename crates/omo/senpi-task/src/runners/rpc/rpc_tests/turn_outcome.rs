use pretty_assertions::assert_eq;
use serde_json::{Value, json};

use crate::runners::rpc::turn_outcome::{
    TurnLimitTracker, agent_end_outcome, exit_turn_outcome, extract_assistant_text,
    turn_limit_reset,
};
use crate::runners::types::{ChildExitFacts, ChildExitOutcome};
use crate::runners::{RunnerFailureKind, RunnerOutcome};

fn malformed_agent_end(overrides: Value) -> Value {
    let mut event = json!({ "type": "agent_end", "willRetry": false });
    if let (Some(target), Some(extra)) = (event.as_object_mut(), overrides.as_object()) {
        target.extend(extra.clone());
    }
    event
}

fn failure_kind(outcome: &RunnerOutcome) -> Option<RunnerFailureKind> {
    match outcome {
        RunnerOutcome::Error { failure, .. } => Some(failure.kind),
        _ => None,
    }
}

#[test]
fn absent_messages_degrade_to_terminal_error() {
    let outcome = agent_end_outcome(&malformed_agent_end(json!({})), None, None, None);
    assert!(matches!(outcome, RunnerOutcome::Error { .. }));
}

#[test]
fn non_array_messages_degrade_to_terminal_error() {
    let event = malformed_agent_end(json!({ "messages": { "role": "assistant" } }));
    let outcome = agent_end_outcome(&event, None, None, None);
    assert!(matches!(outcome, RunnerOutcome::Error { .. }));
}

#[test]
fn null_messages_with_fresh_observed_text_complete() {
    let event = malformed_agent_end(json!({ "messages": null }));
    let outcome = agent_end_outcome(&event, Some("old"), Some("fresh"), None);
    assert_eq!(outcome, RunnerOutcome::completed("fresh"));
}

#[test]
fn malformed_aborted_agent_end_keeps_abort_classification() {
    let event = malformed_agent_end(json!({ "aborted": true }));
    let outcome = agent_end_outcome(&event, None, None, None);
    assert_eq!(
        failure_kind(&outcome),
        Some(RunnerFailureKind::ChildTurnFailed)
    );
}

#[test]
fn assistant_text_prefers_the_last_assistant_message() {
    let event = malformed_agent_end(json!({ "messages": [
        { "role": "assistant", "content": [{ "type": "text", "text": "first" }] },
        { "role": "user", "content": [{ "type": "text", "text": "ignored" }] },
        { "role": "assistant", "content": [{ "type": "text", "text": "a" }, { "type": "image" }, { "type": "text", "text": "b" }] }
    ] }));
    assert_eq!(
        agent_end_outcome(&event, None, None, None),
        RunnerOutcome::completed("ab")
    );
    assert_eq!(
        extract_assistant_text(&json!({ "role": "user", "content": [] })),
        None
    );
}

#[test]
fn error_stop_reason_is_a_turn_failure_with_the_error_message() {
    let event = malformed_agent_end(json!({ "messages": [
        { "role": "assistant", "content": [], "stopReason": "error", "errorMessage": "boom" }
    ] }));
    assert_eq!(
        agent_end_outcome(&event, None, None, None),
        RunnerOutcome::error(RunnerFailureKind::ChildTurnFailed, "boom")
    );
}

#[test]
fn clean_exit_without_text_and_killed_exit_are_errors() {
    let clean = ChildExitOutcome::Clean {
        facts: ChildExitFacts::default(),
    };
    assert_eq!(
        exit_turn_outcome(&clean, Some("done")),
        RunnerOutcome::completed("done")
    );
    assert_eq!(
        failure_kind(&exit_turn_outcome(&clean, None)),
        Some(RunnerFailureKind::ChildTurnFailed)
    );
    let killed = ChildExitOutcome::Killed {
        facts: ChildExitFacts {
            pid: Some(7),
            signal: Some("SIGKILL".to_string()),
            ..ChildExitFacts::default()
        },
    };
    let RunnerOutcome::Error { failure, killed } = exit_turn_outcome(&killed, Some("partial"))
    else {
        panic!("killed exit must be an error");
    };
    assert_eq!(failure.kind, RunnerFailureKind::ChildPromptFailed);
    assert!(killed);
    assert_eq!(failure.exit.as_ref().map(|exit| exit.kind), Some("killed"));
    assert_eq!(
        failure
            .exit
            .as_ref()
            .and_then(|exit| exit.signal.as_deref()),
        Some("SIGKILL")
    );
    assert_eq!(failure.exit.as_ref().and_then(|exit| exit.code), None);
    assert!(failure.message.contains("SIGKILL"), "{}", failure.message);
}

#[test]
fn clean_process_exit_without_output_carries_confirmation_facts() {
    let exit = ChildExitOutcome::Clean {
        facts: ChildExitFacts {
            pid: Some(7),
            code: Some(0),
            ..Default::default()
        },
    };
    let RunnerOutcome::Error { failure, .. } = exit_turn_outcome(&exit, None) else {
        panic!("missing output must fail");
    };
    let facts = failure.exit.expect("process exit facts");
    assert_eq!(facts.kind, "clean");
    assert_eq!(facts.code, Some(0));
    assert_eq!(facts.signal, None);
}

fn limited_message(error_message: &str) -> serde_json::Value {
    json!({
        "role": "assistant", "stopReason": "error", "provider": "gateway", "model": "opus",
        "timestamp": 7, "errorMessage": error_message,
        "errorCause": {"type": "usage_limit", "scope": "model"}
    })
}

#[test]
fn a_model_limit_keeps_the_reset_clock_its_turn_end_carried() {
    let reset = turn_limit_reset(&limited_message("Opus weekly limit reached, resets 3pm."))
        .expect("reset clock");
    let event = json!({"type": "agent_end", "messages": [limited_message("gateway/opus hit its usage limit")]});

    let outcome = agent_end_outcome(&event, None, None, Some(&reset));

    assert_eq!(
        outcome,
        RunnerOutcome::error(
            RunnerFailureKind::ChildTurnFailed,
            "gateway/opus hit its usage limit (resets 3pm)"
        )
    );
}

#[test]
fn a_reset_clock_belongs_to_the_same_turn_of_the_same_model() {
    let reset = turn_limit_reset(&limited_message("Opus weekly limit reached, resets 3pm."))
        .expect("reset clock");
    let explanation = "gateway/opus hit its usage limit";
    for (key, value) in [
        ("provider", json!("other")),
        ("model", json!("sonnet")),
        ("timestamp", json!(8)),
        (
            "errorCause",
            json!({"type": "usage_limit", "scope": "account"}),
        ),
    ] {
        let mut message = limited_message(explanation);
        message[key] = value;
        let event = json!({"type": "agent_end", "messages": [message]});
        assert_eq!(
            agent_end_outcome(&event, None, None, Some(&reset)),
            RunnerOutcome::error(RunnerFailureKind::ChildTurnFailed, explanation),
            "{key}"
        );
    }
}

#[test]
fn a_limit_clock_lasts_from_its_turn_end_to_the_next_start() {
    let turn_end = json!({
        "type": "turn_end",
        "message": limited_message("Opus weekly limit reached, resets 3pm.")
    });
    let mut tracker = TurnLimitTracker::default();
    tracker.observe(&turn_end);
    tracker.observe(&json!({"type": "message_end"}));
    assert!(tracker.take().is_some());
    assert!(tracker.take().is_none());
    for next in ["agent_start", "turn_start", "agent_idle", "turn_end"] {
        tracker.observe(&turn_end);
        tracker.observe(&json!({"type": next}));
        assert!(tracker.take().is_none(), "{next}");
    }
}

#[test]
fn a_reset_clock_never_rewrites_another_explanation() {
    let reset = turn_limit_reset(&limited_message("Opus weekly limit reached, resets 15:30"))
        .expect("reset clock");
    let event =
        json!({"type": "agent_end", "messages": [limited_message("Add credits to continue")]});

    let outcome = agent_end_outcome(&event, None, None, Some(&reset));

    assert_eq!(
        outcome,
        RunnerOutcome::error(
            RunnerFailureKind::ChildTurnFailed,
            "Add credits to continue"
        )
    );
}
