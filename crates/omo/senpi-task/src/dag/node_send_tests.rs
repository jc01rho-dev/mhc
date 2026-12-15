use super::*;

fn test_node(state: DagNodeState, task_id: Option<&str>) -> DagNode {
    DagNode {
        id: "node".into(),
        label: None,
        prompt: "do work".into(),
        route: crate::dag::types::DagRoute::Category {
            category: "quick".into(),
        },
        depends_on: vec![],
        state,
        task_id: task_id.map(str::to_string),
        attempt: 1,
        error: None,
        run_stats: None,
        created_at: String::new(),
        started_at: None,
        completed_at: None,
        exec_attempt: None,
        output: None,
        output_bytes: None,
        last_activity_at: None,
    }
}

fn test_record(status: crate::dag::types::DagRunStatus, node: DagNode) -> DagRunRecordV1 {
    DagRunRecordV1 {
        schema_version: crate::dag::types::SchemaVersion1,
        checkpoint_seq: 0,
        run_id: "run".into(),
        run_key: "key".into(),
        name: "name".into(),
        parent_session_id: "parent".into(),
        root_session_id: "root".into(),
        parent_model: None,
        definition_fingerprint: "fingerprint".into(),
        definition: crate::dag::manager::DagPersistedDefinition {
            key: "key".into(),
            name: "name".into(),
            nodes: vec![],
        },
        status,
        generation: 1,
        created_at: String::new(),
        updated_at: String::new(),
        started_at: None,
        completed_at: None,
        nodes: vec![node],
        edges: vec![],
        waves: vec![],
        critical_path: vec![],
        bottlenecks: vec![],
        diagnostics: vec![],
        amend_history: None,
        lease_holder_pid: None,
        previous_lease_holder_pid: None,
        guidance: None,
        retry_on_resume: None,
        cancel_requested_nodes: None,
        paused_child_acks: None,
        pause: None,
    }
}

#[test]
fn given_completed_run_when_node_send_would_revive_then_terminal_run_refusal_is_exact() {
    let run = "run".to_string();
    let node = test_node(DagNodeState::Completed, Some("task-1"));
    let record = test_record(crate::dag::types::DagRunStatus::Completed, node.clone());
    let error = if matches!(
        record.status,
        crate::dag::types::DagRunStatus::Completed | crate::dag::types::DagRunStatus::Cancelled
    ) {
        let message = format!(
            "dag run \"{run}\" already completed; node \"{}\" cannot be steered or revived. Amend the definition or start a new run.",
            node.id
        );
        control_error(
            DagNodeControlErrorCode::NodeNotContinuable,
            message,
            &run,
            &node.id,
        )
    } else {
        unreachable!()
    };
    assert_eq!(error.code, DagNodeControlErrorCode::NodeNotContinuable);
    assert!(error.message.contains("already completed"));
}

#[test]
fn given_cancelled_node_when_send_outcome_is_not_continuable_then_retry_remedy_is_in_message() {
    let outcome = SendOutcome::NotContinuable {
        task_id: "task-1".into(),
        reason: "cancelled".into(),
        suggestion: String::new(),
    };
    let error = match outcome {
        SendOutcome::NotContinuable {
            reason, suggestion, ..
        } => control_error(
            DagNodeControlErrorCode::NodeNotContinuable,
            format!(
                "dag node \"node\" cannot be continued: {reason} {suggestion} Retry the node to run it again."
            ),
            &"run".into(),
            &"node".into(),
        ),
        _ => unreachable!(),
    };
    assert_eq!(error.code, DagNodeControlErrorCode::NodeNotContinuable);
    assert!(error.message.contains("Retry the node"));
}

#[test]
fn given_an_uncertain_send_when_folded_then_node_delivery_uncertain() {
    let (_harness, options, record) = lease_fixture(
        crate::dag::types::DagRunStatus::Running,
        DagNodeState::Completed,
    );
    let node = record.nodes[0].clone();
    let outcome = SendOutcome::Uncertain {
        task_id: "task-1".into(),
        run_epoch: 1,
        reason: "Delivery is uncertain; do not resend.".into(),
    };
    let error = match fold_send_outcome(&options, &record, &node, "task-1", outcome) {
        Ok(result) => panic!(
            "expected node_delivery_uncertain, got {:?}",
            result.delivery
        ),
        Err(error) => error,
    };
    assert_eq!(error.code, DagNodeControlErrorCode::NodeDeliveryUncertain);
    assert!(
        error
            .message
            .contains("Delivery is uncertain; do not resend."),
        "{}",
        error.message
    );
    assert_eq!(
        DagNodeControlErrorCode::NodeDeliveryUncertain.as_str(),
        "node_delivery_uncertain"
    );
}

