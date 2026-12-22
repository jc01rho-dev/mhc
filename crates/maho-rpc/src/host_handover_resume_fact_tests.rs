//! Tests of the senpi#7609 classifier (upstream `host-handover-resume-fact.test.ts`): the "what counts as work" table,
//! the session file's tail, the loop sidecar, the scheduled prompts and a watch's classifier.
use super::*;
use maho_core::schedule::store::{NewScheduledJob, create_scheduled_job};
use serde_json::json;

const ID: &str = "76090000-0000-4000-8000-0000000000aa";

fn merged(base: Value, over: Value) -> Value {
    let (Value::Object(mut fields), Value::Object(replacements)) = (base, over) else {
        panic!("a record and its replacements are JSON objects");
    };
    fields.extend(replacements);
    Value::Object(fields)
}

/// A `session-lifecycle` record of a root session; `over` replaces any field.
fn lifecycle(session_id: &str, seq: u64, over: Value) -> Value {
    let data = merged(
        json!({
            "sessionId": session_id, "state": "done", "seq": seq, "epoch": 1, "epochOrigin": "human",
            "humanInputRevision": 1, "selfSettleEligible": true, "runPaused": false,
            "since": "2026-11-29T00:00:00.000Z", "role": "root", "rootSessionId": session_id,
            "persisted": true, "runActive": false, "epochSealed": true,
            "waitingOn": {"children": 0, "background": [], "human": []}
        }),
        over,
    );
    json!({"customType": "session-lifecycle", "data": data})
}

fn hold_added(key: &str, kind: &str) -> Value {
    json!({
        "customType": "session-hold",
        "data": {"op": "add", "kind": kind, "key": key, "pauseSeq": 1, "at": "2026-11-29T00:00:00.000Z"}
    })
}

fn hold_released(key: &str) -> Value {
    json!({
        "customType": "session-hold",
        "data": {"op": "release", "keys": [key], "observedSeq": 1, "cause": "input", "at": "2026-11-29T00:00:01.000Z"}
    })
}

fn notice(notice_id: &str) -> Value {
    json!({
        "customType": "session-notice",
        "data": {
            "noticeId": notice_id, "producer": "monitor", "pauseSeq": 1, "at": "2026-11-29T00:00:00.000Z",
            "heldCount": 1, "text": "held", "action": "resume_session"
        }
    })
}

fn notices_consumed(notice_ids: &[&str]) -> Value {
    json!({"customType": "session-notices-consumed", "data": {"noticeIds": notice_ids, "pauseSeq": 1}})
}

fn custom_line(record: &Value, index: usize) -> String {
    let parent = if index == 0 {
        Value::Null
    } else {
        json!(format!("e{:07x}", index - 1))
    };
    format!(
        "{}\n",
        json!({
            "type": "custom",
            "customType": record["customType"],
            "data": record["data"],
            "id": format!("e{index:07x}"),
            "parentId": parent,
            "timestamp": "2026-11-29T00:00:00.000Z",
        })
    )
}

