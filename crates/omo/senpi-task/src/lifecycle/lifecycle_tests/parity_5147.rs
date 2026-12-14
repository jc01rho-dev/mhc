use super::*;
use crate::lifecycle::types::SuspendInput;
use crate::state::SuspensionReason;

#[test]
fn session_quit_deferral_is_replaced_but_specific_markers_survive() {
    for reason in [
        None,
        Some(SuspensionReason::SessionQuit),
        Some(SuspensionReason::RevivalDeferred),
        Some(SuspensionReason::HostDraining),
    ] {
        let temp = temp_store();
        let registry = Arc::new(FakeRegistry::default());
        let lifecycle = lifecycle(&temp.store, &registry, default_settings());
        let mut record = seed_record(
            &temp.store,
            Seed {
                task_id: "st_0000a001",
                residency_state: Some(ResidencyState::PersistedOnly),
                ..Default::default()
            },
        );
        record.suspension_reason = reason;
        temp.store.replace(&record).expect("replace");
        crate::lifecycle::host_session_record::mark_revival_deferred(
            lifecycle.context(),
            "st_0000a001",
            "run_paused",
        )
        .expect("mark");
        let fresh = temp
            .store
            .load("st_0000a001")
            .expect("load")
            .expect("record");
        assert_eq!(
            fresh.suspension_reason,
            Some(if reason == Some(SuspensionReason::HostDraining) {
                SuspensionReason::HostDraining
            } else {
                SuspensionReason::RevivalDeferred
            })
        );
    }
}

#[test]
fn detached_rollback_restores_absent_accumulated_cost_and_burns_epoch() {
    let temp = temp_store();
    let registry = Arc::new(FakeRegistry::default());
    let lifecycle = lifecycle(&temp.store, &registry, default_settings());
    let mut prior = seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a001",
            residency_state: Some(ResidencyState::PersistedOnly),
            ..Default::default()
        },
    );
    prior.run_stats = Some(crate::state::TaskRunStats {
        cost_usd: Some(0.25),
        ..Default::default()
    });
    temp.store.replace(&prior).expect("prior");
    let mut speculative = prior.clone();
    speculative.status = TaskStatus::Running;
    speculative.notification.run_epoch += 1;
    speculative.prior_runs_cost_usd = Some(0.25);
    speculative.run_stats = None;
    speculative.residency_state = ResidencyState::Resident;
    speculative.host_pid = Some(lifecycle.context().host_pid);
    temp.store.replace(&speculative).expect("speculative");
    assert_eq!(
        lifecycle
            .rollback_detached_revival(&prior)
            .expect("rollback"),
        crate::lifecycle::revive_detached::DetachedRevivalRollbackResult::RolledBack
    );
    let fresh = temp
        .store
        .load("st_0000a001")
        .expect("load")
        .expect("record");
    assert_eq!(fresh.prior_runs_cost_usd, None);
    assert_eq!(fresh.run_stats, prior.run_stats);
    assert_eq!(fresh.burnt_epoch, Some(1.0));
}

/// #12077: a stop accepted on the revived run owns its ending, so the cold rollback leaves that run
/// alone instead of restoring the finished one over it.
#[test]
fn detached_rollback_leaves_a_run_whose_stop_was_accepted_alone() {
    let temp = temp_store();
    let registry = Arc::new(FakeRegistry::default());
    let lifecycle = lifecycle(&temp.store, &registry, default_settings());
    let prior = seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a001",
            residency_state: Some(ResidencyState::PersistedOnly),
            ..Default::default()
        },
    );
    let mut speculative = prior.clone();
    speculative.status = TaskStatus::Running;
    speculative.notification.run_epoch += 1;
    speculative.residency_state = ResidencyState::Resident;
    speculative.host_pid = Some(lifecycle.context().host_pid);
    speculative.cancel_requested = Some(crate::state::CancelRequest {
        requested_at: iso(0),
        reason: None,
    });
    temp.store.replace(&speculative).expect("speculative");

    assert_eq!(
        lifecycle
            .rollback_detached_revival(&prior)
            .expect("rollback"),
        crate::lifecycle::revive_detached::DetachedRevivalRollbackResult::NotOwner
    );

    let fresh = temp
        .store
        .load("st_0000a001")
        .expect("load")
        .expect("record");
    assert_eq!(fresh.status, TaskStatus::Running);
    assert_eq!(fresh.notification.run_epoch, 1);
    assert!(fresh.cancel_requested.is_some());
    assert_eq!(fresh.burnt_epoch, None);
}