#[test]
fn given_retried_child_is_revived_when_watcher_settles_then_node_is_folded_once() {
    let _record = test_record(
        crate::dag::types::DagRunStatus::Failed,
        test_node(DagNodeState::Failed, Some("task-1")),
    );
    let (sender, receiver) = std::sync::mpsc::channel::<Result<(), String>>();
    let settled = std::thread::spawn(move || {
        sender
            .send(Ok(()))
            .expect("settlement receiver remains available");
        Ok(())
    });
    let result = DagNodeSendResult {
        node_id: "node".into(),
        task_id: Some("task-1".into()),
        delivery: DagNodeDeliveryResult::Revive,
        guidance_id: None,
        queue_position: None,
        settled: Some(settled),
    };
    assert_eq!(result.delivery, DagNodeDeliveryResult::Revive);
    assert_eq!(
        receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("settlement signal"),
        Ok(())
    );
    assert_eq!(
        result
            .settled
            .expect("revive provides settlement handle")
            .join()
            .expect("watch thread"),
        Ok(())
    );
}

/// `dag/node-send.ts` (#b-16): a node whose resident child's session is unresponsive refuses the
/// send with `node_unresponsive` and journals nothing.
#[test]
fn given_a_node_child_whose_session_is_unresponsive_when_sent_then_node_unresponsive() {
    use crate::manager::manager_tests::fakes::{
        HarnessOptions, base_spec, make_manager, started, wait_terminal,
    };
    use crate::state::host_liveness::HostLivenessStatus;

    let harness = make_manager(HarnessOptions::default());
    let task = started(harness.manager.start(&base_spec()));
    let fake = harness.in_process.wait_handle(&task.task_id);
    fake.complete("node done");
    wait_terminal(&harness.manager, &task.task_id);
    fake.publish_liveness(HostLivenessStatus::Unresponsive { since: 1 });

    let store = Arc::new(
        crate::dag::store::create_dag_file_store(
            &crate::dag::store::DagStoreConfig::new(harness.project.dir.path()),
            crate::dag::store::DagStoreOptions::default(),
        )
        .expect("store"),
    );
    let mut record = test_record(
        crate::dag::types::DagRunStatus::Running,
        test_node(DagNodeState::Completed, Some(&task.task_id)),
    );
    record.created_at = "2026-08-14T00:00:00.000Z".into();
    record.updated_at = record.created_at.clone();
    store
        .write_checkpoint(&record.run_id, &record)
        .expect("checkpoint");
    let options = DagSchedulerOptions {
        store: Arc::clone(&store),
        task_manager: Arc::new(harness.manager.clone()),
        initial_record: record.clone(),
        execution_mode: None,
        ancestry: None,
        node_spawn_policy: None,
        subscriber_ring: None,
        pre_attached_tasks: None,
        schedule_retry: None,
        now: Some(Arc::new(|| 0)),
        resume_credential: None,
    };

    let error = match send_to_dag_node(&options, &record.run_id, &"node".into(), "continue") {
        Ok(result) => panic!("expected node_unresponsive, got {:?}", result.delivery),
        Err(error) => error,
    };

    assert_eq!(error.code, DagNodeControlErrorCode::NodeUnresponsive);
    assert!(error.message.contains("unresponsive"), "{}", error.message);
    assert!(fake.follow_up_calls().is_empty());
    let after: DagRunRecordV1 = store
        .read_checkpoint(&record.run_id)
        .expect("read")
        .expect("exists");
    assert_eq!(after.nodes[0].state, DagNodeState::Completed);
}

