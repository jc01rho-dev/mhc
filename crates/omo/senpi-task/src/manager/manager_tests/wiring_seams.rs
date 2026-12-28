//! `manager/manager-wiring-seams.test.ts`.

use std::sync::Arc;

use super::fakes::{
    HarnessOptions, base_spec, default_manager, make_manager, named, started, wait_terminal,
};
use crate::manager::types::{
    ManagerStartSpec, ResidencyDeniedCause, SpawnAdmission, StartResult, TaskManagerOptions,
};
use crate::steering::{SendInput, SendOutcome};

fn background(spec: ManagerStartSpec, run_in_background: bool) -> ManagerStartSpec {
    ManagerStartSpec {
        run_in_background,
        ..spec
    }
}

fn with_admission(admission: SpawnAdmission) -> super::fakes::Harness {
    make_manager(HarnessOptions {
        customize: Some(Box::new(move |options: &mut TaskManagerOptions| {
            options.admit = Some(Arc::new(move |_parent: &str| admission.clone()));
        })),
        ..HarnessOptions::default()
    })
}

#[test]
fn admission_bookkeeping_error_is_not_a_retryable_capacity_denial() {
    let harness = make_manager(HarnessOptions {
        customize: Some(Box::new(|options| {
            options.fallible_admit = Some(Arc::new(|_| {
                Err(crate::host::HostError {
                    message: "approval store unavailable".into(),
                })
            }));
        })),
        ..HarnessOptions::default()
    });
    let result = harness.manager.start(&base_spec());
    let StartResult::StartFailed(failure) = result else {
        panic!("expected launch failure");
    };
    assert_eq!(
        failure.error_message,
        "host call failed: approval store unavailable"
    );
    assert_eq!(harness.in_process.started_count(), 0);
    assert!(
        harness
            .manager
            .list(&crate::manager::types::ListScope::All)
            .is_empty()
    );
}

fn with_local_limit(limit: usize) -> super::fakes::Harness {
    make_manager(HarnessOptions {
        customize: Some(Box::new(move |options: &mut TaskManagerOptions| {
            options.local_child_limit = Some(limit);
        })),
        ..HarnessOptions::default()
    })
}

#[test]
fn local_child_limit_refuses_the_next_child_until_one_finishes() {
    let harness = with_local_limit(2);
    let first = started(harness.manager.start(&background(named("one"), true)));
    let bound = Some(first.task_id.clone());
    assert_eq!(
        harness
            .manager
            .local_child_slots("parent-1", std::slice::from_ref(&bound)),
        Some(1)
    );
    assert_eq!(
        harness
            .manager
            .local_child_slots("parent-1", &[bound, None]),
        Some(0)
    );
    started(harness.manager.start(&background(named("two"), true)));

    let StartResult::ResidencyDenied { reason, cause } =
        harness.manager.start(&background(named("three"), true))
    else {
        panic!("the third child must be refused");
    };
    assert!(reason.contains("fleet_task"), "{reason}");
    let ResidencyDeniedCause::Residents { residents, .. } = cause else {
        panic!("a DAG node can only wait for named children");
    };
    assert_eq!(residents.len(), 2);

    let other_parent = ManagerStartSpec {
        parent_session_id: "parent-2".into(),
        ..background(named("other"), true)
    };
    started(harness.manager.start(&other_parent));

    harness
        .in_process
        .wait_handle(&first.task_id)
        .complete("done");
    wait_terminal(&harness.manager, &first.task_id);
    started(harness.manager.start(&background(named("three"), true)));
}

#[test]
fn local_child_limit_refuses_to_rerun_a_finished_child_without_touching_it() {
    let harness = with_local_limit(1);
    let first = started(harness.manager.start(&background(named("one"), true)));
    let handle = harness.in_process.wait_handle(&first.task_id);
    handle.complete("done");
    let finished = wait_terminal(&harness.manager, &first.task_id);
    let second = started(harness.manager.start(&background(named("two"), true)));

    let send = || {
        harness
            .manager
            .send_to_task(&SendInput::new(first.task_id.clone(), "again"))
            .expect("send")
    };
    let SendOutcome::NotContinuable { reason, .. } = send() else {
        panic!("the finished child must not run past the limit");
    };
    assert!(reason.contains("fleet_task"), "{reason}");
    assert!(handle.follow_up_calls().is_empty());
    let kept = harness.manager.get(&first.task_id).expect("record");
    assert_eq!(kept.status, finished.status);
    assert_eq!(kept.notification.run_epoch, finished.notification.run_epoch);

    harness
        .in_process
        .wait_handle(&second.task_id)
        .complete("done");
    wait_terminal(&harness.manager, &second.task_id);
    assert!(matches!(send(), SendOutcome::Revived { .. }));
    assert_eq!(handle.follow_up_calls(), ["again"]);
}

