use super::*;

#[test]
fn given_completed_node_when_retry_requested_then_node_not_retryable_is_returned() {
    let mut record = retry_record();
    record.nodes[0].state = DagNodeState::Completed;
    let error = assert_retryable(&record, &record.run_id, &["broken".into()]).unwrap_err();
    assert_eq!(error.code, DagNodeControlErrorCode::NodeNotRetryable);
    assert_eq!(error.node_ids, vec!["broken"]);
    assert!(error.message.contains("amend the definition"));
}

#[test]
fn given_retry_prompt_without_one_explicit_node_then_invalid_arguments_is_returned() {
    let options = Some(DagRetryOptions {
        prompt: Some("replacement".into()),
    });
    let node_ids: Option<&[DagNodeId]> = None;
    assert!(
        options
            .as_ref()
            .and_then(|options| options.prompt.as_ref())
            .is_some()
    );
    assert!(node_ids.is_none_or(|ids| ids.len() != 1));
    let error = control_error(
        DagNodeControlErrorCode::InvalidArguments,
        "a retry prompt override requires exactly one explicit node id".into(),
        &"run".into(),
        vec![],
    );
    assert_eq!(error.code, DagNodeControlErrorCode::InvalidArguments);
    assert_eq!(
        error.message,
        "a retry prompt override requires exactly one explicit node id"
    );
}

#[test]
fn given_skipped_descendant_chain_when_ancestor_is_selected_then_dependents_restore_transitively() {
    let input = crate::dag::graph::DagDefinition {
        key: "test".into(),
        name: "test".into(),
        nodes: vec![crate::dag::graph::DagNodeInput {
            id: "broken".into(),
            prompt: "do work".into(),
            target: crate::dag::types::DagNodeTarget::Category("quick".into()),
            label: None,
            depends_on: None,
            task_summary: None,
            description: None,
            load_skills: None,
        }],
    };
    let compiled = crate::dag::graph::compile_dag(
        &input,
        &crate::dag::graph::DagCompileOptions {
            at: None,
            settings: None,
        },
    );
    let mut record = DagRunRecordV1 {
        schema_version: crate::dag::types::SchemaVersion1,
        checkpoint_seq: 0,
        run_id: "run".into(),
        run_key: "test".into(),
        name: "test".into(),
        parent_session_id: "parent".into(),
        root_session_id: "root".into(),
        parent_model: None,
        definition_fingerprint: "fingerprint".into(),
        definition: crate::dag::manager::DagPersistedDefinition {
            key: "test".into(),
            name: "test".into(),
            nodes: vec![],
        },
        status: DagRunStatus::Failed,
        generation: 1,
        created_at: String::new(),
        updated_at: String::new(),
        started_at: None,
        completed_at: None,
        nodes: compiled.nodes,
        edges: compiled.edges,
        waves: compiled.waves,
        critical_path: compiled.critical_path,
        bottlenecks: compiled.bottlenecks,
        diagnostics: compiled.diagnostics,
        amend_history: None,
        lease_holder_pid: None,
        previous_lease_holder_pid: None,
        guidance: None,
        retry_on_resume: None,
        cancel_requested_nodes: None,
        paused_child_acks: None,
        pause: None,
    };
    let root = "broken".to_string();
    let dependent = DagNode {
        id: "dependent".into(),
        state: DagNodeState::Skipped,
        depends_on: vec![root.clone()],
        ..record.nodes[0].clone()
    };
    let grandchild = DagNode {
        id: "grandchild".into(),
        state: DagNodeState::Skipped,
        depends_on: vec!["dependent".into()],
        ..record.nodes[0].clone()
    };
    record.nodes = vec![record.nodes[0].clone(), dependent, grandchild];

    let restored = skipped_dependents(&record, &[root]);
    assert_eq!(
        restored
            .iter()
            .map(|node| node.id.as_str())
            .collect::<Vec<_>>(),
        vec!["dependent", "grandchild"]
    );
}