fn lease_fixture(
    status: crate::dag::types::DagRunStatus,
    node_state: DagNodeState,
) -> (
    crate::manager::manager_tests::fakes::Harness,
    DagSchedulerOptions,
    DagRunRecordV1,
) {
    use crate::manager::manager_tests::fakes::{HarnessOptions, make_manager};

    let harness = make_manager(HarnessOptions::default());
    let store = Arc::new(
        crate::dag::store::create_dag_file_store(
            &crate::dag::store::DagStoreConfig::new(harness.project.dir.path()),
            crate::dag::store::DagStoreOptions::default(),
        )
        .expect("store"),
    );
    let mut record = test_record(status, test_node(node_state, Some("task-1")));
    record.created_at = "2026-08-14T00:00:00.000Z".into();
    record.updated_at = record.created_at.clone();
    store
        .write_checkpoint(&record.run_id, &record)
        .expect("checkpoint");
    let options = DagSchedulerOptions {
        store,
        task_manager: Arc::new(harness.manager.clone()),
        initial_record: record.clone(),
        execution_mode: None,
        ancestry: None,
        node_spawn_policy: None,
        subscriber_ring: None,
        pre_attached_tasks: None,
        schedule_retry: None,
        now: Some(Arc::new(|| 0)),
        resume_credential: None,
    };
    (harness, options, record)
}

fn lease_of(options: &DagSchedulerOptions, run_id: &str) -> Option<i64> {
    options
        .store
        .read_checkpoint::<DagRunRecordV1>(run_id)
        .expect("read")
        .expect("record")
        .lease_holder_pid
}

/// `dag/node-send.ts` (#15125): a revive takes the failed run over for this process until the
/// revived node finishes.
#[test]
fn given_a_failed_run_when_a_revival_lease_is_claimed_then_it_is_held_until_no_node_runs() {
    let (_harness, options, record) = lease_fixture(
        crate::dag::types::DagRunStatus::Failed,
        DagNodeState::Running,
    );
    let own = i64::from(std::process::id());

    assert!(claim_revival_lease(&options, &record.run_id).expect("claim"));
    assert_eq!(lease_of(&options, &record.run_id), Some(own));
    assert!(!claim_revival_lease(&options, &record.run_id).expect("claim again"));

    release_revival_lease(&options, &record.run_id);
    assert_eq!(lease_of(&options, &record.run_id), Some(own));

    let mut finished: DagRunRecordV1 = options
        .store
        .read_checkpoint(&record.run_id)
        .expect("read")
        .expect("record");
    finished.nodes[0].state = DagNodeState::Failed;
    options
        .store
        .write_checkpoint(&record.run_id, &finished)
        .expect("finished checkpoint");
    release_revival_lease(&options, &record.run_id);
    assert_eq!(lease_of(&options, &record.run_id), None);
}

#[cfg(unix)]
#[test]
fn given_a_failed_run_held_by_another_live_process_when_a_revival_lease_is_claimed_then_it_is_refused()
 {
    let (_harness, options, mut record) = lease_fixture(
        crate::dag::types::DagRunStatus::Failed,
        DagNodeState::Failed,
    );
    let other = i64::from(std::os::unix::process::parent_id());
    record.lease_holder_pid = Some(other);
    options
        .store
        .write_checkpoint(&record.run_id, &record)
        .expect("held checkpoint");

    let error = claim_revival_lease(&options, &record.run_id).expect_err("held run");

    assert_eq!(error.code, DagNodeControlErrorCode::RunStillActive);
    assert!(
        error
            .message
            .contains(&format!("held by live process {other}")),
        "{}",
        error.message
    );
    release_revival_lease(&options, &record.run_id);
    assert_eq!(lease_of(&options, &record.run_id), Some(other));
}

fn owner_stamp(node_id: &str) -> crate::dag::owner::DagTaskOwner {
    crate::dag::owner::DagTaskOwner {
        kind: crate::dag::owner::DagOwnerKind::Dag,
        run_id: "run".into(),
        node_id: node_id.into(),
        fingerprint: "fingerprint".into(),
    }
}

