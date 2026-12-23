//! `dag/manager.test.ts`.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pretty_assertions::assert_eq;

use super::*;
use crate::dag::graph::{DagDefinition, DagNodeInput};
use crate::dag::store::{
    DagEventReadOptions, DagStoreConfig, DagStoreOptions, create_dag_file_store,
};
use crate::dag::types::DagNodeState;
use crate::dag::types::DagNodeTarget;

const PARENT_SESSION_ID: &str = "ses_parent";
const OTHER_SESSION_ID: &str = "ses_other";
const ROOT_SESSION_ID: &str = "ses_root";

#[test]
fn given_a_reused_run_when_its_stored_key_fingerprint_differs_then_reuse_is_rejected() {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("start run");
    let key = store
        .read_key(PARENT_SESSION_ID, "release-plan")
        .expect("key read")
        .expect("key");
    store
        .write_key(&crate::dag::store::DagKeyRecord {
            schema_version: crate::dag::types::SchemaVersion1,
            parent_session_id: key.parent_session_id,
            run_key: key.run_key,
            run_id: started.snapshot.run_id,
            definition_fingerprint: Some("mismatch".to_string()),
        })
        .expect("rewrite key");
    let error = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect_err("mismatched key stamp must refuse reuse");
    assert_eq!(error.code, DagManagerErrorCode::DefinitionConflict);
}

fn temp_project() -> std::path::PathBuf {
    tempfile::tempdir().expect("tempdir").keep()
}

fn plan_build_definition() -> DagDefinition {
    DagDefinition {
        key: "release-plan".to_string(),
        name: "release plan".to_string(),
        nodes: vec![
            DagNodeInput {
                id: "plan".to_string(),
                prompt: "draft the plan".to_string(),
                target: DagNodeTarget::Category("quick".to_string()),
                label: None,
                depends_on: None,
                task_summary: None,
                description: None,
                load_skills: None,
            },
            DagNodeInput {
                id: "build".to_string(),
                prompt: "build it".to_string(),
                target: DagNodeTarget::Category("quick".to_string()),
                label: None,
                depends_on: Some(vec!["plan".to_string()]),
                task_summary: None,
                description: None,
                load_skills: None,
            },
        ],
    }
}

fn diamond(b_prompt: &str, extra: Vec<DagNodeInput>) -> DagDefinition {
    let node = |id: &str, prompt: &str, depends_on: Option<Vec<&str>>| DagNodeInput {
        id: id.into(),
        prompt: prompt.into(),
        target: DagNodeTarget::Category("quick".into()),
        label: None,
        depends_on: depends_on.map(|deps| deps.into_iter().map(str::to_string).collect()),
        task_summary: None,
        description: None,
        load_skills: None,
    };
    let mut nodes = vec![
        node("A", "build a", None),
        node("B", b_prompt, Some(vec!["A"])),
        node("C", "build c", Some(vec!["A"])),
        node("D", "build d", Some(vec!["B", "C"])),
    ];
    nodes.extend(extra);
    DagDefinition {
        key: "diamond".into(),
        name: "diamond".into(),
        nodes,
    }
}

fn complete_diamond(store: &DagFileStore, run_id: &str) -> DagRunRecordV1 {
    let mut record = store
        .read_checkpoint::<DagRunRecordV1>(run_id)
        .expect("checkpoint read")
        .expect("checkpoint exists");
    record.status = DagRunStatus::Completed;
    record.completed_at = Some("2026-01-01T00:01:00.000Z".into());
    for node in &mut record.nodes {
        node.state = DagNodeState::Completed;
        node.task_id = Some(format!("task-{}", node.id));
        node.attempt = 1;
        node.completed_at = Some("2026-01-01T00:01:00.000Z".into());
    }
    store
        .write_checkpoint(run_id, &record)
        .expect("completed checkpoint");
    record
}

#[test]
fn given_a_pending_run_when_amended_with_a_changed_node_then_dependents_are_invalidated_and_history_is_recorded()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    let mut definition = plan_build_definition();
    definition.nodes[0].prompt = "revise plan".into();
    let amended = dag
        .amend(DagAmendParams {
            run_id: Some(started.snapshot.run_id.clone()),
            key: None,
            definition,
            parent_session_id: PARENT_SESSION_ID.into(),
        })
        .expect("amend");
    assert_eq!(
        amended
            .nodes
            .iter()
            .map(|node| node.exec_attempt)
            .collect::<Vec<_>>(),
        vec![Some(1), Some(1)]
    );
    assert_eq!(amended.amend_history.expect("history").len(), 1);
    assert_eq!(amended.definition.nodes[0].prompt, "revise plan");
}

