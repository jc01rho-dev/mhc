//! senpi#4085: trailing-continuation reads over a branch. Pure counterparts of
//! 4085-goal-limit-wait-survives-restart.test.ts (the handler-level cases live in delivery.rs tests).

use super::*;
use maho_ai::types::{
    ProviderDiagnostic, ProviderDiagnosticCategory, ProviderDiagnosticEvidence, StopReason,
};

fn entry(kind: &str, data: serde_json::Value) -> maho_ext_api::SessionEntry {
    maho_ext_api::SessionEntry {
        id: String::new(),
        parent_id: None,
        timestamp: String::new(),
        kind: kind.into(),
        data,
    }
}

fn user_entry() -> maho_ext_api::SessionEntry {
    entry("message", serde_json::json!({"message":{"role":"user"}}))
}

fn continuation_entry() -> maho_ext_api::SessionEntry {
    entry(
        "custom_message",
        serde_json::json!({"customType": crate::lifecycle_helpers::GOAL_CONTINUATION_MESSAGE_TYPE}),
    )
}

#[derive(Clone, Copy)]
enum Answer {
    RateLimit,
    StatusOnly429,
    Outage,
    Served,
}

fn wake(answers: &[Answer]) -> Vec<maho_ext_api::SessionEntry> {
    let mut entries = vec![continuation_entry()];
    for answer in answers {
        entries.push(answer_entry(*answer));
    }
    entries
}

fn wakes(count: usize, answers: &[Answer]) -> Vec<maho_ext_api::SessionEntry> {
    (0..count).flat_map(|_| wake(answers)).collect()
}

fn answer_entry(answer: Answer) -> maho_ext_api::SessionEntry {
    let mut message = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    match answer {
        Answer::Served => {
            message.stop_reason = StopReason::Stop;
        }
        Answer::RateLimit | Answer::StatusOnly429 | Answer::Outage => {
            message.stop_reason = StopReason::Error;
            message.error_message = Some("refused".into());
            let (category, http_status) = match answer {
                Answer::RateLimit => (ProviderDiagnosticCategory::RateLimit, Some(429)),
                Answer::StatusOnly429 => (ProviderDiagnosticCategory::Unknown, Some(429)),
                Answer::Outage => (ProviderDiagnosticCategory::ProviderUnavailable, Some(503)),
                Answer::Served => unreachable!(),
            };
            message.provider_diagnostic = Some(ProviderDiagnostic {
                category,
                http_status,
                code: None,
                evidence: ProviderDiagnosticEvidence::StructuredCode,
                resets_at: None,
                account_pool: None,
            });
        }
    }
    let value = serde_json::to_value(&message).expect("assistant fixture");
    entry("message", serde_json::json!({"message": value}))
}

#[test]
fn history_counter_resets_only_at_real_user_message() {
    // Moved from index.rs (`count_trailing_goal_continuation_entries`): the `counted` half of the
    // trailing read keeps the same reset rules.
    let mut entries = vec![
        continuation_entry(),
        user_entry(),
        continuation_entry(),
        entry(
            "message",
            serde_json::json!({"message":{"role":"assistant"}}),
        ),
        entry("custom_message", serde_json::json!({"customType":"notice"})),
        continuation_entry(),
    ];
    assert_eq!(read_trailing_goal_continuations(&entries).counted, 2);
    entries.push(user_entry());
    assert_eq!(read_trailing_goal_continuations(&entries).counted, 0);
    assert_eq!(
        read_trailing_goal_continuations(&[]),
        TrailingGoalContinuations::default()
    );
}

#[test]
fn refused_wakes_are_not_counted_and_the_newest_decides_the_limit_wait() {
    let refused = wakes(12, &[Answer::RateLimit]);
    let mut entries = vec![user_entry()];
    entries.extend(refused);
    let trailing = read_trailing_goal_continuations(&entries);
    assert_eq!(trailing.counted, 0);
    assert!(trailing.waiting_out_limit);

    // The newest wake ran: it is counted, and the wait is no longer a limit wait.
    let mut entries = wakes(3, &[Answer::RateLimit]);
    entries.extend(wake(&[Answer::Served]));
    let trailing = read_trailing_goal_continuations(&entries);
    assert_eq!(trailing.counted, 1);
    assert!(!trailing.waiting_out_limit);
}

#[test]
fn refusal_kind_table() {
    // "status-only 429": a bare 429 diagnostic is still a limit.
    let status_only = wakes(12, &[Answer::StatusOnly429]);
    let trailing = read_trailing_goal_continuations(&status_only);
    assert_eq!(trailing.counted, 0);
    assert!(trailing.waiting_out_limit);

    // A ladder outage-then-limit: the last answer (the limit) decides, so the wake is not counted.
    let ladder = wakes(12, &[Answer::Outage, Answer::RateLimit]);
    let trailing = read_trailing_goal_continuations(&ladder);
    assert_eq!(trailing.counted, 0);
    assert!(trailing.waiting_out_limit);

    // An outage alone is a real (counted) turn failure, not a limit wait.
    let outage = wakes(12, &[Answer::Outage]);
    let trailing = read_trailing_goal_continuations(&outage);
    assert_eq!(trailing.counted, 12);
    assert!(!trailing.waiting_out_limit);
}