#[test]
fn a_child_another_send_just_restarted_is_reported_stale_not_over_the_limit() {
    let harness = with_local_limit(1);
    let child = started(harness.manager.start(&background(named("one"), true)));
    let handle = harness.in_process.wait_handle(&child.task_id);
    handle.complete("done");
    wait_terminal(&harness.manager, &child.task_id);

    let store = harness.manager.store().clone();
    let task_id = child.task_id.clone();
    handle.at_next_liveness_read(move || {
        let mut restarted = store.load(&task_id).expect("load").expect("record");
        restarted.status = crate::state::TaskStatus::Running;
        restarted.notification.run_epoch += 1;
        store
            .replace(&restarted)
            .expect("the other send restarts it");
    });
    let outcome = harness
        .manager
        .send_to_task(&SendInput::new(child.task_id.clone(), "again"))
        .expect("send");
    assert!(matches!(outcome, SendOutcome::Stale { .. }), "{outcome:?}");
    assert!(handle.follow_up_calls().is_empty());
}

#[test]
fn given_launched_task_when_forgotten_then_live_handle_pruned() {
    let harness = default_manager();
    let task = started(harness.manager.start(&background(base_spec(), true)));
    harness.in_process.wait_handle(&task.task_id);
    assert!(harness.manager.resident_task_ids().contains(&task.task_id));
    assert!(harness.manager.get_resident_handle(&task.task_id).is_some());

    harness.manager.forget(&task.task_id);

    assert!(!harness.manager.resident_task_ids().contains(&task.task_id));
    assert!(harness.manager.get_resident_handle(&task.task_id).is_none());
}

#[test]
fn given_background_and_sync_spawns_when_queried_then_was_background_reflects_spec() {
    let harness = default_manager();
    let bg = started(harness.manager.start(&background(named("bg"), true)));
    let sync = started(harness.manager.start(&background(named("sync"), false)));

    assert!(harness.manager.was_background(&bg.task_id));
    assert!(!harness.manager.was_background(&sync.task_id));
}

#[test]
fn given_foreground_spawn_when_promoted_twice_then_first_flips_and_second_is_idempotent() {
    let harness = default_manager();
    let task = started(harness.manager.start(&background(base_spec(), false)));
    assert!(!harness.manager.was_background(&task.task_id));

    let first = harness.manager.promote_to_background(&task.task_id);
    let second = harness.manager.promote_to_background(&task.task_id);

    assert!(first);
    assert!(!second);
    assert!(harness.manager.was_background(&task.task_id));
}

#[test]
fn given_admit_gate_that_rejects_when_starting_then_residency_denied_and_never_launches() {
    let harness = with_admission(SpawnAdmission::Rejected {
        message: "cap reached".to_string(),
        max_children: None,
        residents: None,
    });

    let result = harness.manager.start(&background(base_spec(), true));

    let StartResult::ResidencyDenied { reason, cause } = result else {
        panic!("expected residency_denied, got {result:?}");
    };
    assert!(reason.contains("cap reached"), "{reason}");
    assert!(
        matches!(cause, ResidencyDeniedCause::Residents { max_children: None, residents } if residents.is_empty())
    );
    assert_eq!(harness.in_process.started_count(), 0);
}

#[test]
fn given_residency_denial_when_manager_start_returns_then_cap_and_resident_summary_are_preserved() {
    use crate::manager::types::MaxChildren;

    let harness = super::fakes::make_lifecycle_manager_with_cap(1);
    let first = started(harness.manager.start(&background(base_spec(), true)));
    harness.in_process.wait_handle(&first.task_id);
    let second = harness.manager.start(&background(base_spec(), true));
    let StartResult::ResidencyDenied { cause, .. } = second else {
        panic!("expected residency denial, got {second:?}");
    };
    assert!(
        matches!(cause, ResidencyDeniedCause::Residents { max_children: Some(MaxChildren::Number(1)), residents } if residents.len() == 1 && residents[0].task_id == first.task_id)
    );
}

#[test]
fn given_contended_admission_lease_when_manager_starts_then_denial_cause_is_lease() {
    // TS `withResidentStart`: the admission lease guards only an admission-gated start.
    let harness = with_admission(SpawnAdmission::Admitted);
    let held = crate::lifecycle::admission_lease::acquire_session_admission_lease(
        harness.manager.state_dir(),
        &base_spec().parent_session_id,
        crate::lifecycle::admission_lease::AdmissionLeaseTimingOverrides {
            acquire_timeout_ms: Some(0),
            ..Default::default()
        },
    )
    .expect("acquire lease");
    let held = match held {
        crate::lifecycle::admission_lease::AcquireAdmissionLeaseResult::Acquired(lease) => lease,
        crate::lifecycle::admission_lease::AcquireAdmissionLeaseResult::Contended => {
            panic!("initial lease must acquire")
        }
    };
    let result = harness.manager.start(&background(base_spec(), true));
    held.release();
    assert!(matches!(
        result,
        StartResult::ResidencyDenied {
            cause: ResidencyDeniedCause::Lease,
            ..
        }
    ));
    assert_eq!(harness.in_process.started_count(), 0);
}

#[test]
fn given_admit_gate_that_evicts_when_starting_then_start_proceeds() {
    let harness = with_admission(SpawnAdmission::Evicted {
        evicted_task_id: "st_old".to_string(),
    });

    let result = harness.manager.start(&background(base_spec(), true));

    assert!(matches!(result, StartResult::Started(_)), "{result:?}");
    assert_eq!(harness.in_process.started_count(), 1);
}
