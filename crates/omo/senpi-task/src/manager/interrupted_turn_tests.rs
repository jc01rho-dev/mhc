//! `manager/interrupted-turn-blocker.test.ts` (#11856 rows).

use std::io::Write;
use std::path::PathBuf;

use serde_json::{Value, json};

use super::{session_tail_needs_continuation, session_tail_work_evidence};
use crate::runners::async_work_hold::PendingWorkEvidence;

fn transcript(dir: &tempfile::TempDir, entries: &[Value]) -> PathBuf {
    let path = dir.path().join("session.jsonl");
    let mut file = std::fs::File::create(&path).expect("create transcript");
    for entry in entries {
        writeln!(file, "{entry}").expect("write transcript row");
    }
    path
}

fn aborted_turn() -> Vec<Value> {
    vec![
        json!({ "type": "message", "message": { "role": "user", "content": "do the work" } }),
        json!({
            "type": "message",
            "message": { "role": "assistant", "content": [{ "type": "text", "text": "" }], "stopReason": "aborted" }
        }),
    ]
}

// #11856: a graceful quit appends the engine's lifecycle ledger rows after the aborted turn. They are
// bookkeeping, so a reopened child must still be continued instead of settling with no output.
// The `sessionTailContinuationBlocker` half of the upstream case has no Rust counterpart (senpi#3266
// was never ported), and the "unknown custom row keeps the tail undecided" case is not carried: this
// reader skips every non-message row by design, which predates the v5.1.90..v5.1.101 range.
#[test]
fn given_an_aborted_turn_followed_by_engine_lifecycle_rows_then_the_turn_still_needs_continuation()
{
    for custom_type in ["session-lifecycle", "work-custody", "child-lifecycle"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut entries = aborted_turn();
        entries.push(json!({ "type": "custom", "customType": custom_type, "data": {} }));
        entries.push(json!({ "type": "custom", "customType": custom_type, "data": {} }));

        let path = transcript(&dir, &entries);

        assert!(session_tail_needs_continuation(&path), "{custom_type}");
    }
}

#[test]
fn given_a_completed_turn_followed_by_engine_lifecycle_rows_then_no_continuation_is_needed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = transcript(
        &dir,
        &[
            json!({ "type": "message", "message": { "role": "user", "content": "do the work" } }),
            json!({
                "type": "message",
                "message": { "role": "assistant", "content": [{ "type": "text", "text": "done" }], "stopReason": "stop" }
            }),
            json!({ "type": "custom", "customType": "session-lifecycle", "data": {} }),
            json!({ "type": "custom", "customType": "work-custody", "data": {} }),
        ],
    );

    assert!(!session_tail_needs_continuation(&path));
}

fn lifecycle_row(work: bool) -> Value {
    let background = if work {
        json!([{ "source": "monitor", "activeCount": 1, "items": [{ "id": "m1", "description": "build" }] }])
    } else {
        json!([])
    };
    json!({
        "type": "custom",
        "customType": "session-lifecycle",
        "data": { "state": "idle", "waitingOn": { "background": background, "children": 0 } }
    })
}

fn answer() -> Value {
    json!({
        "type": "message",
        "message": { "role": "assistant", "content": [{ "type": "text", "text": "still watching" }], "stopReason": "stop" }
    })
}

/// #10487: the engine's lifecycle rows written after the last message say whether that message was
/// a turn held on the child's own work.
#[test]
fn given_lifecycle_rows_after_the_last_message_then_pending_work_in_any_of_them_is_the_evidence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pending = |work: bool| match session_tail_work_evidence(&transcript(
        &dir,
        &[answer(), lifecycle_row(true), lifecycle_row(work)],
    )) {
        PendingWorkEvidence::Pending(found) => Some(found.sources[0].labels.clone()),
        _ => None,
    };

    assert_eq!(pending(true), Some(vec!["build".to_string()]));
    // The latest row says nothing is pending, but an earlier one after the same answer named work.
    assert_eq!(pending(false), Some(vec!["build".to_string()]));
}

#[test]
fn given_no_pending_work_or_no_lifecycle_row_after_the_last_message_then_the_answer_is_not_held() {
    let dir = tempfile::tempdir().expect("tempdir");

    assert_eq!(
        session_tail_work_evidence(&transcript(&dir, &[answer(), lifecycle_row(false)])),
        PendingWorkEvidence::NonePending
    );
    assert_eq!(
        session_tail_work_evidence(&transcript(&dir, &[answer()])),
        PendingWorkEvidence::Unrecorded
    );
    // A lifecycle row before the last message belongs to an earlier turn.
    assert_eq!(
        session_tail_work_evidence(&transcript(&dir, &[lifecycle_row(true), answer()])),
        PendingWorkEvidence::Unrecorded
    );
    assert_eq!(
        session_tail_work_evidence(&dir.path().join("missing.jsonl")),
        PendingWorkEvidence::Unrecorded
    );
}