#[test]
fn given_a_completed_diamond_when_b_prompt_is_amended_then_only_b_and_d_are_invalidated_and_cached_siblings_survive()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    complete_diamond(&store, &started.snapshot.run_id);
    let amended = dag
        .amend(DagAmendParams {
            run_id: Some(started.snapshot.run_id.clone()),
            key: None,
            definition: diamond("changed b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
        })
        .expect("amend");
    assert_eq!(
        amended
            .nodes
            .iter()
            .map(|n| (n.id.as_str(), n.state, n.exec_attempt))
            .collect::<Vec<_>>(),
        vec![
            ("A", DagNodeState::Completed, None),
            ("B", DagNodeState::Pending, Some(1)),
            ("C", DagNodeState::Completed, None),
            ("D", DagNodeState::Pending, Some(1))
        ]
    );
    assert_eq!(amended.amend_history.as_ref().expect("history").len(), 1);
    assert_eq!(
        dag.snapshot(&started.snapshot.run_id, PARENT_SESSION_ID)
            .expect("snapshot")
            .amend_history
            .expect("projected history")
            .len(),
        1
    );
    let reused = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("changed b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("reuse");
    assert!(reused.reused);
    let conflict = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect_err("conflict");
    assert_eq!(conflict.code, DagManagerErrorCode::DefinitionConflict);
}

#[test]
fn given_changed_running_and_removed_graph_members_when_amended_then_unsafe_nodes_and_dangling_removals_are_rejected_but_leaf_removal_is_allowed()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    let complete = complete_diamond(&store, &started.snapshot.run_id);
    let mut running = complete.clone();
    running.status = DagRunStatus::Running;
    running.completed_at = None;
    running
        .nodes
        .iter_mut()
        .find(|n| n.id == "B")
        .expect("B")
        .state = DagNodeState::Running;
    store
        .write_checkpoint(&started.snapshot.run_id, &running)
        .expect("running checkpoint");
    let error = dag
        .amend(DagAmendParams {
            run_id: Some(started.snapshot.run_id.clone()),
            key: None,
            definition: diamond("changed", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
        })
        .expect_err("running node refusal");
    assert_eq!(error.code, DagManagerErrorCode::AmendRunningNode);
    assert_eq!(error.node_ids(), &["B"]);
    store
        .write_checkpoint(&started.snapshot.run_id, &complete)
        .expect("restore checkpoint");
    let dangling = diamond("build b", vec![])
        .nodes
        .into_iter()
        .filter(|n| n.id != "A")
        .collect();
    assert_eq!(
        dag.amend(DagAmendParams {
            run_id: Some(started.snapshot.run_id.clone()),
            key: None,
            definition: DagDefinition {
                key: "diamond".into(),
                name: "diamond".into(),
                nodes: dangling
            },
            parent_session_id: PARENT_SESSION_ID.into()
        })
        .expect_err("dangling graph")
        .code,
        DagManagerErrorCode::InvalidDefinition
    );
    let leaf_removed = diamond("build b", vec![])
        .nodes
        .into_iter()
        .filter(|n| n.id != "D")
        .collect();
    assert_eq!(
        dag.amend(DagAmendParams {
            run_id: None,
            key: Some("diamond".into()),
            definition: DagDefinition {
                key: "diamond".into(),
                name: "diamond".into(),
                nodes: leaf_removed
            },
            parent_session_id: PARENT_SESSION_ID.into()
        })
        .expect("leaf removal")
        .nodes
        .len(),
        3
    );
}

#[test]
fn given_a_completed_run_when_a_node_is_added_then_compiled_graph_projections_include_the_new_node()
{
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let base = diamond("build b", vec![]);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: base.clone(),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    complete_diamond(&store, &started.snapshot.run_id);
    let mut added = base;
    added.nodes.push(DagNodeInput {
        id: "E".into(),
        prompt: "build e".into(),
        target: DagNodeTarget::Category("quick".into()),
        label: None,
        depends_on: Some(vec!["D".into()]),
        task_summary: None,
        description: None,
        load_skills: None,
    });
    let amended = dag
        .amend(DagAmendParams {
            run_id: Some(started.snapshot.run_id),
            key: None,
            definition: added,
            parent_session_id: PARENT_SESSION_ID.into(),
        })
        .expect("amend");
    assert_eq!(
        amended.nodes.iter().find(|n| n.id == "E").expect("E").state,
        DagNodeState::Pending
    );
    assert_eq!(amended.waves.last().expect("last wave").node_ids, vec!["E"]);
    assert!(amended.edges.iter().any(|e| e.from == "D" && e.to == "E"));
}

#[test]
fn given_a_materialized_run_when_changed_and_added_nodes_are_amended_then_only_those_nodes_are_rematerialized()
 {
    let project = temp_project();
    let store = open_store(&project);
    let calls = Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
    let seen = Arc::clone(&calls);
    let materializer: DagMaterializeSkills = Arc::new(move |input| {
        seen.lock().expect("calls").push(
            input
                .definition
                .nodes
                .iter()
                .map(|node| node.id.clone())
                .collect(),
        );
        Ok(DagSkillMaterialization {
            nodes: input
                .definition
                .nodes
                .iter()
                .map(|node| (node.id.clone(), format!("skill:{}", node.prompt)))
                .collect(),
            diagnostics: Vec::new(),
        })
    });
    let dag = create_dag_manager(DagManagerOptions {
        store: Arc::clone(&store),
        new_run_id: Some(counter_run_ids()),
        now: None,
        materialize_skills: Some(materializer),
        settings: None,
    });
    let base = diamond("build b", vec![]);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: base.clone(),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    complete_diamond(&store, &started.snapshot.run_id);
    let mut changed = base;
    changed.nodes[1].prompt = "changed".into();
    changed.nodes.push(DagNodeInput {
        id: "E".into(),
        prompt: "build e".into(),
        target: DagNodeTarget::Category("quick".into()),
        label: None,
        depends_on: None,
        task_summary: None,
        description: None,
        load_skills: None,
    });
    let amended = dag
        .amend(DagAmendParams {
            run_id: Some(started.snapshot.run_id),
            key: None,
            definition: changed,
            parent_session_id: PARENT_SESSION_ID.into(),
        })
        .expect("amend");
    let expected_calls = vec![
        vec![
            "A".to_string(),
            "B".to_string(),
            "C".to_string(),
            "D".to_string(),
        ],
        vec!["B".to_string(), "E".to_string()],
    ];
    assert_eq!(*calls.lock().expect("calls"), expected_calls);
    assert_eq!(
        amended
            .definition
            .nodes
            .iter()
            .find(|node| node.id == "A")
            .expect("A")
            .effective_prompt,
        "skill:build a"
    );
    assert_eq!(
        amended
            .definition
            .nodes
            .iter()
            .find(|node| node.id == "B")
            .expect("B")
            .effective_prompt,
        "skill:changed"
    );
    assert_eq!(
        amended
            .definition
            .nodes
            .iter()
            .find(|node| node.id == "E")
            .expect("E")
            .effective_prompt,
        "skill:build e"
    );
}

#[test]
fn given_invalid_amend_selectors_or_missing_runs_when_amended_then_invalid_arguments_and_not_found_are_returned()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let definition = diamond("build b", vec![]);
    assert_eq!(
        dag.amend(DagAmendParams {
            run_id: Some("run-missing".into()),
            key: Some("missing".into()),
            definition: definition.clone(),
            parent_session_id: PARENT_SESSION_ID.into()
        })
        .expect_err("both selectors")
        .code,
        DagManagerErrorCode::InvalidArguments
    );
    assert_eq!(
        dag.amend(DagAmendParams {
            run_id: Some("run-missing".into()),
            key: None,
            definition,
            parent_session_id: PARENT_SESSION_ID.into()
        })
        .expect_err("missing run")
        .code,
        DagManagerErrorCode::RunNotFound
    );
}

#[test]
fn given_amended_and_retried_events_when_replayed_from_old_checkpoint_then_the_reducer_rebuilds_the_same_record()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    let old = complete_diamond(&store, &started.snapshot.run_id);
    let amended = dag
        .amend(DagAmendParams {
            run_id: Some(started.snapshot.run_id.clone()),
            key: None,
            definition: diamond("changed", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
        })
        .expect("amend");
    let expected = amended;
    store
        .write_checkpoint(
            &started.snapshot.run_id,
            &DagRunRecordV1 {
                checkpoint_seq: 1,
                ..old.clone()
            },
        )
        .expect("restore old checkpoint");
    let events = store
        .read_events(
            &started.snapshot.run_id,
            1,
            &DagEventReadOptions {
                limit: 10,
                ..Default::default()
            },
        )
        .expect("events")
        .events;
    let _amendment = events.first().expect("amendment event");
    let replayed = create_dag_journal(DagJournalOptions {
        store: Arc::clone(&store),
        run_id: started.snapshot.run_id.clone(),
        initial_checkpoint: old.clone(),
        apply_event: Arc::new(apply_run_event),
        subscriber_ring: None,
        now: None,
    })
    .expect("replay journal")
    .snapshot();
    assert_eq!(
        replayed.definition_fingerprint,
        expected.definition_fingerprint
    );
    assert_eq!(replayed.nodes, expected.nodes);
    assert_eq!(replayed.amend_history, expected.amend_history);
}