#[test]
fn explicit_stopped_owner_cancels_pending_children_before_parking() {
    let temp = temp_store();
    let registry = Arc::new(FakeRegistry::default());
    let lifecycle = lifecycle(&temp.store, &registry, default_settings());
    seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a002",
            status: Some(TaskStatus::Cancelled),
            ..Default::default()
        },
    );
    seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a001",
            status: Some(TaskStatus::Pending),
            host_pid: Some(lifecycle.context().host_pid),
            ..Default::default()
        },
    );
    let result = lifecycle
        .suspend_on_session_shutdown(&SuspendInput {
            parent_session_id: "parent-1".into(),
            own_task_id: Some("st_0000a002".into()),
            reason: "quit".into(),
        })
        .expect("shutdown");
    assert_eq!(result.stopped_owner.as_deref(), Some("st_0000a002"));
    assert_eq!(result.disposed, 1);
    assert_eq!(result.suspended_pending, 0);
    assert_eq!(
        temp.store
            .load("st_0000a001")
            .expect("load")
            .expect("st_0000a001")
            .status,
        TaskStatus::Cancelled
    );
}

#[test]
fn quit_stamps_pending_without_changing_its_status() {
    for reason in ["quit", "reload"] {
        let temp = temp_store();
        let registry = Arc::new(FakeRegistry::default());
        let lifecycle = lifecycle(&temp.store, &registry, default_settings());
        seed_record(
            &temp.store,
            Seed {
                task_id: "st_0000a001",
                status: Some(TaskStatus::Pending),
                host_pid: Some(lifecycle.context().host_pid),
                ..Default::default()
            },
        );
        lifecycle
            .suspend_on_session_shutdown(&SuspendInput {
                parent_session_id: "parent-1".into(),
                own_task_id: None,
                reason: reason.into(),
            })
            .expect("shutdown");
        let fresh = temp
            .store
            .load("st_0000a001")
            .expect("load")
            .expect("st_0000a001");
        assert_eq!(fresh.status, TaskStatus::Pending);
        assert_eq!(
            fresh.suspension_reason,
            (reason == "quit").then_some(SuspensionReason::SessionQuit)
        );
    }
}

#[test]
fn suspended_expiry_clears_queue_and_reports_the_same_count() {
    let temp = temp_store();
    let registry = Arc::new(FakeRegistry::default());
    let lifecycle = lifecycle(&temp.store, &registry, default_settings());
    let mut record = seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a001",
            status: Some(TaskStatus::Running),
            residency_state: Some(ResidencyState::PersistedOnly),
            ..Default::default()
        },
    );
    record.pending_steering = Some(vec![
        crate::state::PendingSteeringEntry::new(
            "one".into(),
            "first".into(),
            crate::state::DeliverAs::Steer,
        ),
        crate::state::PendingSteeringEntry::new(
            "two".into(),
            "late".into(),
            crate::state::DeliverAs::Steer,
        ),
    ]);
    temp.store.replace(&record).expect("replace");
    crate::lifecycle::suspended_expiry::expire_suspended_child(
        lifecycle.context(),
        &record,
        &|| true,
    )
    .expect("expire");
    let fresh = temp
        .store
        .load("st_0000a001")
        .expect("load")
        .expect("st_0000a001");
    assert_eq!(fresh.pending_steering, None);
    assert_eq!(fresh.status, TaskStatus::Error);
    assert!(read_events(&temp.store, "st_0000a001").contains(&"suspended_unresumable".into()));
}