fn write_session_file(path: &Path, session_id: &str, records: &[Value]) {
    let header = format!(
        "{}\n",
        json!({"type": "session", "version": 3, "id": session_id, "timestamp": "1970-01-01T00:00:00.000Z", "cwd": "/"})
    );
    let body: String = records
        .iter()
        .enumerate()
        .map(|(index, record)| custom_line(record, index))
        .collect();
    std::fs::write(path, header + &body).unwrap();
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn write_loop_sidecar(session_path: &Path, body: &str) {
    let base = session_path
        .parent()
        .unwrap()
        .join("extensions")
        .join("loop");
    std::fs::create_dir_all(&base).unwrap();
    let name = maho_core::session_sidecar_store::encoded_session_id(ID);
    std::fs::write(base.join(format!("{name}.json")), body).unwrap();
}

fn schedule_prompt(agent_dir: &Path, session_id: &str) {
    create_scheduled_job(
        &schedule_dir(agent_dir),
        NewScheduledJob {
            session_id: session_id.to_owned(),
            session_file: None,
            cwd: "/".to_owned(),
            prompt: "check the deploy".to_owned(),
            due_at: 1_900_000_000_000,
            every_ms: None,
            permissions: Default::default(),
        },
        1_800_000_000_000,
    )
    .unwrap();
}

/// The facts of a park whose newest lifecycle record is the default `done` one with `over` replaced; `None` is a
/// session file with no readable record.
fn facts(over: Option<Value>) -> ResumeFacts {
    ResumeFacts {
        tail: TailFacts {
            record: over.and_then(|over| read_lifecycle_record(&lifecycle(ID, 2, over)["data"])),
            ..TailFacts::default()
        },
        ..ResumeFacts::default()
    }
}

fn in_state(state: &str) -> Option<Value> {
    Some(json!({"state": state}))
}

fn held_by(mut facts: ResumeFacts, holds: &[(&str, &str)]) -> ResumeFacts {
    facts.tail.holds = holds
        .iter()
        .map(|(key, kind)| ((*key).to_owned(), (*kind).to_owned()))
        .collect();
    facts
}

/// One case per row of the senpi#7609 "What counts as work" table, in its order, then the rows that stay parked.
fn rows() -> Vec<(&'static str, ResumeFacts, bool)> {
    let human = |kind: &str| {
        json!({
            "kind": kind, "originSessionId": ID, "requestId": format!("{kind}-1"), "revision": 1,
            "since": "2026-11-29T00:00:00.000Z"
        })
    };
    let waits = |over: Value| {
        let waiting_on = merged(json!({"children": 0, "background": [], "human": []}), over);
        json!({"waitingOn": waiting_on})
    };
    let unattended = [("unattended", "unattended")];
    let mut unconsumed_notice = held_by(facts(in_state("held")), &unattended);
    unconsumed_notice.tail.unconsumed_notices = 1;
    vec![
        ("no lifecycle record", facts(None), true),
        (
            "a run active in an unsealed epoch",
            facts(Some(
                json!({"state": "done", "runActive": true, "epochSealed": false}),
            )),
            true,
        ),
        (
            "an interrupted record",
            facts(Some(json!({"interrupted": true}))),
            true,
        ),
        (
            "a cut run waiting for its person",
            facts(Some(merged(
                json!({"state": "waiting_human"}),
                waits(json!({"human": [human("interrupted_run")]})),
            ))),
            true,
        ),
        (
            "a child wait",
            facts(Some(merged(
                json!({"state": "done"}),
                waits(json!({"children": 1})),
            ))),
            true,
        ),
        (
            "a held record that carries a background wait",
            held_by(
                facts(Some(merged(
                    json!({"state": "held"}),
                    waits(json!({"background": [{"source": "monitor", "activeCount": 1}]})),
                ))),
                &unattended,
            ),
            true,
        ),
        ("state running", facts(in_state("running")), true),
        (
            "state waiting_children",
            facts(in_state("waiting_children")),
            true,
        ),
        (
            "state waiting_background",
            facts(in_state("waiting_background")),
            true,
        ),
        ("a notice not consumed", unconsumed_notice, true),
        (
            "a held record no hold explains",
            facts(in_state("held")),
            true,
        ),
        (
            "a loop not ended",
            ResumeFacts {
                loop_active: true,
                ..facts(in_state("done"))
            },
            true,
        ),
        (
            "a pending scheduled prompt",
            ResumeFacts {
                prompt_scheduled: true,
                ..facts(in_state("done"))
            },
            true,
        ),
        (
            "held by an unattended open",
            held_by(facts(in_state("held")), &unattended),
            false,
        ),
        (
            "held by a close",
            held_by(facts(in_state("held")), &[("closing", "unattended")]),
            false,
        ),
        // senpi#8551: a handoff drain holds every open session, idle ones too.
        (
            "held by a handoff drain",
            held_by(facts(in_state("held")), &[("host-drain", "unattended")]),
            false,
        ),
        (
            "waiting on a question only",
            facts(Some(merged(
                json!({"state": "waiting_human"}),
                waits(json!({"human": [human("question")]})),
            ))),
            false,
        ),
        ("paused", facts(in_state("paused")), false),
        ("done", facts(in_state("done")), false),
        ("failed", facts(in_state("failed")), false),
        ("cancelled", facts(in_state("cancelled")), false),
    ]
}

#[test]
fn every_row_of_the_what_counts_as_work_table_decides_as_senpi_does() {
    for (name, case, resume) in rows() {
        assert_eq!(lifecycle_needs_resume(&case), resume, "{name}");
    }
}

#[test]
fn the_tail_takes_the_newest_record_folds_holds_and_notices_and_ignores_other_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    write_session_file(
        &path,
        ID,
        &[
            lifecycle(ID, 3, json!({"state": "held"})),
            lifecycle(ID, 2, json!({"state": "running"})),
            lifecycle("another-session", 9, json!({"state": "running"})),
            hold_added("host-drain", "unattended"),
            hold_released("host-drain"),
            hold_added("unattended", "unattended"),
            notice("n-1"),
            notice("n-2"),
            notices_consumed(&["n-1", "n-2"]),
        ],
    );
    let tail = read_tail_facts(text(&path), ID).unwrap();
    assert_eq!(
        tail.record.map(|record| record["seq"].clone()),
        Some(json!(3))
    );
    // The hold's kind is its text, not its JSON spelling with the quotes.
    assert_eq!(
        tail.holds,
        BTreeMap::from([("unattended".to_owned(), "unattended".to_owned())])
    );
    assert_eq!(tail.unconsumed_notices, 0);
}