#[test]
fn outage_that_ended_a_mixed_ladder_is_counted() {
    // #6405 / 83b8fc2bb9: the branch is scanned backwards, so turn[0] is the LAST answer of the
    // ladder; a ladder that ended in an outage counts even though an earlier rung hit a limit.
    let mixed = wakes(12, &[Answer::RateLimit, Answer::Outage]);
    let trailing = read_trailing_goal_continuations(&mixed);
    assert_eq!(trailing.counted, 12);
    assert!(!trailing.waiting_out_limit);
    // Only the answer that ended the fallback ladder decides: a limit refusal before an outage on the
    // same turn is not a limit wait (senpi 83b8fc2bb9).
    let ladder = wake(&[Answer::RateLimit, Answer::Outage]);
    assert_eq!(
        read_trailing_goal_continuations(&ladder),
        TrailingGoalContinuations {
            counted: 1,
            waiting_out_limit: false,
        }
    );
}

#[test]
fn served_wakes_before_refused_wakes_are_counted() {
    // "still holds back a flood of wakes that ran, whatever was refused after them" (4085):
    // served wakes in older positions stay counted even under a refused newest wake.
    let cap = usize::try_from(crate::continuation::GOAL_CONTINUATION_CAP).unwrap();
    let mut entries = wakes(cap, &[Answer::Served]);
    entries.extend(wakes(12, &[Answer::RateLimit]));
    let trailing = read_trailing_goal_continuations(&entries);
    assert_eq!(trailing.counted, crate::continuation::GOAL_CONTINUATION_CAP);
    assert!(trailing.waiting_out_limit);
}

#[test]
fn a_run_that_ended_on_a_provider_error_is_read_with_its_attempts() {
    // senpi#7449: a restart reads the newest run's failure so it can wait that run's backoff out.
    let mut entries = vec![user_entry()];
    entries.extend(wakes(3, &[Answer::RateLimit]));
    let trailing = read_trailing_provider_failure(&entries).expect("three failed runs");
    assert_eq!(trailing.attempts, 3);
    assert_eq!(trailing.failure.stop_reason, StopReason::Error);
}

/// A run that produced an answer has not failed, so nothing is re-armed.
#[test]
fn a_run_that_was_served_arms_no_retry() {
    let mut entries = vec![user_entry()];
    entries.extend(wakes(1, &[Answer::RateLimit]));
    entries.extend(wakes(1, &[Answer::Served]));
    assert_eq!(read_trailing_provider_failure(&entries), None);
}

/// The run ends at the last real user message: a failure older than a served turn is not re-armed.
#[test]
fn an_older_failure_behind_a_served_turn_arms_no_retry() {
    let mut entries = wakes(1, &[Answer::RateLimit]);
    entries.push(user_entry());
    entries.extend(wakes(1, &[Answer::Served]));
    assert_eq!(read_trailing_provider_failure(&entries), None);
    // And a branch whose newest run failed but whose run before it was served counts only the newest.
    let mut entries = wakes(1, &[Answer::Served]);
    entries.extend(wakes(2, &[Answer::RateLimit]));
    assert_eq!(
        read_trailing_provider_failure(&entries)
            .expect("two failed runs")
            .attempts,
        2
    );
    assert_eq!(read_trailing_provider_failure(&[]), None);
}

/// A branch that opens on a failed answer still counts that run: the walk reaches one step past the oldest entry,
/// so the oldest run is not silently dropped (senpi#7449).
#[test]
fn the_oldest_run_of_a_branch_counts_too() {
    // No leading user message: the run starts at the branch's first entry.
    let entries = wakes(2, &[Answer::RateLimit]);
    let trailing = read_trailing_provider_failure(&entries).expect("a failed branch");
    assert_eq!(trailing.attempts, 2);
    assert_eq!(trailing.failure.stop_reason, StopReason::Error);
}

/// A branch whose very first entry is a failed assistant (no leading continuation) still counts that run
/// through the `index == -1` sentinel step, rather than dropping it (senpi#7449 review F13).
#[test]
fn a_branch_opening_on_a_failed_assistant_counts_through_the_sentinel() {
    let entries = vec![answer_entry(Answer::RateLimit)];
    let trailing = read_trailing_provider_failure(&entries).expect("a failed branch");
    assert_eq!(trailing.attempts, 1);
    assert_eq!(trailing.failure.stop_reason, StopReason::Error);
}