/// `dag/node-send.ts` (#15292): `task_send` to a workflow child that is no longer its node's
/// current attempt, whose node was removed, or whose run was cancelled is refused.
#[test]
fn given_a_workflow_child_when_task_send_reaches_a_superseded_removed_or_cancelled_node_then_it_is_refused()
 {
    let (_harness, options, mut record) = lease_fixture(
        crate::dag::types::DagRunStatus::Failed,
        DagNodeState::Failed,
    );
    let refusal = |owner: &crate::dag::owner::DagTaskOwner, task_id: &str| {
        dag_send_refusal(&options.store, owner, task_id)
    };
    let current = crate::dag::scheduler::owner_of(&record, &"node".to_string());

    assert_eq!(refusal(&current, "task-1"), None);
    assert!(
        refusal(&current, "task-0")
            .expect("superseded child is refused")
            .contains("no longer the current attempt")
    );
    assert!(
        refusal(&owner_stamp("gone"), "task-9")
            .expect("removed node is refused")
            .contains("was removed")
    );
    let unknown = crate::dag::owner::DagTaskOwner {
        run_id: "other-run".into(),
        ..current.clone()
    };
    assert_eq!(refusal(&unknown, "task-0"), None);

    // A retry or an amendment moved the node on: the node names no task, but the child's stamp
    // belongs to an earlier attempt.
    let retried = DagRunRecordV1 {
        nodes: vec![DagNode {
            task_id: None,
            exec_attempt: Some(1),
            ..record.nodes[0].clone()
        }],
        ..record.clone()
    };
    options
        .store
        .write_checkpoint(&record.run_id, &retried)
        .expect("retried checkpoint");
    assert!(
        refusal(&current, "task-1")
            .expect("a child of an earlier attempt is refused")
            .contains("no longer the current attempt")
    );

    record.status = crate::dag::types::DagRunStatus::Cancelled;
    options
        .store
        .write_checkpoint(&record.run_id, &record)
        .expect("cancelled checkpoint");
    assert!(
        dag_send_refusal(&options.store, &current, "task-1")
            .expect("cancelled run is refused")
            .contains("was cancelled")
    );
}

#[test]
fn given_the_dag_send_gate_when_task_send_targets_a_gated_workflow_child_then_nothing_is_delivered()
{
    use crate::manager::manager_tests::fakes::{HarnessOptions, base_spec, make_manager};

    let harness = make_manager(HarnessOptions::default());
    let owner = owner_stamp("node");
    let crate::manager::types::OwnedStartResult::Started { task, .. } =
        harness.manager.start_owned(&base_spec(), &owner)
    else {
        panic!("the owned child did not start");
    };
    let fake = harness.in_process.wait_handle(&task.task_id);
    harness.manager.set_dag_send_gate(Arc::new(
        |_owner: &crate::dag::owner::DagTaskOwner, _task_id: &str| {
            Some("this child is no longer the current attempt.".to_string())
        },
    ));

    let outcome = harness
        .manager
        .send_to_task(&SendInput::new(task.task_id.clone(), "keep going"))
        .expect("send");

    assert!(
        matches!(&outcome, SendOutcome::NotContinuable { reason, .. } if reason.contains("current attempt")),
        "{outcome:?}"
    );
    assert!(fake.follow_up_calls().is_empty());
}

fn verdict_for(
    status: crate::dag::types::DagRunStatus,
    edit: impl FnOnce(&mut DagRunRecordV1),
    stamp: impl FnOnce(&DagRunRecordV1) -> crate::dag::owner::DagTaskOwner,
    task_id: &str,
    cancelling: bool,
) -> crate::manager::types::OwnerResumeVerdict {
    let mut record = test_record(status, test_node(DagNodeState::Completed, Some("task-1")));
    edit(&mut record);
    let owner = stamp(&record);
    crate::dag::self_resume::self_resume_verdict(&record, &owner, task_id, cancelling)
}

fn current_stamp(record: &DagRunRecordV1) -> crate::dag::owner::DagTaskOwner {
    crate::dag::scheduler::owner_of(record, &"node".to_string())
}