#[test]
fn a_session_held_by_an_unattended_hold_is_idle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    write_session_file(
        &path,
        ID,
        &[
            lifecycle(ID, 2, json!({"state": "held"})),
            hold_added("unattended", "unattended"),
        ],
    );
    let tail = read_tail_facts(text(&path), ID).unwrap();
    assert!(!lifecycle_needs_resume(&ResumeFacts {
        tail,
        ..ResumeFacts::default()
    }));
}

#[test]
fn a_notice_the_window_holds_and_does_not_consume_is_counted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    write_session_file(
        &path,
        ID,
        &[
            lifecycle(ID, 2, json!({})),
            notice("n-1"),
            notice("n-2"),
            notices_consumed(&["n-1"]),
        ],
    );
    assert_eq!(
        read_tail_facts(text(&path), ID).unwrap().unconsumed_notices,
        1
    );
}

#[test]
fn a_record_just_outside_the_window_is_not_seen_so_the_session_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let filler =
        json!({"customType": "filler", "data": "x".repeat(RESUME_FACT_WINDOW_BYTES as usize)});
    write_session_file(&path, ID, &[lifecycle(ID, 2, json!({})), filler]);
    let tail = read_tail_facts(text(&path), ID).unwrap();
    assert!(tail.record.is_none());
    assert!(lifecycle_needs_resume(&ResumeFacts {
        tail,
        ..ResumeFacts::default()
    }));
}

#[test]
fn the_line_the_window_starts_inside_is_dropped_and_every_whole_line_after_it_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let cut = lifecycle(
        ID,
        5,
        json!({"state": "running", "pad": "y".repeat(10_000)}),
    );
    let last = custom_line(&lifecycle(ID, 2, json!({})), 2);
    let filler_base = custom_line(&json!({"customType": "filler", "data": ""}), 1).len();
    // The window starts 1,000 bytes before the end of the cut record's line.
    let filler_length = RESUME_FACT_WINDOW_BYTES as usize - 1_000 - last.len() - filler_base;
    write_session_file(
        &path,
        ID,
        &[
            cut,
            json!({"customType": "filler", "data": "x".repeat(filler_length)}),
            lifecycle(ID, 2, json!({})),
        ],
    );
    let record = read_tail_facts(text(&path), ID).unwrap().record.unwrap();
    assert_eq!(record["seq"], json!(2));
    assert_eq!(record["state"], json!("done"));
}