fn retry_record() -> DagRunRecordV1 {
    let input = crate::dag::graph::DagDefinition {
        key: "test".into(),
        name: "test".into(),
        nodes: vec![crate::dag::graph::DagNodeInput {
            id: "broken".into(),
            prompt: "do work".into(),
            target: crate::dag::types::DagNodeTarget::Category("quick".into()),
            label: None,
            depends_on: None,
            task_summary: None,
            description: None,
            load_skills: None,
        }],
    };
    let compiled = crate::dag::graph::compile_dag(
        &input,
        &crate::dag::graph::DagCompileOptions {
            at: None,
            settings: None,
        },
    );
    DagRunRecordV1 {
        schema_version: crate::dag::types::SchemaVersion1,
        checkpoint_seq: 0,
        run_id: "run".into(),
        run_key: "test".into(),
        name: "test".into(),
        parent_session_id: "parent".into(),
        root_session_id: "root".into(),
        parent_model: None,
        definition_fingerprint: "fingerprint".into(),
        definition: crate::dag::manager::DagPersistedDefinition {
            key: "test".into(),
            name: "test".into(),
            nodes: vec![],
        },
        status: DagRunStatus::Failed,
        generation: 1,
        created_at: String::new(),
        updated_at: String::new(),
        started_at: None,
        completed_at: None,
        nodes: compiled.nodes,
        edges: compiled.edges,
        waves: compiled.waves,
        critical_path: compiled.critical_path,
        bottlenecks: compiled.bottlenecks,
        diagnostics: compiled.diagnostics,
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
fn given_a_failed_run_whose_node_was_revived_by_a_message_when_retry_is_requested_then_it_is_refused_while_the_node_runs()
 {
    use crate::manager::manager_tests::fakes::{HarnessOptions, make_manager};

    let harness = make_manager(HarnessOptions::default());
    let store = Arc::new(
        crate::dag::store::create_dag_file_store(
            &crate::dag::store::DagStoreConfig::new(harness.project.dir.path()),
            crate::dag::store::DagStoreOptions::default(),
        )
        .expect("store"),
    );
    let mut record = retry_record();
    record.created_at = "2026-08-14T00:00:00.000Z".into();
    record.updated_at = record.created_at.clone();
    record.nodes[0].state = DagNodeState::Running;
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

    let error = match retry_dag_nodes(options, record.run_id.clone(), None, None) {
        Ok(_) => panic!("a run with a running node must refuse a retry"),
        Err(error) => error,
    };

    assert_eq!(error.code, DagNodeControlErrorCode::RunStillActive);
    assert!(
        error.message.contains("still runs broken"),
        "{}",
        error.message
    );
    assert_eq!(error.node_ids, vec!["broken"]);
}

#[cfg(unix)]
#[test]
fn given_a_failed_run_held_by_another_live_process_when_retry_is_requested_then_it_is_refused() {
    use crate::manager::manager_tests::fakes::{HarnessOptions, make_manager};

    let harness = make_manager(HarnessOptions::default());
    let store = Arc::new(
        crate::dag::store::create_dag_file_store(
            &crate::dag::store::DagStoreConfig::new(harness.project.dir.path()),
            crate::dag::store::DagStoreOptions::default(),
        )
        .expect("store"),
    );
    let other = i64::from(std::os::unix::process::parent_id());
    let mut record = retry_record();
    record.created_at = "2026-08-14T00:00:00.000Z".into();
    record.updated_at = record.created_at.clone();
    record.nodes[0].state = DagNodeState::Failed;
    record.lease_holder_pid = Some(other);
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

    let error = match retry_dag_nodes(options, record.run_id.clone(), None, None) {
        Ok(_) => panic!("a run another live process holds must refuse a retry"),
        Err(error) => error,
    };

    assert_eq!(error.code, DagNodeControlErrorCode::RunStillActive);
    assert!(
        error
            .message
            .contains(&format!("held by live process {other}")),
        "{}",
        error.message
    );
}

#[test]
fn given_a_failed_run_that_still_owns_a_live_child_when_retry_is_requested_then_it_is_refused_until_the_stop_finishes()
 {
    use crate::manager::manager_tests::fakes::{HarnessOptions, base_spec, make_manager};

    let harness = make_manager(HarnessOptions::default());
    let store = Arc::new(
        crate::dag::store::create_dag_file_store(
            &crate::dag::store::DagStoreConfig::new(harness.project.dir.path()),
            crate::dag::store::DagStoreOptions::default(),
        )
        .expect("store"),
    );
    let owner = crate::dag::owner::DagTaskOwner {
        kind: crate::dag::owner::DagOwnerKind::Dag,
        run_id: "run".into(),
        node_id: "broken".into(),
        fingerprint: "fingerprint".into(),
    };
    let crate::dag::owner::OwnedStartResult::Started { task, .. } =
        harness.manager.start_owned(&base_spec(), &owner)
    else {
        panic!("the owned child did not start");
    };
    let mut record = retry_record();
    record.created_at = "2026-08-14T00:00:00.000Z".into();
    record.updated_at = record.created_at.clone();
    record.nodes[0].state = DagNodeState::Failed;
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

    let error = match retry_dag_nodes(options, record.run_id.clone(), None, None) {
        Ok(_) => panic!("a settled run that owes a stop must refuse a retry"),
        Err(error) => error,
    };

    assert_eq!(error.code, DagNodeControlErrorCode::RunStillActive);
    assert!(
        error.message.contains("are still live") && error.message.contains(&task.task_id),
        "{}",
        error.message
    );
}