#[test]
fn given_a_durable_amendment_with_stale_preconditions_when_replayed_then_the_reducer_noops() {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    complete_diamond(&store, &started.snapshot.run_id);
    dag.amend(DagAmendParams {
        run_id: Some(started.snapshot.run_id.clone()),
        key: None,
        definition: diamond("changed", vec![]),
        parent_session_id: PARENT_SESSION_ID.into(),
    })
    .expect("amend");
    let event = store
        .read_events(
            &started.snapshot.run_id,
            1,
            &DagEventReadOptions {
                limit: 1,
                ..Default::default()
            },
        )
        .expect("read")
        .events
        .remove(0);
    let mut hostile = store
        .read_checkpoint::<DagRunRecordV1>(&started.snapshot.run_id)
        .expect("read checkpoint")
        .expect("record");
    hostile.definition_fingerprint = "stale-fingerprint".into();
    hostile.status = DagRunStatus::Running;
    hostile
        .nodes
        .iter_mut()
        .find(|n| n.id == "B")
        .expect("B")
        .state = DagNodeState::Running;
    assert_eq!(apply_run_event(&hostile, &event), hostile);
}

fn counter_run_ids() -> Arc<dyn Fn() -> DagRunId + Send + Sync> {
    // One process-wide counter shared by every manager built in this test binary: the TS fixture
    // lets each manager mint real UUIDs, so two managers over the same store must never collide on
    // an id (a collision would let the second start overwrite the first run's record).
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    Arc::new(|| {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst) + 1;
        format!("run-{n}")
    })
}

fn open_store(project: &Path) -> Arc<DagFileStore> {
    Arc::new(
        create_dag_file_store(&DagStoreConfig::new(project), DagStoreOptions::default())
            .expect("store opens"),
    )
}

fn manager_over(store: &Arc<DagFileStore>) -> DagManager {
    create_dag_manager(DagManagerOptions {
        store: Arc::clone(store),
        new_run_id: Some(counter_run_ids()),
        now: None,
        materialize_skills: None,
        settings: None,
    })
}

fn run_files(store: &DagFileStore) -> Vec<String> {
    std::fs::read_dir(&store.paths.runs)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.ends_with(".json"))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn given_a_valid_two_node_definition_when_started_then_a_run_a_key_file_and_one_created_event_are_persisted()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);

    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("start");

    assert!(!started.reused);
    assert_eq!(started.snapshot.run_key, "release-plan");
    assert_eq!(started.snapshot.name, "release plan");
    assert_eq!(started.snapshot.parent_session_id, PARENT_SESSION_ID);
    assert_eq!(started.snapshot.root_session_id, ROOT_SESSION_ID);
    assert_eq!(started.snapshot.status, DagRunStatus::Pending);
    assert_eq!(started.snapshot.generation, 1);
    assert_eq!(
        started
            .snapshot
            .nodes
            .iter()
            .map(|node| format!("{}:{}", node.id, node_state_str(node.state)))
            .collect::<Vec<_>>(),
        vec!["plan:pending".to_string(), "build:pending".to_string()]
    );
    assert_eq!(
        started
            .snapshot
            .waves
            .iter()
            .map(|wave| wave.node_ids.join(","))
            .collect::<Vec<_>>(),
        vec!["plan".to_string(), "build".to_string()]
    );
    assert_eq!(
        started.snapshot.critical_path,
        vec!["plan".to_string(), "build".to_string()]
    );
    let key = store
        .read_key(PARENT_SESSION_ID, "release-plan")
        .expect("read key")
        .expect("key present");
    assert_eq!(key.run_id, started.snapshot.run_id);
    assert_eq!(
        key.definition_fingerprint,
        Some(started.snapshot.definition_fingerprint.clone())
    );
    let events = store
        .read_events(
            &started.snapshot.run_id,
            0,
            &DagEventReadOptions {
                limit: 10,
                ..Default::default()
            },
        )
        .expect("read events")
        .events;
    assert_eq!(events.len(), 1);
    let DagRunEventPayload::RunCreated {
        run_key,
        definition_fingerprint,
        node_count,
        edge_count,
        ..
    } = &events[0].payload
    else {
        panic!("expected dag.run.created");
    };
    assert_eq!(events[0].seq, 1);
    assert_eq!(run_key, "release-plan");
    assert_eq!(
        definition_fingerprint,
        &started.snapshot.definition_fingerprint
    );
    assert_eq!(*node_count, 2);
    assert_eq!(*edge_count, 1);
}

fn node_state_str(state: DagNodeState) -> &'static str {
    match state {
        DagNodeState::Pending => "pending",
        DagNodeState::Blocked => "blocked",
        DagNodeState::Scheduled => "scheduled",
        DagNodeState::Paused => "paused",
        DagNodeState::Running => "running",
        DagNodeState::Completed => "completed",
        DagNodeState::Failed => "failed",
        DagNodeState::Cancelled => "cancelled",
        DagNodeState::Skipped => "skipped",
    }
}

#[test]
fn given_a_run_created_from_a_definition_when_the_identical_definition_is_resubmitted_then_the_existing_run_is_reused_without_new_writes()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let first = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("first start");

    let second = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("second start");

    assert!(second.reused);
    assert_eq!(second.snapshot.run_id, first.snapshot.run_id);
    assert_eq!(run_files(&store).len(), 1);
    assert_eq!(
        store
            .read_events(
                &first.snapshot.run_id,
                0,
                &DagEventReadOptions {
                    limit: 10,
                    ..Default::default()
                }
            )
            .expect("read events")
            .events
            .len(),
        1
    );
}

#[test]
fn given_a_run_created_from_a_definition_when_the_same_key_is_resubmitted_with_an_edited_prompt_then_definition_conflict_is_returned_and_the_run_is_untouched()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let first = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("first start");
    let before = store
        .read_checkpoint::<DagRunRecordV1>(&first.snapshot.run_id)
        .expect("read checkpoint");

    let mut conflicting_definition = plan_build_definition();
    conflicting_definition.nodes = vec![DagNodeInput {
        id: "plan".to_string(),
        prompt: "draft the plan differently".to_string(),
        target: DagNodeTarget::Category("quick".to_string()),
        label: None,
        depends_on: None,
        task_summary: None,
        description: None,
        load_skills: None,
    }];
    let conflicting = dag.start(DagStartParams {
        parent_model: None,
        definition: conflicting_definition,
        parent_session_id: PARENT_SESSION_ID.to_string(),
        root_session_id: ROOT_SESSION_ID.to_string(),
    });

    let error = conflicting.expect_err("expected definition_conflict");
    assert_eq!(error.code, DagManagerErrorCode::DefinitionConflict);
    assert_eq!(error.run_id, Some(first.snapshot.run_id.clone()));
    assert_eq!(
        store
            .read_checkpoint::<DagRunRecordV1>(&first.snapshot.run_id)
            .expect("read checkpoint"),
        before
    );
    assert_eq!(run_files(&store).len(), 1);
    assert_eq!(
        store
            .read_events(
                &first.snapshot.run_id,
                0,
                &DagEventReadOptions {
                    limit: 10,
                    ..Default::default()
                }
            )
            .expect("read events")
            .events
            .len(),
        1
    );
    assert_eq!(
        store
            .read_key(PARENT_SESSION_ID, "release-plan")
            .expect("read key")
            .and_then(|key| key.definition_fingerprint),
        Some(first.snapshot.definition_fingerprint.clone())
    );
}