#[test]
fn a_lifecycle_record_of_the_session_it_cannot_read_is_no_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    write_session_file(
        &path,
        ID,
        &[
            lifecycle(ID, 2, json!({})),
            json!({"customType": "session-lifecycle", "data": {"sessionId": ID}}),
        ],
    );
    assert!(read_tail_facts(text(&path), ID).unwrap().record.is_none());
}

#[test]
fn a_line_a_crash_cut_short_leaves_the_session_unproven_idle() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    write_session_file(&path, ID, &[lifecycle(ID, 2, json!({}))]);
    let settled = read_tail_facts(text(&path), ID).unwrap();
    assert!(!lifecycle_needs_resume(&ResumeFacts {
        tail: settled,
        ..ResumeFacts::default()
    }));
    // The host died while writing the record that would have said the session ran again.
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(br#"{"type":"custom","customType":"session-lifecycle","data":{"sessionId":""#)
        .unwrap();
    let tail = read_tail_facts(text(&path), ID).unwrap();
    assert!(tail.record.is_none());
    assert!(lifecycle_needs_resume(&ResumeFacts {
        tail,
        ..ResumeFacts::default()
    }));
}

#[test]
fn a_loop_that_has_not_ended_is_active_and_a_missing_or_ended_one_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    assert!(!loop_active(text(&path), ID).unwrap());
    write_loop_sidecar(&path, r#"{"entries":{"a":{"phase":"ended"}}}"#);
    assert!(!loop_active(text(&path), ID).unwrap());
    write_loop_sidecar(
        &path,
        r#"{"entries":{"a":{"phase":"ended"},"b":{"phase":"waiting"}}}"#,
    );
    assert!(loop_active(text(&path), ID).unwrap());
}

#[test]
fn a_loop_sidecar_that_cannot_be_read_is_an_error_never_an_idle_loop() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    for body in ["{not json", "[]", r#"{"updatedAt":1}"#, r#"{"entries":[]}"#] {
        write_loop_sidecar(&path, body);
        let error = loop_active(text(&path), ID).expect_err(body);
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{body}");
    }
}

#[test]
fn a_pending_scheduled_prompt_names_its_session_and_an_unreadable_record_fails_the_listing() {
    let agent = tempfile::tempdir().unwrap();
    assert_eq!(pending_prompt_sessions(agent.path()), Ok(BTreeSet::new()));
    schedule_prompt(agent.path(), ID);
    assert_eq!(
        pending_prompt_sessions(agent.path()),
        Ok(BTreeSet::from([ID.to_owned()]))
    );
    let pending = schedule_dir(agent.path()).join("pending");
    std::fs::write(pending.join("sch_000000000000.json"), "{not json").unwrap();
    let error = pending_prompt_sessions(agent.path())
        .expect_err("a record it cannot read fails the whole listing");
    assert!(error.contains("sch_000000000000.json"), "{error}");
}

#[test]
fn a_park_whose_file_or_id_is_unknown_resumes_and_a_settled_one_does_not() {
    let agent = tempfile::tempdir().unwrap();
    let mut classify = ParkClassifier::new(Some(agent.path()));
    let missing = agent.path().join("missing.jsonl");
    assert!(matches!(
        classify.classify(text(&missing), Some(ID), "missing"),
        ParkClassification::Unclassified(_)
    ));
    let path = agent.path().join("s.jsonl");
    write_session_file(&path, ID, &[lifecycle(ID, 2, json!({}))]);
    assert!(matches!(
        classify.classify(text(&path), None, "no id"),
        ParkClassification::Unclassified(_)
    ));
    assert_eq!(
        classify.classify(text(&path), Some(ID), "settled"),
        ParkClassification::NoWork
    );
}

