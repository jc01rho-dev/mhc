#![allow(clippy::unwrap_used)]

use serde_json::json;
use std::fs;
use ulw_loop_core::domain_types::{UlwLoopItem, UlwLoopPlan};
use ulw_loop_core::plan_io::{read_steering_ledger_entries, read_ulw_loop_plan, write_plan};
use ulw_loop_core::steering_directive::apply_prompt;

fn item(id: &str) -> UlwLoopItem {
    UlwLoopItem {
        id: id.into(),
        title: id.into(),
        objective: format!("Do {id}"),
        status: "pending".into(),
        success_criteria: vec![],
        attempt: 0,
        created_at: "2026-05-23T00:00:00.000Z".into(),
        updated_at: "2026-05-23T00:00:00.000Z".into(),
        started_at: None,
        completed_at: None,
        failed_at: None,
        review_blocked_at: None,
        evidence: None,
        failure_reason: None,
        steering_status: None,
        superseded_by: None,
        supersedes: None,
        blocked_reason: None,
        blocker_signature: None,
        blocker_occurrence_count: None,
        required_external_decision: None,
        non_retriable: None,
        steering_evidence: None,
        steering_rationale: None,
    }
}

fn plan() -> UlwLoopPlan {
    UlwLoopPlan {
        version: 1,
        revision: Some(1),
        codex_goal_mode: None,
        brief: None,
        ledger_reset_revision: None,
        evidence_layout_version: None,
        goals_path: ".omo/ulw-loop/goals.json".into(),
        ledger_path: ".omo/ulw-loop/ledger.jsonl".into(),
        brief_path: ".omo/ulw-loop/brief.md".into(),
        created_at: "2026-05-23T00:00:00.000Z".into(),
        updated_at: "2026-05-23T00:00:00.000Z".into(),
        active_goal_id: None,
        goals: vec![item("G001")],
        codex_objective: None,
        codex_objective_aliases: None,
        acknowledged_driver_objectives: None,
        aggregate_completion: None,
        validation_batches: None,
    }
}

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    write_plan(d.path(), plan(), None).unwrap();
    d
}

#[test]
fn object_alias_and_array_directives_are_applied_in_process_with_the_prompt_source() {
    let d = repo();
    let add = |title: &str| {
        json!({"kind": "add_subgoal", "title": title, "objective": format!("Do {title}"),
            "evidence": "the user asked", "rationale": "more scope", "source": "agent"})
    };
    let prompt = format!(
        "Please adjust.\nOMO_ULW_LOOP_STEER: {}\nulw-loop steer: {}\nomo.ulw-loop.steer: {}\nthanks",
        add("Docs"),
        add("Bench"),
        json!([add("Lint"), add("Fmt")]),
    );

    let reports = apply_prompt(d.path(), None, &prompt).unwrap();

    assert_eq!(reports.len(), 3, "{reports:?}");
    for report in &reports {
        assert!(report.accepted, "{report:?}");
        assert!(!report.deduped, "{report:?}");
        assert!(report.rejected_reasons.is_empty(), "{report:?}");
    }
    let titles: Vec<String> = read_ulw_loop_plan(d.path(), None)
        .unwrap()
        .goals
        .iter()
        .map(|goal| goal.title.clone())
        .collect();
    for title in ["Docs", "Bench", "Lint", "Fmt"] {
        assert!(titles.iter().any(|t| t == title), "{title} in {titles:?}");
    }
    let sources: Vec<String> = read_steering_ledger_entries(d.path(), None)
        .iter()
        .filter(|entry| entry.kind == "steering_accepted")
        .filter_map(|entry| entry.steering.as_ref().map(|audit| audit.source.clone()))
        .collect();
    assert_eq!(sources.len(), 4, "{sources:?}");
    assert!(
        sources.iter().all(|source| source == "user_prompt_submit"),
        "{sources:?}"
    );
}

#[test]
fn a_retyped_directive_is_reported_as_already_applied() {
    let d = repo();
    let prompt = "OMO_ULW_LOOP_STEER: {\"kind\":\"add_subgoal\",\"title\":\"Docs\",\"objective\":\"Do Docs\",\"evidence\":\"asked\",\"rationale\":\"scope\"}";

    let first = apply_prompt(d.path(), None, prompt).unwrap();
    assert!(first[0].accepted, "{first:?}");
    assert!(!first[0].deduped, "{first:?}");
    let goals_after_first = read_ulw_loop_plan(d.path(), None).unwrap().goals.len();

    let second = apply_prompt(d.path(), None, prompt).unwrap();
    assert!(second[0].accepted, "{second:?}");
    assert!(second[0].deduped, "{second:?}");
    assert_eq!(
        read_ulw_loop_plan(d.path(), None).unwrap().goals.len(),
        goals_after_first
    );
}

#[test]
fn malformed_directive_is_reported_without_touching_the_plan() {
    let d = repo();
    let before = read_ulw_loop_plan(d.path(), None).unwrap().goals.len();

    let reports = apply_prompt(d.path(), None, "OMO_ULW_LOOP_STEER: {\"kind\": ").unwrap();

    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(!reports[0].accepted);
    assert!(
        reports[0]
            .rejected_reasons
            .join(" ")
            .contains("could not be parsed"),
        "{:?}",
        reports[0]
    );
    assert_eq!(
        read_ulw_loop_plan(d.path(), None).unwrap().goals.len(),
        before
    );
}

#[test]
fn a_later_directive_failure_keeps_the_reports_already_applied() {
    let d = repo();
    let blocked_revision = read_ulw_loop_plan(d.path(), None)
        .unwrap()
        .revision
        .unwrap_or(0)
        + 2;
    let revisions = d.path().join(".omo/ulw-loop/revisions");
    fs::create_dir_all(&revisions).unwrap();
    fs::write(
        revisions.join(format!("{blocked_revision:08}.json")),
        "{not json",
    )
    .unwrap();
    let prompt = concat!(
        "first\n",
        "OMO_ULW_LOOP_STEER: {\"kind\":\"add_subgoal\",\"title\":\"Docs\",\"objective\":\"Do Docs\",\"evidence\":\"asked\",\"rationale\":\"scope\"}\n",
        "OMO_ULW_LOOP_STEER: {\"kind\":\"add_subgoal\",\"title\":\"Bench\",\"objective\":\"Do Bench\",\"evidence\":\"asked\",\"rationale\":\"scope\"}",
    );

    let reports = apply_prompt(d.path(), None, prompt).unwrap();

    assert_eq!(reports.len(), 2, "{reports:?}");
    assert!(reports[0].accepted, "{reports:?}");
    assert!(!reports[1].accepted, "{reports:?}");
    let failure = reports[1].rejected_reasons.join(" ");
    assert!(failure.contains("Another writer published"), "{failure}");
    assert!(failure.contains("ULW_LOOP_PUBLISH_CONFLICT"), "{failure}");
    let titles: Vec<String> = read_ulw_loop_plan(d.path(), None)
        .unwrap()
        .goals
        .iter()
        .map(|goal| goal.title.clone())
        .collect();
    assert!(titles.iter().any(|title| title == "Docs"), "{titles:?}");
    assert!(!titles.iter().any(|title| title == "Bench"), "{titles:?}");
}

#[test]
fn a_directive_for_a_session_without_a_plan_is_plan_missing() {
    let d = tempfile::tempdir().unwrap();

    let error = apply_prompt(
        d.path(),
        None,
        "ulw-loop steer: {\"kind\":\"annotate_ledger\"}",
    )
    .unwrap_err();

    assert_eq!(error.code, "ULW_LOOP_PLAN_MISSING");
}