#[test]
fn paused_recovery_renews_deadline_instead_of_ending_child() {
    let temp = temp_store();
    let registry = Arc::new(FakeRegistry::default());
    let now = Arc::new(std::sync::atomic::AtomicI64::new(5_000_000));
    let mut deps = LifecycleDeps::new(temp.store.clone(), registry, default_settings());
    let clock = now.clone();
    deps.now = Some(Arc::new(move || {
        clock.load(std::sync::atomic::Ordering::SeqCst)
    }));
    deps.respawn = Some(Arc::new(|_, _| crate::lifecycle::RespawnResult::Failed {
        disposition: crate::lifecycle::port::RespawnDisposition::Retryable,
        code: crate::lifecycle::port::RespawnFailureCode::RunPaused,
        reason: "run_paused".into(),
    }));
    deps.reattach = Some(Arc::new(|_, _| panic!("paused child must not attach")));
    let context = crate::lifecycle::resolve_context(deps);
    context
        .live_parents
        .lock()
        .expect("parents")
        .insert("parent-1".into());
    let mut record = seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a001",
            status: Some(TaskStatus::Running),
            residency_state: Some(ResidencyState::PersistedOnly),
            ..Default::default()
        },
    );
    record.spawn_spec = Some(crate::state::TaskSpawnSpec::V1(crate::state::SpawnSpecV1 {
        cwd: "/tmp".into(),
        prompt: "resume".into(),
        instructions: None,
        member_scoped_tool_names: None,
        isolation: None,
    }));
    temp.store.replace(&record).expect("replace");
    let recovery = crate::lifecycle::live_parent_recovery::LiveParentRecovery::default();
    recovery.scan(&context).expect("first scan");
    now.fetch_add(300_000, std::sync::atomic::Ordering::SeqCst);
    recovery.scan(&context).expect("deadline scan");
    let fresh = temp
        .store
        .load("st_0000a001")
        .expect("load")
        .expect("child");
    assert_eq!(fresh.status, TaskStatus::Running);
    assert_eq!(fresh.failure_kind, None);
    assert_eq!(fresh.revival_deferred_reason.as_deref(), Some("run_paused"));
    assert_eq!(fresh.recovery_deadline_at, Some(5_600_000.0));
}

#[test]
fn paused_orphan_is_parked_for_its_run_never_disposed_or_lost() {
    let temp = temp_store();
    let registry = Arc::new(FakeRegistry::default());
    let mut deps = LifecycleDeps::new(temp.store.clone(), registry, default_settings());
    deps.signaller = Some(FakeSignaller::alive([]));
    deps.respawn = Some(Arc::new(|_, _| {
        panic!("a paused orphan must be parked, never revived")
    }));
    deps.reattach = Some(Arc::new(|_, _| panic!("paused child must not attach")));
    let lifecycle = create_task_lifecycle(deps);
    seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a001",
            status: Some(TaskStatus::Paused),
            ..Default::default()
        },
    );
    let directory =
        crate::lifecycle::reconcile::child_session_dir(temp.store.state_dir(), "st_0000a001");
    std::fs::create_dir_all(&directory).expect("sessions");
    std::fs::write(directory.join("child.jsonl"), "{}\n").expect("transcript");
    let result = lifecycle
        .reconcile_on_session_start(None)
        .expect("reconcile");
    let outcome = result
        .outcomes
        .iter()
        .find(|outcome| outcome.task_id == "st_0000a001")
        .expect("outcome");
    assert_eq!(
        outcome.kind,
        crate::lifecycle::ReconcileOutcomeKind::Deferred
    );
    assert_eq!(outcome.reason.as_deref(), Some("run_paused"));
    let fresh = temp
        .store
        .load("st_0000a001")
        .expect("load")
        .expect("child");
    // Parked for the run's Resume: still paused, claim released, never disposed or lost.
    assert_eq!(fresh.status, TaskStatus::Paused);
    assert_eq!(fresh.residency_state, ResidencyState::PersistedOnly);
    assert_eq!(fresh.host_pid, None);
    assert_eq!(fresh.residency_claim, None);
    assert!(!read_events(&temp.store, "st_0000a001").contains(&"reconcile_lost".into()));
}