#[test]
fn a_loop_that_has_not_ended_is_work_and_an_unreadable_loop_is_unclassified() {
    let agent = tempfile::tempdir().unwrap();
    let path = agent.path().join("s.jsonl");
    write_session_file(&path, ID, &[lifecycle(ID, 2, json!({}))]);
    let mut classify = ParkClassifier::new(Some(agent.path()));
    write_loop_sidecar(&path, r#"{"entries":{"a":{"phase":"ended"}}}"#);
    assert_eq!(
        classify.classify(text(&path), Some(ID), "ended"),
        ParkClassification::NoWork
    );
    write_loop_sidecar(&path, r#"{"entries":{"a":{"phase":"waiting"}}}"#);
    assert_eq!(
        classify.classify(text(&path), Some(ID), "waiting"),
        ParkClassification::Work
    );
    write_loop_sidecar(&path, "{not json");
    assert!(matches!(
        classify.classify(text(&path), Some(ID), "garbled"),
        ParkClassification::Unclassified(_)
    ));
    write_loop_sidecar(&path, r#"{"version":1}"#);
    assert!(matches!(
        classify.classify(text(&path), Some(ID), "no entries"),
        ParkClassification::Unclassified(_)
    ));
}

#[test]
fn a_scheduled_prompt_store_with_a_record_it_cannot_read_leaves_every_park_unclassified() {
    let agent = tempfile::tempdir().unwrap();
    let path = agent.path().join("s.jsonl");
    write_session_file(&path, ID, &[lifecycle(ID, 2, json!({}))]);
    let pending = schedule_dir(agent.path()).join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    std::fs::write(pending.join("sch_000000000000.json"), "{not json").unwrap();
    let mut classify = ParkClassifier::new(Some(agent.path()));
    assert!(matches!(
        classify.classify(text(&path), Some(ID), "any"),
        ParkClassification::Unclassified(_)
    ));
}

#[test]
fn a_classifier_without_an_agent_dir_proves_no_park_idle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    write_session_file(&path, ID, &[lifecycle(ID, 2, json!({}))]);
    let mut classify = ParkClassifier::new(None);
    assert!(matches!(
        classify.classify(text(&path), Some(ID), "any"),
        ParkClassification::Unclassified(_)
    ));
}

#[test]
fn a_pending_prompt_of_the_session_is_work_and_the_listing_is_taken_once_per_pass() {
    let agent = tempfile::tempdir().unwrap();
    let path = agent.path().join("s.jsonl");
    write_session_file(&path, ID, &[lifecycle(ID, 2, json!({}))]);
    schedule_prompt(agent.path(), "another-session");
    let mut classify = ParkClassifier::new(Some(agent.path()));
    // Another session's prompt is not this session's work.
    assert_eq!(
        classify.classify(text(&path), Some(ID), "first"),
        ParkClassification::NoWork
    );
    schedule_prompt(agent.path(), ID);
    // The pass that listed the store keeps its listing; the next pass lists it again.
    assert_eq!(
        classify.classify(text(&path), Some(ID), "same pass"),
        ParkClassification::NoWork
    );
    classify.begin_pass();
    assert_eq!(
        classify.classify(text(&path), Some(ID), "next pass"),
        ParkClassification::Work
    );
}

#[test]
fn a_verdict_is_kept_for_its_identity_and_a_new_identity_is_read_again() {
    let agent = tempfile::tempdir().unwrap();
    let path = agent.path().join("s.jsonl");
    write_session_file(&path, ID, &[lifecycle(ID, 2, json!({}))]);
    let mut classify = ParkClassifier::new(Some(agent.path()));
    assert!(classify.known("kept").is_none());
    assert_eq!(
        classify.classify(text(&path), Some(ID), "kept"),
        ParkClassification::NoWork
    );
    assert_eq!(classify.known("kept"), Some(&ParkClassification::NoWork));
    write_session_file(&path, ID, &[lifecycle(ID, 3, json!({"state": "running"}))]);
    assert_eq!(
        classify.classify(text(&path), Some(ID), "kept"),
        ParkClassification::NoWork
    );
    assert_eq!(
        classify.classify(text(&path), Some(ID), "rewritten"),
        ParkClassification::Work
    );
}