#[test]
fn given_a_key_file_whose_run_record_was_pruned_when_a_changed_definition_reuses_the_key_then_a_fresh_run_is_created_instead_of_a_conflict()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let first = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("first start");
    std::fs::remove_file(store.paths.run(&first.snapshot.run_id)).expect("remove run file");

    let mut changed_definition = plan_build_definition();
    changed_definition.nodes[0].prompt = "a different plan".to_string();
    let second = dag
        .start(DagStartParams {
            parent_model: None,
            definition: changed_definition,
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("second start");

    assert!(!second.reused);
    assert_ne!(second.snapshot.run_id, first.snapshot.run_id);
    let key = store
        .read_key(PARENT_SESSION_ID, "release-plan")
        .expect("read key")
        .expect("key present");
    assert_eq!(key.run_id, second.snapshot.run_id);
    assert_eq!(
        key.definition_fingerprint,
        Some(second.snapshot.definition_fingerprint.clone())
    );
}

#[test]
fn given_a_definition_with_a_cyclic_dependency_when_started_then_invalid_definition_is_returned_and_nothing_is_persisted()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let mut cyclic = plan_build_definition();
    cyclic.nodes[0].depends_on = Some(vec!["build".to_string()]);
    cyclic.nodes[1].depends_on = Some(vec!["plan".to_string()]);

    let rejected = dag.start(DagStartParams {
        parent_model: None,
        definition: cyclic,
        parent_session_id: PARENT_SESSION_ID.to_string(),
        root_session_id: ROOT_SESSION_ID.to_string(),
    });

    let error = rejected.expect_err("expected invalid_definition");
    assert_eq!(error.code, DagManagerErrorCode::InvalidDefinition);
    assert_eq!(
        error
            .errors()
            .iter()
            .map(|entry| entry.code)
            .collect::<Vec<_>>(),
        vec![crate::dag::graph::DagCompileErrorCode::Cycle]
    );
    assert_eq!(run_files(&store), Vec::<String>::new());
    assert_eq!(
        std::fs::read_dir(&store.paths.keys)
            .map(|e| e.count())
            .unwrap_or(0),
        0
    );
    assert_eq!(
        std::fs::read_dir(&store.paths.events)
            .map(|e| e.count())
            .unwrap_or(0),
        0
    );
}

#[test]
fn given_a_configured_node_ceiling_when_a_definition_exceeds_it_then_invalid_definition_names_the_configured_bound()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = create_dag_manager(DagManagerOptions {
        store: Arc::clone(&store),
        new_run_id: None,
        now: None,
        materialize_skills: None,
        settings: Some(DagSettings {
            max_nodes_per_run: 1,
            ..DAG_SETTINGS_DEFAULTS
        }),
    });

    let rejected = dag.start(DagStartParams {
        parent_model: None,
        definition: plan_build_definition(),
        parent_session_id: PARENT_SESSION_ID.to_string(),
        root_session_id: ROOT_SESSION_ID.to_string(),
    });

    let error = rejected.expect_err("expected invalid_definition");
    assert_eq!(
        error
            .errors()
            .iter()
            .map(|entry| entry.code)
            .collect::<Vec<_>>(),
        vec![crate::dag::graph::DagCompileErrorCode::NodeCountExceeded]
    );
    assert!(error.message.contains("max_nodes_per_run 1"));
    assert_eq!(run_files(&store), Vec::<String>::new());
}

#[test]
fn given_the_same_run_key_in_two_different_sessions_when_both_start_then_each_session_owns_its_own_run()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);

    let mine = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("mine");
    let theirs = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: OTHER_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("theirs");

    assert!(!theirs.reused);
    assert_ne!(theirs.snapshot.run_id, mine.snapshot.run_id);
    assert_eq!(run_files(&store).len(), 2);
}

#[test]
fn given_a_stored_key_with_a_mismatched_fingerprint_when_started_then_reuse_is_rejected() {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("start");
    let key = store
        .read_key(PARENT_SESSION_ID, "release-plan")
        .expect("read key")
        .expect("key");
    store
        .write_key(&crate::dag::store::DagKeyRecord {
            schema_version: crate::dag::types::SchemaVersion1,
            parent_session_id: key.parent_session_id,
            run_key: key.run_key,
            run_id: started.snapshot.run_id,
            definition_fingerprint: Some("wrong-fingerprint".to_string()),
        })
        .expect("tamper key fingerprint");

    let error = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect_err("fingerprint mismatch must block reuse");
    assert_eq!(error.code, DagManagerErrorCode::DefinitionConflict);
}

#[test]
fn given_a_materialize_skills_hook_when_a_run_is_created_then_per_node_effective_prompt_slots_are_persisted_without_entering_the_fingerprint()
 {
    let project = temp_project();
    let store = open_store(&project);
    let plain = manager_over(&store);
    let with_skills = create_dag_manager(DagManagerOptions {
        store: Arc::clone(&store),
        new_run_id: Some(counter_run_ids()),
        now: None,
        materialize_skills: Some(Arc::new(|input: DagMaterializeSkillsInput<'_>| {
            Ok(DagSkillMaterialization {
                nodes: input
                    .definition
                    .nodes
                    .iter()
                    .map(|node| {
                        (
                            node.id.clone(),
                            format!("<skill name=\"x\">body</skill>\n\n{}", node.prompt),
                        )
                    })
                    .collect(),
                diagnostics: Vec::new(),
            })
        })),
        settings: None,
    });

    let materialized = with_skills
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("materialized start");
    let bare = plain
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: OTHER_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("bare start");

    let materialized_record = with_skills
        .record(&materialized.snapshot.run_id, PARENT_SESSION_ID)
        .expect("materialized record");
    assert_eq!(
        materialized_record
            .definition
            .nodes
            .iter()
            .map(|node| node.effective_prompt.clone())
            .collect::<Vec<_>>(),
        vec![
            "<skill name=\"x\">body</skill>\n\ndraft the plan".to_string(),
            "<skill name=\"x\">body</skill>\n\nbuild it".to_string(),
        ]
    );
    let bare_record = plain
        .record(&bare.snapshot.run_id, OTHER_SESSION_ID)
        .expect("bare record");
    assert_eq!(
        bare_record
            .definition
            .nodes
            .iter()
            .map(|node| node.effective_prompt.clone())
            .collect::<Vec<_>>(),
        vec!["draft the plan".to_string(), "build it".to_string()]
    );
    assert_eq!(
        materialized.snapshot.definition_fingerprint,
        bare.snapshot.definition_fingerprint
    );
}

#[test]
fn given_a_run_owned_by_one_session_when_another_session_attaches_then_run_not_owned_is_returned() {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("start");

    let error = dag
        .attach(&started.snapshot.run_id, OTHER_SESSION_ID)
        .expect_err("expected run_not_owned");
    assert_eq!(error.code, DagManagerErrorCode::RunNotOwned);
    assert_eq!(error.run_id, Some(started.snapshot.run_id.clone()));
    assert_eq!(
        dag.attach(&started.snapshot.run_id, PARENT_SESSION_ID)
            .expect("owner attaches")
            .run_id,
        started.snapshot.run_id
    );
}