#[test]
fn paused_orphan_without_a_transcript_is_disposed() {
    let temp = temp_store();
    let registry = Arc::new(FakeRegistry::default());
    let mut deps = LifecycleDeps::new(temp.store.clone(), registry, default_settings());
    deps.signaller = Some(FakeSignaller::alive([]));
    let lifecycle = create_task_lifecycle(deps);
    seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a001",
            status: Some(TaskStatus::Paused),
            ..Default::default()
        },
    );

    let result = lifecycle
        .reconcile_on_session_start(None)
        .expect("reconcile");

    let outcome = result
        .outcomes
        .iter()
        .find(|outcome| outcome.task_id == "st_0000a001")
        .expect("outcome");
    assert_eq!(
        outcome.kind,
        crate::lifecycle::ReconcileOutcomeKind::Resumed
    );
    assert_eq!(
        outcome.reason.as_deref(),
        Some("non-revivable orphan disposed")
    );
    assert_eq!(
        temp.store
            .load("st_0000a001")
            .expect("load")
            .expect("child")
            .residency_state,
        ResidencyState::Disposed
    );
}

#[test]
fn dead_legacy_process_under_paused_run_is_deferred_never_lost() {
    let temp = temp_store();
    let registry = Arc::new(FakeRegistry::default());
    let mut deps = LifecycleDeps::new(temp.store.clone(), registry, default_settings());
    deps.signaller = Some(FakeSignaller::alive([]));
    deps.respawn = Some(Arc::new(|_, _| crate::lifecycle::RespawnResult::Failed {
        disposition: crate::lifecycle::port::RespawnDisposition::Retryable,
        code: crate::lifecycle::port::RespawnFailureCode::RunPaused,
        reason: "run_paused".into(),
    }));
    deps.reattach = Some(Arc::new(|_, _| panic!("paused child must not attach")));
    let lifecycle = create_task_lifecycle(deps);
    seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a001",
            status: Some(TaskStatus::Running),
            execution_mode: Some("process"),
            pid: Some(900),
            ..Default::default()
        },
    );
    let directory =
        crate::lifecycle::reconcile::child_session_dir(temp.store.state_dir(), "st_0000a001");
    std::fs::create_dir_all(&directory).expect("sessions");
    std::fs::write(directory.join("child.jsonl"), "{}\n").expect("transcript");
    let result = lifecycle
        .reconcile_on_session_start(None)
        .expect("reconcile");
    let outcome = result
        .outcomes
        .iter()
        .find(|outcome| outcome.task_id == "st_0000a001")
        .expect("outcome");
    assert_eq!(
        outcome.kind,
        crate::lifecycle::ReconcileOutcomeKind::Deferred
    );
    assert_eq!(outcome.reason.as_deref(), Some("run_paused"));
    assert_eq!(
        temp.store
            .load("st_0000a001")
            .expect("load")
            .expect("child")
            .status,
        TaskStatus::Running
    );
    assert!(!read_events(&temp.store, "st_0000a001").contains(&"reconcile_lost".into()));
}