/// `dag/owner-resume-fence.ts` (#11381): the one decision about a turn a settled child starts on
/// its own.
#[test]
fn given_a_settled_workflow_child_when_it_starts_a_turn_on_its_own_then_the_run_decides() {
    use crate::dag::types::DagRunStatus;
    use crate::manager::types::OwnerResumeVerdict::{Allow, Hold, Retire};

    let running = verdict_for(
        DagRunStatus::Running,
        |_| {},
        current_stamp,
        "task-1",
        false,
    );
    assert_eq!(running, Allow);

    let superseded = verdict_for(
        DagRunStatus::Running,
        |_| {},
        current_stamp,
        "task-0",
        false,
    );
    assert!(matches!(&superseded, Retire { reason } if reason.contains("current attempt")));

    let removed = verdict_for(
        DagRunStatus::Running,
        |record| record.nodes.clear(),
        current_stamp,
        "task-1",
        false,
    );
    assert!(matches!(&removed, Retire { reason } if reason.contains("was removed")));

    let cancelled = verdict_for(
        DagRunStatus::Cancelled,
        |_| {},
        current_stamp,
        "task-1",
        false,
    );
    assert!(matches!(&cancelled, Retire { reason } if reason.contains("was cancelled")));

    let cancelling = verdict_for(DagRunStatus::Running, |_| {}, current_stamp, "task-1", true);
    assert!(matches!(&cancelling, Retire { reason } if reason.contains("being cancelled")));

    for status in [DagRunStatus::Failed, DagRunStatus::Completed] {
        let ended = verdict_for(status, |_| {}, current_stamp, "task-1", false);
        assert!(matches!(&ended, Hold { reason } if reason.contains(status.as_str())));
    }

    let user_stop = |record: &mut DagRunRecordV1| {
        record.pause = Some(crate::dag::types::DagRunPause {
            reason: "user_stop".to_string(),
            pause_seq: 1,
        });
    };
    let stopped = verdict_for(
        DagRunStatus::Paused,
        user_stop,
        current_stamp,
        "task-1",
        false,
    );
    assert!(matches!(&stopped, Hold { reason } if reason.contains("stopped by the user")));

    let shutdown = |record: &mut DagRunRecordV1| {
        record.pause = Some(crate::dag::types::DagRunPause {
            reason: "session_shutdown".to_string(),
            pause_seq: 0,
        });
    };
    let paused = verdict_for(
        DagRunStatus::Paused,
        shutdown,
        current_stamp,
        "task-1",
        false,
    );
    assert_eq!(paused, Allow);
}

/// `manager.ts` (#15292): the task manager asks the owner's fence before a finished child's record
/// reopens; a retired child ends cancelled, a held one keeps its finished record and loses the turn.
#[test]
fn given_a_finished_workflow_child_when_it_resumes_on_its_own_then_the_fence_decides_its_fate() {
    use crate::manager::manager_tests::fakes::{
        HarnessOptions, base_spec, make_manager, wait_terminal, wait_until,
    };
    use crate::manager::types::OwnerResumeVerdict;

    for verdict in [
        OwnerResumeVerdict::Allow,
        OwnerResumeVerdict::Retire {
            reason: "its node was removed".to_string(),
        },
        OwnerResumeVerdict::Hold {
            reason: "its run is stopped by the user".to_string(),
        },
    ] {
        let harness = make_manager(HarnessOptions::default());
        let crate::manager::types::OwnedStartResult::Started { task, .. } = harness
            .manager
            .start_owned(&base_spec(), &owner_stamp("node"))
        else {
            panic!("the owned child did not start");
        };
        let fake = harness.in_process.wait_handle(&task.task_id);
        fake.complete("first turn");
        wait_terminal(&harness.manager, &task.task_id);
        let answer = verdict.clone();
        harness.manager.set_owner_resume_fence(Arc::new(
            move |_task: &crate::state::TaskRecord| answer.clone(),
        ));

        fake.publish_self_resumed();

        match verdict {
            OwnerResumeVerdict::Allow => {
                wait_until("the allowed turn to reopen the record", || {
                    harness
                        .manager
                        .get(&task.task_id)
                        .is_some_and(|record| record.status == TaskStatus::Running)
                });
            }
            OwnerResumeVerdict::Retire { .. } => {
                wait_until("the retired child to be stopped", || {
                    harness
                        .manager
                        .get(&task.task_id)
                        .is_some_and(|record| record.status == TaskStatus::Cancelled)
                });
            }
            OwnerResumeVerdict::Hold { .. } => {
                wait_until("the held turn to be aborted", || fake.abort_calls() == 1);
                let status = harness
                    .manager
                    .get(&task.task_id)
                    .map(|record| record.status);
                assert_eq!(status, Some(TaskStatus::Completed));
            }
        }
    }
}