#[test]
fn given_an_unknown_run_id_when_attached_or_snapshotted_then_run_not_found_is_returned() {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let missing: DagRunId = "run-missing".to_string();

    assert_eq!(
        dag.attach(&missing, PARENT_SESSION_ID)
            .expect_err("expected run_not_found")
            .code,
        DagManagerErrorCode::RunNotFound
    );
    let error = dag
        .snapshot(&missing, PARENT_SESSION_ID)
        .expect_err("expected run_not_found");
    assert_eq!(error.code, DagManagerErrorCode::RunNotFound);
}

#[test]
fn given_a_run_owned_by_one_session_when_a_foreign_session_reads_history_then_run_not_owned_is_returned_and_no_events_leak()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("start");

    let foreign = dag.history(DagHistoryParams {
        run_id: started.snapshot.run_id.clone(),
        parent_session_id: OTHER_SESSION_ID.to_string(),
        since_seq: None,
        limit: None,
        lane: None,
        types: None,
        through_seq: None,
    });
    assert_eq!(
        foreign.expect_err("expected run_not_owned").code,
        DagManagerErrorCode::RunNotOwned
    );
    let page = dag
        .history(DagHistoryParams {
            run_id: started.snapshot.run_id.clone(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            since_seq: Some(0),
            limit: Some(10),
            lane: None,
            types: None,
            through_seq: None,
        })
        .expect("owner history");
    assert_eq!(
        page.events
            .iter()
            .map(|event| event.payload.event_type().as_str())
            .collect::<Vec<_>>(),
        vec!["dag.run.created"]
    );
    assert_eq!(page.next_since_seq, 1);
    assert_eq!(page.head_seq, 1);
    assert!(!page.has_more);
}

#[test]
fn given_journaled_events_when_history_pages_with_an_exclusive_since_and_a_through_bound_then_the_store_paging_contract_is_delegated()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("start");
    let run_id = started.snapshot.run_id.clone();
    store
        .append_event(&DagRunEvent {
            schema_version: SchemaVersion1,
            run_id: run_id.clone(),
            seq: 2,
            at: "2026-01-01T00:00:02.000Z".to_string(),
            lane: DagEventLane::Boundary,
            payload: DagRunEventPayload::RunStarted { generation: 1 },
        })
        .expect("append started");
    store
        .append_event(&DagRunEvent {
            schema_version: SchemaVersion1,
            run_id: run_id.clone(),
            seq: 3,
            at: "2026-01-01T00:00:03.000Z".to_string(),
            lane: DagEventLane::Boundary,
            payload: DagRunEventPayload::RunPaused {
                reason: Some("session_shutdown".to_string()),
                pause_seq: None,
            },
        })
        .expect("append paused");

    let page = dag
        .history(DagHistoryParams {
            run_id,
            parent_session_id: PARENT_SESSION_ID.to_string(),
            since_seq: Some(1),
            limit: Some(10),
            lane: None,
            types: None,
            through_seq: Some(2),
        })
        .expect("history");

    assert_eq!(
        page.events
            .iter()
            .map(|event| event.seq)
            .collect::<Vec<_>>(),
        vec![2]
    );
    assert_eq!(page.head_seq, 3);
    assert!(!page.has_more);
}