/// #12080: the legacy (all-sessions) sweep claims a paused resident orphan first, then parks it for
/// its run: a process child is parked as detached (not persisted-only), the claim is released, and
/// the next sweep leaves the parked record alone.
#[test]
fn legacy_sweep_claims_a_paused_process_orphan_then_parks_it_detached() {
    let temp = temp_store();
    let registry = Arc::new(FakeRegistry::default());
    let mut deps = LifecycleDeps::new(temp.store.clone(), registry, default_settings());
    deps.signaller = Some(FakeSignaller::alive([]));
    deps.respawn = Some(Arc::new(|_, _| {
        panic!("a paused orphan must be parked, never revived")
    }));
    deps.reattach = Some(Arc::new(|_, _| panic!("paused child must not attach")));
    let lifecycle = create_task_lifecycle(deps);
    let seeded = seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a002",
            status: Some(TaskStatus::Paused),
            execution_mode: Some("process"),
            pid: Some(900),
            ..Default::default()
        },
    );
    assert_eq!(seeded.residency_state, ResidencyState::Resident);
    let directory =
        crate::lifecycle::reconcile::child_session_dir(temp.store.state_dir(), "st_0000a002");
    std::fs::create_dir_all(&directory).expect("sessions");
    std::fs::write(directory.join("child.jsonl"), "{}\n").expect("transcript");

    let result = lifecycle
        .reconcile_on_session_start(None)
        .expect("reconcile");

    let outcome = result
        .outcomes
        .iter()
        .find(|outcome| outcome.task_id == "st_0000a002")
        .expect("outcome");
    assert_eq!(
        outcome.kind,
        crate::lifecycle::ReconcileOutcomeKind::Deferred
    );
    assert_eq!(outcome.reason.as_deref(), Some("run_paused"));
    let parked = temp
        .store
        .load("st_0000a002")
        .expect("load")
        .expect("child");
    assert_eq!(parked.status, TaskStatus::Paused);
    assert_eq!(parked.residency_state, ResidencyState::RpcDetached);
    assert_eq!(parked.host_pid, None);
    assert_eq!(parked.residency_claim, None);
    assert!(!read_events(&temp.store, "st_0000a002").contains(&"reconcile_lost".into()));

    let again = lifecycle
        .reconcile_on_session_start(None)
        .expect("second reconcile");
    assert!(
        again
            .outcomes
            .iter()
            .all(|outcome| outcome.task_id != "st_0000a002"),
        "{:?}",
        again.outcomes
    );
}

/// #12080: a run-paused child keeps its deadline: the local sweep parks it instead of
/// losing it to a provisional exit. Upstream orders the pause ahead of provisional-exit
/// loss (`lifecycle/reconcile.ts`): a run-paused child waits for its run's Resume, which
/// restores it from its transcript, so a stale provisional exit cannot lose it first.
#[test]
fn local_sweep_parks_a_paused_orphan_with_a_provisional_exit_instead_of_losing_it() {
    let temp = temp_store();
    let registry = Arc::new(FakeRegistry::default());
    let mut deps = LifecycleDeps::new(temp.store.clone(), registry, default_settings());
    deps.signaller = Some(FakeSignaller::alive([]));
    deps.respawn = Some(Arc::new(|_, _| {
        panic!("a paused orphan must be parked, never revived")
    }));
    deps.reattach = Some(Arc::new(|_, _| panic!("paused child must not attach")));
    let lifecycle = create_task_lifecycle(deps);
    let seeded = seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a003",
            status: Some(TaskStatus::Paused),
            ..Default::default()
        },
    );
    let mut with_exit = seeded;
    with_exit.provisional_exit = Some(crate::state::ProvisionalExit {
        observed_at: iso(0),
        run_epoch: 0,
        code: Some(1),
        signal: None,
    });
    temp.store.replace(&with_exit).expect("seed exit");
    let directory =
        crate::lifecycle::reconcile::child_session_dir(temp.store.state_dir(), "st_0000a003");
    std::fs::create_dir_all(&directory).expect("sessions");
    std::fs::write(directory.join("child.jsonl"), "{}\n").expect("transcript");

    let result = lifecycle
        .reconcile_on_session_start(Some("parent-1"))
        .expect("reconcile");

    let outcome = result
        .outcomes
        .iter()
        .find(|outcome| outcome.task_id == "st_0000a003")
        .expect("outcome");
    assert_eq!(
        outcome.kind,
        crate::lifecycle::ReconcileOutcomeKind::Deferred
    );
    assert_eq!(outcome.reason.as_deref(), Some("run_paused"));
    let parked = temp
        .store
        .load("st_0000a003")
        .expect("load")
        .expect("child");
    assert_eq!(parked.status, TaskStatus::Paused);
    assert_eq!(parked.residency_state, ResidencyState::PersistedOnly);
    assert_eq!(parked.host_pid, None);
    assert_eq!(parked.residency_claim, None);
    assert!(parked.provisional_exit.is_some());
    assert!(!read_events(&temp.store, "st_0000a003").contains(&"reconcile_lost".into()));
}