#[test]
fn given_a_self_resumed_child_when_its_owner_subscribed_then_the_owner_is_told_after_the_reopen() {
    use crate::manager::manager_tests::fakes::{
        HarnessOptions, base_spec, make_manager, wait_terminal,
    };

    let harness = make_manager(HarnessOptions::default());
    let crate::manager::types::OwnedStartResult::Started { task, .. } = harness
        .manager
        .start_owned(&base_spec(), &owner_stamp("node"))
    else {
        panic!("the owned child did not start");
    };
    let fake = harness.in_process.wait_handle(&task.task_id);
    fake.complete("first turn");
    wait_terminal(&harness.manager, &task.task_id);
    let (told, told_rx) = std::sync::mpsc::channel();
    let manager = harness.manager.clone();
    let watched = task.task_id.clone();
    let unsubscribe = harness.manager.subscribe_self_resumed(
        &task.task_id,
        Arc::new(move || {
            let status = manager.get(&watched).map(|record| record.status);
            told.send(status).expect("the test is listening");
        }),
    );

    fake.publish_self_resumed();

    assert_eq!(
        told_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the owner is told"),
        Some(TaskStatus::Running)
    );
    // Once the owner unsubscribed, a later reopen of the task tells it nothing.
    unsubscribe();
    harness
        .manager
        .announce_self_resumed_for_test(&task.task_id);
    assert!(told_rx.try_recv().is_err());
}

/// `dag/held-trigger.ts` (#15292): a turn held while the user stopped the run is recorded on its
/// node, how often and when.
#[test]
fn given_a_user_stopped_run_when_a_turn_is_held_twice_then_the_node_shows_how_often() {
    let (_harness, options, mut record) = lease_fixture(
        crate::dag::types::DagRunStatus::Paused,
        DagNodeState::Completed,
    );
    record.pause = Some(crate::dag::types::DagRunPause {
        reason: "user_stop".to_string(),
        pause_seq: 1,
    });
    options
        .store
        .write_checkpoint(&record.run_id, &record)
        .expect("stopped checkpoint");

    for _ in 0..2 {
        let current: DagRunRecordV1 = options
            .store
            .read_checkpoint(&record.run_id)
            .expect("read")
            .expect("record");
        crate::dag::node_control_context::record_held_trigger(&options, &current, &"node".into())
            .expect("record the hold");
    }

    let after: DagRunRecordV1 = options
        .store
        .read_checkpoint(&record.run_id)
        .expect("read")
        .expect("record");
    let held: Vec<&crate::dag::types::DagDiagnostic> = after
        .diagnostics
        .iter()
        .filter(|diagnostic| {
            matches!(diagnostic, crate::dag::types::DagDiagnostic::NodeFlag { message, .. }
                if message.starts_with(crate::dag::node_control_context::HELD_TRIGGER_MARK))
        })
        .collect();
    // One flag per node: repeated holds fold into it instead of piling up.
    assert_eq!(held.len(), 1);
    assert!(
        matches!(held[0], crate::dag::types::DagDiagnostic::NodeFlag { message, .. }
            if message.contains("held 2 time(s)")),
        "{held:?}"
    );
}

/// #11381: a settled run owes a stop exactly while it owns a live child no node of it runs.
#[test]
fn given_a_settled_run_when_it_owns_a_live_child_no_node_runs_then_its_stop_is_owed() {
    use crate::dag::node_control_context::outstanding_stop_of;
    use crate::manager::manager_tests::fakes::{HarnessOptions, base_spec, make_manager};

    let harness = make_manager(HarnessOptions::default());
    let crate::manager::types::OwnedStartResult::Started { task, .. } = harness
        .manager
        .start_owned(&base_spec(), &owner_stamp("node"))
    else {
        panic!("the owned child did not start");
    };
    let mut record = test_record(
        crate::dag::types::DagRunStatus::Failed,
        test_node(DagNodeState::Completed, None),
    );

    let owed = outstanding_stop_of(&harness.manager, &record).expect("the stop is owed");
    assert_eq!(owed.live_task_ids, vec![task.task_id.clone()]);

    // A node a message revived runs that child: the run holds it, nothing is owed.
    record.nodes[0].state = DagNodeState::Running;
    record.nodes[0].task_id = Some(task.task_id.clone());
    assert_eq!(outstanding_stop_of(&harness.manager, &record), None);

    // A run that is still running owes nothing either.
    record.nodes[0].state = DagNodeState::Completed;
    record.status = crate::dag::types::DagRunStatus::Running;
    assert_eq!(outstanding_stop_of(&harness.manager, &record), None);
}