#[test]
fn given_runs_across_two_sessions_when_listed_then_only_this_sessions_runs_appear_sorted_by_updated_at_desc_then_run_id_asc()
 {
    let project = temp_project();
    let store = open_store(&project);
    let clock = Arc::new(std::sync::atomic::AtomicI64::new(
        chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z")
            .expect("parse")
            .timestamp_millis(),
    ));
    let clock_for_now = Arc::clone(&clock);
    let dag = create_dag_manager(DagManagerOptions {
        store: Arc::clone(&store),
        new_run_id: Some(counter_run_ids()),
        now: Some(Arc::new(move || clock_for_now.load(Ordering::SeqCst))),
        materialize_skills: None,
        settings: None,
    });
    let mut alpha = plan_build_definition();
    alpha.key = "alpha".to_string();
    let first = dag
        .start(DagStartParams {
            parent_model: None,
            definition: alpha,
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("alpha start");
    let mut beta = plan_build_definition();
    beta.key = "beta".to_string();
    let second = dag
        .start(DagStartParams {
            parent_model: None,
            definition: beta,
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("beta start");
    clock.fetch_add(60_000, Ordering::SeqCst);
    let mut gamma = plan_build_definition();
    gamma.key = "gamma".to_string();
    let third = dag
        .start(DagStartParams {
            parent_model: None,
            definition: gamma,
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("gamma start");
    let mut delta = plan_build_definition();
    delta.key = "delta".to_string();
    dag.start(DagStartParams {
        parent_model: None,
        definition: delta,
        parent_session_id: OTHER_SESSION_ID.to_string(),
        root_session_id: ROOT_SESSION_ID.to_string(),
    })
    .expect("delta start");

    let listed = dag.list(PARENT_SESSION_ID, None).expect("list");

    assert_eq!(
        listed
            .iter()
            .map(|entry| entry.run_id.clone())
            .collect::<Vec<_>>(),
        vec![
            third.snapshot.run_id.clone(),
            first.snapshot.run_id.clone(),
            second.snapshot.run_id.clone(),
        ]
    );
    assert_eq!(listed[0].run_key, "gamma");
    assert_eq!(listed[0].status, DagRunStatus::Pending);
    assert_eq!(listed[0].parent_session_id, PARENT_SESSION_ID);
}

#[test]
fn given_more_runs_than_the_requested_limit_when_listed_then_the_limit_is_clamped_to_at_most_256_and_defaults_to_100()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    for index in 0..3 {
        let mut definition = plan_build_definition();
        definition.key = format!("key-{index}");
        dag.start(DagStartParams {
            parent_model: None,
            definition,
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("start");
    }

    let limited = dag.list(PARENT_SESSION_ID, Some(2)).expect("list limited");
    let clamped = dag
        .list(PARENT_SESSION_ID, Some(9_000))
        .expect("list clamped");

    assert_eq!(limited.len(), 2);
    assert_eq!(clamped.len(), 3);
    assert_eq!(
        dag.list(PARENT_SESSION_ID, Some(0))
            .expect_err("limit 0 rejected")
            .code,
        DagManagerErrorCode::InvalidArguments
    );
}

/// Rust equivalent of the TS cross-process race fixtures (`raceStarts` spawning two `Bun.spawn`
/// workers): both TS tests assert the SAME invariant that `with_key_lock` (identical file lock on
/// either side of the port) makes exactly one run win a same-key race. Real OS threads racing the
/// one shared file lock exercise that invariant without depending on a Bun-specific subprocess
/// harness.
#[test]
fn given_two_threads_starting_the_same_run_key_concurrently_when_both_race_then_exactly_one_run_file_exists_and_the_loser_reuses_it()
 {
    let project = temp_project();
    let store = open_store(&project);
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let dag = create_dag_manager(DagManagerOptions {
                    store,
                    new_run_id: None,
                    now: None,
                    materialize_skills: None,
                    settings: None,
                });
                barrier.wait();
                dag.start(DagStartParams {
                    parent_model: None,
                    definition: plan_build_definition(),
                    parent_session_id: PARENT_SESSION_ID.to_string(),
                    root_session_id: ROOT_SESSION_ID.to_string(),
                })
            })
        })
        .collect();
    let outcomes: Vec<DagStartResult> = handles
        .into_iter()
        .map(|handle| handle.join().expect("thread join").expect("start succeeds"))
        .collect();

    assert_eq!(run_files(&store).len(), 1);
    let run_ids: std::collections::HashSet<_> =
        outcomes.iter().map(|o| o.snapshot.run_id.clone()).collect();
    assert_eq!(run_ids.len(), 1);
    assert_eq!(outcomes.iter().filter(|o| !o.reused).count(), 1);
    assert_eq!(outcomes.iter().filter(|o| o.reused).count(), 1);
}

/// Rust equivalent of the TS "racing the same key with different prompts" cross-process fixture:
/// same shared `with_key_lock` invariant, one winner creates the run and the conflicting
/// submission mutates nothing.
#[test]
fn given_two_threads_racing_the_same_key_with_different_prompts_when_both_race_then_one_run_is_created_and_the_conflicting_submission_mutates_nothing()
 {
    let project = temp_project();
    let store = open_store(&project);
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let prompts = ["draft the plan", "draft a different plan"];
    let handles: Vec<_> = prompts
        .iter()
        .map(|prompt| {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            let prompt = prompt.to_string();
            std::thread::spawn(move || {
                let dag = create_dag_manager(DagManagerOptions {
                    store,
                    new_run_id: None,
                    now: None,
                    materialize_skills: None,
                    settings: None,
                });
                let mut definition = plan_build_definition();
                definition.nodes[0].prompt = prompt;
                barrier.wait();
                dag.start(DagStartParams {
                    parent_model: None,
                    definition,
                    parent_session_id: PARENT_SESSION_ID.to_string(),
                    root_session_id: ROOT_SESSION_ID.to_string(),
                })
            })
        })
        .collect();
    let outcomes: Vec<Result<DagStartResult, DagManagerError>> = handles
        .into_iter()
        .map(|handle| handle.join().expect("thread join"))
        .collect();

    let runs = run_files(&store);
    assert_eq!(runs.len(), 1);
    let winners: Vec<&DagStartResult> = outcomes.iter().filter_map(|o| o.as_ref().ok()).collect();
    assert_eq!(winners.len(), 1);
    let conflicts: Vec<&DagManagerError> = outcomes
        .iter()
        .filter_map(|o| o.as_ref().err())
        .filter(|error| error.code == DagManagerErrorCode::DefinitionConflict)
        .collect();
    assert_eq!(conflicts.len(), 1);
    let winner_run_id = winners[0].snapshot.run_id.clone();
    let checkpoint = store
        .read_checkpoint::<DagRunRecordV1>(&winner_run_id)
        .expect("read checkpoint")
        .expect("checkpoint present");
    let key = store
        .read_key(PARENT_SESSION_ID, "release-plan")
        .expect("read key")
        .expect("key present");
    assert_eq!(key.run_id, winner_run_id);
    assert_eq!(
        key.definition_fingerprint,
        Some(checkpoint.definition_fingerprint.clone())
    );
    assert_eq!(
        store
            .read_events(
                &winner_run_id,
                0,
                &DagEventReadOptions {
                    limit: 10,
                    ..Default::default()
                }
            )
            .expect("read events")
            .events
            .iter()
            .map(|event| event.payload.event_type().as_str())
            .collect::<Vec<_>>(),
        vec!["dag.run.created"]
    );
}

// dag/parent-model-rung.test.ts (#10783): the parent's model is captured once at run start and
// persisted, so admission, retry and recovery all hand it to the node as its last rung.
#[test]
fn given_a_parent_model_when_the_run_starts_then_the_checkpoint_keeps_it_for_every_node_start() {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: Some("openai/parent".to_string()),
            definition: plan_build_definition(),
            parent_session_id: PARENT_SESSION_ID.to_string(),
            root_session_id: ROOT_SESSION_ID.to_string(),
        })
        .expect("start");
    let record = dag
        .record(&started.snapshot.run_id, PARENT_SESSION_ID)
        .expect("owned run record");
    assert_eq!(record.parent_model.as_deref(), Some("openai/parent"));
    let persisted = store
        .read_checkpoint::<DagRunRecordV1>(&started.snapshot.run_id)
        .expect("checkpoint read")
        .expect("checkpoint exists");
    assert_eq!(persisted.parent_model.as_deref(), Some("openai/parent"));
    let spec = crate::dag::recovery::start_spec_for_tests(&persisted, &"plan".to_string(), 0);
    assert_eq!(spec.parent_model.as_deref(), Some("openai/parent"));
}

#[test]
fn given_a_failed_run_with_a_node_revived_by_a_message_when_amended_then_it_is_refused_until_the_node_finishes()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    let run_id = started.snapshot.run_id.clone();
    let mut revived = complete_diamond(&store, &run_id);
    revived.status = DagRunStatus::Failed;
    revived
        .nodes
        .iter_mut()
        .find(|n| n.id == "B")
        .expect("B")
        .state = DagNodeState::Running;
    store
        .write_checkpoint(&run_id, &revived)
        .expect("revived checkpoint");
    let extra = || {
        vec![DagNodeInput {
            id: "E".into(),
            prompt: "build e".into(),
            target: DagNodeTarget::Category("quick".into()),
            label: None,
            depends_on: None,
            task_summary: None,
            description: None,
            load_skills: None,
        }]
    };

    let error = dag
        .amend(DagAmendParams {
            run_id: Some(run_id.clone()),
            key: None,
            definition: diamond("build b", extra()),
            parent_session_id: PARENT_SESSION_ID.into(),
        })
        .expect_err("a revived running node refuses an amendment");
    assert_eq!(error.code, DagManagerErrorCode::RunStillActive);
    assert_eq!(error.node_ids(), &["B"]);

    let mut finished = revived.clone();
    finished
        .nodes
        .iter_mut()
        .find(|n| n.id == "B")
        .expect("B")
        .state = DagNodeState::Completed;
    store
        .write_checkpoint(&run_id, &finished)
        .expect("finished checkpoint");
    dag.amend(DagAmendParams {
        run_id: Some(run_id),
        key: None,
        definition: diamond("build b", extra()),
        parent_session_id: PARENT_SESSION_ID.into(),
    })
    .expect("amend works once the revived node finished");
}