/// pause -> resume -> reconcile: Unpause clears the stale provisional exit, so the resumed run
/// is never settled as lost by a reconcile that observes the old exit afterwards.
#[test]
fn pause_then_resume_clears_the_provisional_exit_so_a_later_reconcile_does_not_lose_the_run() {
    let temp = temp_store();
    let seeded = seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a004",
            status: Some(TaskStatus::Paused),
            ..Default::default()
        },
    );
    let mut with_exit = seeded;
    with_exit.provisional_exit = Some(crate::state::ProvisionalExit {
        observed_at: iso(0),
        run_epoch: 0,
        code: Some(1),
        signal: None,
    });
    temp.store.replace(&with_exit).expect("seed exit");

    temp.store
        .transition(
            "st_0000a004",
            &crate::state::TaskTransition::Unpause {
                timestamp: iso(1_000_000),
            },
        )
        .expect("unpause");
    let resumed = temp
        .store
        .load("st_0000a004")
        .expect("load")
        .expect("resumed");
    assert_eq!(resumed.status, TaskStatus::Running);
    assert_eq!(resumed.provisional_exit, None);

    let registry = Arc::new(FakeRegistry::default());
    let mut deps = LifecycleDeps::new(temp.store.clone(), registry, default_settings());
    deps.signaller = Some(FakeSignaller::alive([]));
    // A resumed Running orphan is a legitimate reattach candidate (its transcript exists); the
    // contract under test is that the stale exit does not settle it as lost. The reattach is
    // made to fail retryably, which defers the run instead of losing it.
    deps.respawn = Some(Arc::new(|_, _| crate::lifecycle::RespawnResult::Failed {
        disposition: crate::lifecycle::port::RespawnDisposition::Retryable,
        code: crate::lifecycle::port::RespawnFailureCode::SessionUnavailable,
        reason: "session_unavailable".into(),
    }));
    deps.reattach = Some(Arc::new(|_, _| panic!("a resumed run must not reattach")));
    let lifecycle = create_task_lifecycle(deps);
    let directory =
        crate::lifecycle::reconcile::child_session_dir(temp.store.state_dir(), "st_0000a004");
    std::fs::create_dir_all(&directory).expect("sessions");
    std::fs::write(directory.join("child.jsonl"), "{}\n").expect("transcript");
    let result = lifecycle
        .reconcile_on_session_start(Some("parent-1"))
        .expect("reconcile");
    let outcome = result
        .outcomes
        .iter()
        .find(|outcome| outcome.task_id == "st_0000a004")
        .expect("outcome");
    assert_ne!(
        outcome.kind,
        crate::lifecycle::ReconcileOutcomeKind::Lost,
        "{:?}",
        outcome
    );
    assert_ne!(
        outcome.kind,
        crate::lifecycle::ReconcileOutcomeKind::LostAndTerminated,
        "{:?}",
        outcome
    );
    let after = temp
        .store
        .load("st_0000a004")
        .expect("load")
        .expect("child");
    assert_eq!(after.status, TaskStatus::Running);
    assert_eq!(after.provisional_exit, None);
    assert!(!read_events(&temp.store, "st_0000a004").contains(&"reconcile_lost".into()));
}