#[cfg(unix)]
#[test]
fn given_a_failed_run_held_by_another_live_process_when_amended_then_it_is_refused() {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    let run_id = started.snapshot.run_id.clone();
    let mut held = complete_diamond(&store, &run_id);
    held.status = DagRunStatus::Failed;
    let other = i64::from(std::os::unix::process::parent_id());
    held.lease_holder_pid = Some(other);
    store
        .write_checkpoint(&run_id, &held)
        .expect("held checkpoint");

    let error = dag
        .amend(DagAmendParams {
            run_id: Some(run_id),
            key: None,
            definition: diamond("changed", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
        })
        .expect_err("a run another live process holds refuses an amendment");

    assert_eq!(error.code, DagManagerErrorCode::RunStillActive);
    assert!(
        error
            .message
            .contains(&format!("held by live process {other}")),
        "{}",
        error.message
    );
}

#[test]
fn given_a_settled_run_that_owes_a_stop_when_amended_then_it_is_refused_until_the_stop_is_done() {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    let run_id = started.snapshot.run_id.clone();
    let mut failed = complete_diamond(&store, &run_id);
    failed.status = DagRunStatus::Failed;
    store
        .write_checkpoint(&run_id, &failed)
        .expect("failed checkpoint");
    dag.set_outstanding_stop_source(Arc::new(|_record: &DagRunRecordV1| {
        Some(crate::dag::types::DagOutstandingStop {
            live_task_ids: vec!["task-live".to_string()],
        })
    }));

    let error = dag
        .amend(DagAmendParams {
            run_id: Some(run_id.clone()),
            key: None,
            definition: diamond("changed", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
        })
        .expect_err("a run that owes a stop refuses an amendment");
    assert_eq!(error.code, DagManagerErrorCode::RunStillActive);
    assert!(error.message.contains("task-live"), "{}", error.message);
    let snapshot = dag.snapshot(&run_id, PARENT_SESSION_ID).expect("snapshot");
    assert_eq!(
        snapshot.outstanding_stop.map(|owed| owed.live_task_ids),
        Some(vec!["task-live".to_string()])
    );

    dag.set_outstanding_stop_source(Arc::new(|_record: &DagRunRecordV1| None));
    dag.amend(DagAmendParams {
        run_id: Some(run_id),
        key: None,
        definition: diamond("changed", vec![]),
        parent_session_id: PARENT_SESSION_ID.into(),
    })
    .expect("amend works once nothing is owed");
}

/// A listing derives a settled run's owed stop from the summary identity and the active node
/// references cached with it, so live child ownership is read fresh on every call (omo cde4b04c87).
fn list_source_over(tasks: &crate::manager::TaskManager) -> DagListOutstandingStopSource {
    let tasks = tasks.clone();
    Arc::new(
        move |summary: &DagRunSummary,
              active_nodes: &[crate::dag::node_control_context::DagActiveNode]| {
            crate::dag::node_control_context::outstanding_stop_from_active_nodes(
                &tasks,
                &summary.run_id,
                summary.status,
                active_nodes,
            )
        },
    )
}

fn start_owned_child(tasks: &crate::manager::TaskManager, run_id: &str, node_id: &str) -> String {
    let crate::manager::types::OwnedStartResult::Started { task, .. } = tasks.start_owned(
        &crate::manager::manager_tests::fakes::base_spec(),
        &crate::dag::owner::DagTaskOwner {
            kind: crate::dag::owner::DagOwnerKind::Dag,
            run_id: run_id.to_string(),
            node_id: node_id.to_string(),
            fingerprint: "fingerprint".to_string(),
        },
    ) else {
        panic!("the owned child did not start");
    };
    task.task_id
}

fn settle_child(store: &crate::store::TaskRecordStore, task_id: &str) {
    let mut record = store.load(task_id).expect("load").expect("record");
    record.status = crate::state::TaskStatus::Cancelled;
    store.replace(&record).expect("replace");
}

#[test]
fn given_a_settled_run_that_owns_a_live_child_no_node_runs_when_listed_then_the_summary_carries_the_owed_stop()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let harness = crate::manager::manager_tests::fakes::make_manager(
        crate::manager::manager_tests::fakes::HarnessOptions::default(),
    );
    dag.set_list_outstanding_stop_source(list_source_over(&harness.manager));
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    let run_id = started.snapshot.run_id.clone();
    let child = start_owned_child(&harness.manager, &run_id, "A");
    let mut settled = complete_diamond(&store, &run_id);
    settled.status = DagRunStatus::Failed;
    store
        .write_checkpoint(&run_id, &settled)
        .expect("settled checkpoint");

    let listed = dag.list(PARENT_SESSION_ID, None).expect("list");

    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0]
            .outstanding_stop
            .as_ref()
            .map(|owed| owed.live_task_ids.clone()),
        Some(vec![child])
    );
}

#[test]
fn given_a_live_child_that_a_node_of_the_run_runs_when_listed_then_nothing_is_owed() {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let harness = crate::manager::manager_tests::fakes::make_manager(
        crate::manager::manager_tests::fakes::HarnessOptions::default(),
    );
    dag.set_list_outstanding_stop_source(list_source_over(&harness.manager));
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    let run_id = started.snapshot.run_id.clone();
    let child = start_owned_child(&harness.manager, &run_id, "B");
    let mut settled = complete_diamond(&store, &run_id);
    settled.status = DagRunStatus::Failed;
    let revived = settled
        .nodes
        .iter_mut()
        .find(|node| node.id == "B")
        .expect("B");
    revived.state = DagNodeState::Running;
    revived.task_id = Some(child);
    store
        .write_checkpoint(&run_id, &settled)
        .expect("settled checkpoint");

    let listed = dag.list(PARENT_SESSION_ID, None).expect("list");

    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].outstanding_stop, None);
}

#[test]
fn given_the_same_run_listed_again_after_its_child_settled_when_listed_then_the_owed_stop_is_read_fresh()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let harness = crate::manager::manager_tests::fakes::make_manager(
        crate::manager::manager_tests::fakes::HarnessOptions::default(),
    );
    dag.set_list_outstanding_stop_source(list_source_over(&harness.manager));
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    let run_id = started.snapshot.run_id.clone();
    let child = start_owned_child(&harness.manager, &run_id, "A");
    let mut settled = complete_diamond(&store, &run_id);
    settled.status = DagRunStatus::Failed;
    store
        .write_checkpoint(&run_id, &settled)
        .expect("settled checkpoint");
    let first = dag.list(PARENT_SESSION_ID, None).expect("first list");
    assert!(
        first[0].outstanding_stop.is_some(),
        "the settled child is owed before it stops"
    );

    settle_child(&harness.store, &child);
    let second = dag.list(PARENT_SESSION_ID, None).expect("second list");

    assert_eq!(second.len(), 1);
    assert_eq!(second[0].outstanding_stop, None);
}

#[test]
fn given_more_owed_runs_than_the_requested_limit_when_listed_then_only_the_returned_page_asks_for_a_stop()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let harness = crate::manager::manager_tests::fakes::make_manager(
        crate::manager::manager_tests::fakes::HarnessOptions::default(),
    );
    let asks = Arc::new(AtomicUsize::new(0));
    let tasks = harness.manager.clone();
    let counted = Arc::clone(&asks);
    dag.set_list_outstanding_stop_source(Arc::new(
        move |summary: &DagRunSummary,
              active_nodes: &[crate::dag::node_control_context::DagActiveNode]| {
            counted.fetch_add(1, Ordering::SeqCst);
            crate::dag::node_control_context::outstanding_stop_from_active_nodes(
                &tasks,
                &summary.run_id,
                summary.status,
                active_nodes,
            )
        },
    ));
    for index in 0..2 {
        let mut definition = diamond("build b", vec![]);
        definition.key = format!("owed-{index}");
        let started = dag
            .start(DagStartParams {
                parent_model: None,
                definition,
                parent_session_id: PARENT_SESSION_ID.into(),
                root_session_id: ROOT_SESSION_ID.into(),
            })
            .expect("start");
        let run_id = started.snapshot.run_id.clone();
        start_owned_child(&harness.manager, &run_id, "A");
        let mut settled = complete_diamond(&store, &run_id);
        settled.status = DagRunStatus::Failed;
        store
            .write_checkpoint(&run_id, &settled)
            .expect("settled checkpoint");
    }

    let page = dag.list(PARENT_SESSION_ID, Some(1)).expect("list");

    assert_eq!(page.len(), 1);
    assert!(page[0].outstanding_stop.is_some());
    assert_eq!(asks.load(Ordering::SeqCst), 1);
}

#[test]
fn given_expired_checkpoints_when_listed_repeatedly_then_listing_keeps_them_on_disk() {
    let project = temp_project();
    let store = open_store(&project);
    let expired_now = chrono::DateTime::parse_from_rfc3339("2027-12-31T00:00:00.000Z")
        .expect("parse")
        .timestamp_millis();
    let dag = create_dag_manager(DagManagerOptions {
        store: Arc::clone(&store),
        new_run_id: Some(counter_run_ids()),
        now: Some(Arc::new(move || expired_now)),
        materialize_skills: None,
        settings: None,
    });
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    let run_id = started.snapshot.run_id.clone();
    let mut settled = complete_diamond(&store, &run_id);
    settled.status = DagRunStatus::Completed;
    store
        .write_checkpoint(&run_id, &settled)
        .expect("settled checkpoint");

    for _ in 0..3 {
        assert_eq!(dag.list(PARENT_SESSION_ID, None).expect("list").len(), 1);
    }

    assert!(
        store.paths.run(&run_id).exists(),
        "listing must not reclaim a checkpoint; retention owns that"
    );
    assert_eq!(
        store.prune_expired(Some(expired_now)).expect("prune"),
        vec![run_id]
    );
    assert_eq!(dag.list(PARENT_SESSION_ID, None).expect("list").len(), 0);
}

#[test]
fn listing_refreshes_cached_status_and_active_nodes_after_checkpoint_changes_and_errors() {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let harness = crate::manager::manager_tests::fakes::make_manager(
        crate::manager::manager_tests::fakes::HarnessOptions::default(),
    );
    dag.set_list_outstanding_stop_source(list_source_over(&harness.manager));
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    let run_id = started.snapshot.run_id;
    let child = start_owned_child(&harness.manager, &run_id, "A");
    let mut record = store
        .read_checkpoint::<DagRunRecordV1>(&run_id)
        .expect("read")
        .expect("checkpoint");
    record.status = DagRunStatus::Running;
    record.nodes[0].state = DagNodeState::Scheduled;
    record.nodes[0].task_id = Some(child.clone());
    store.write_checkpoint(&run_id, &record).expect("scheduled");
    let first = dag.list(PARENT_SESSION_ID, None).expect("list");
    assert_eq!(first[0].status, DagRunStatus::Running);
    assert_eq!(first[0].outstanding_stop, None);

    record.status = DagRunStatus::Failed;
    record.nodes[0].state = DagNodeState::Running;
    store
        .write_checkpoint(&run_id, &record)
        .expect("running child");
    let second = dag.list(PARENT_SESSION_ID, None).expect("list");
    assert_eq!(second[0].status, DagRunStatus::Failed);
    assert_eq!(second[0].outstanding_stop, None);

    record.nodes[0].state = DagNodeState::Completed;
    store
        .write_checkpoint(&run_id, &record)
        .expect("completed node");
    let third = dag.list(PARENT_SESSION_ID, None).expect("list");
    assert_eq!(
        third[0]
            .outstanding_stop
            .as_ref()
            .map(|stop| &stop.live_task_ids),
        Some(&vec![child.clone()])
    );

    // A failed read must not return the old cached summary; a subsequent reconciliation
    // publishes a fresh checkpoint that is visible on the next listing.
    let path = store.paths.run(&run_id);
    let broken = path.with_extension("broken");
    std::fs::write(&broken, "{").expect("write corrupt checkpoint");
    std::fs::rename(&broken, &path).expect("publish corrupt checkpoint");
    assert!(dag.list(PARENT_SESSION_ID, None).is_err());
    record.status = DagRunStatus::Completed;
    record.nodes[0].state = DagNodeState::Scheduled;
    store
        .write_checkpoint(&run_id, &record)
        .expect("reconciled checkpoint");
    let reconciled = dag
        .list(PARENT_SESSION_ID, None)
        .expect("list after reconciliation");
    assert_eq!(reconciled[0].status, DagRunStatus::Completed);
    assert_eq!(reconciled[0].outstanding_stop, None);
    record.nodes[0].state = DagNodeState::Failed;
    store
        .write_checkpoint(&run_id, &record)
        .expect("failed node");
    let failed = dag
        .list(PARENT_SESSION_ID, None)
        .expect("list after failure");
    assert_eq!(
        failed[0]
            .outstanding_stop
            .as_ref()
            .map(|stop| &stop.live_task_ids),
        Some(&vec![child])
    );
}

#[test]
fn given_a_cached_summary_whose_checkpoint_changed_in_place_when_listed_then_the_cached_summary_is_served()
 {
    let project = temp_project();
    let store = open_store(&project);
    let dag = manager_over(&store);
    let started = dag
        .start(DagStartParams {
            parent_model: None,
            definition: diamond("build b", vec![]),
            parent_session_id: PARENT_SESSION_ID.into(),
            root_session_id: ROOT_SESSION_ID.into(),
        })
        .expect("start");
    let run_id = started.snapshot.run_id.clone();
    let first = dag.list(PARENT_SESSION_ID, None).expect("first list");
    assert_eq!(first[0].name, "diamond");

    // Same inode, size, and mtime: the cache's identity key cannot tell the bytes apart, so the
    // cached parse must be served instead of re-reading the checkpoint.
    let path = store.paths.run(&run_id);
    let metadata = std::fs::metadata(&path).expect("metadata");
    let modified = metadata.modified().expect("mtime");
    let on_disk = std::fs::read_to_string(&path).expect("read checkpoint");
    let mut value: serde_json::Value = serde_json::from_str(&on_disk).expect("decode checkpoint");
    value["name"] = serde_json::Value::String("changed".to_string());
    let bytes = value.to_string();
    assert_eq!(
        bytes.len(),
        metadata.len() as usize,
        "an equal-length in-place rewrite keeps the cache key identical"
    );
    std::fs::write(&path, &bytes).expect("rewrite");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .expect("open")
        .set_modified(modified)
        .expect("restore mtime");
    // The fixture must really hold the cache's key, or the assertion below would test nothing.
    let restored = std::fs::metadata(&path).expect("metadata");
    assert_eq!(restored.len(), metadata.len(), "size must stay identical");
    assert_eq!(
        restored.modified().expect("mtime"),
        modified,
        "mtime must be restored exactly"
    );
    assert_eq!(
        store
            .read_checkpoint::<DagRunRecordV1>(&run_id)
            .expect("re-read")
            .expect("still a checkpoint")
            .name,
        "changed"
    );

    let second = dag.list(PARENT_SESSION_ID, None).expect("second list");

    assert_eq!(second.len(), 1);
    assert_eq!(second[0].name, "diamond");
}
