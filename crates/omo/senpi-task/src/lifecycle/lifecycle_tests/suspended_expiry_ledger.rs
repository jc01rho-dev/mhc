use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use super::{FakeRegistry, FakeSignaller, Seed, default_settings, seed_record, temp_store};
use crate::lifecycle::LifecycleDeps;
use crate::lifecycle::port::OrphanSignal;
use crate::lifecycle::resolve_context;
use crate::state::{ResidencyState, TaskStatus};

#[test]
fn stop_retry_ledger_reuses_token_and_backs_off() {
    let temp = temp_store();
    let registry = Arc::new(FakeRegistry::default());
    let now = Arc::new(AtomicI64::new(0));
    let clock = now.clone();
    let signaller = FakeSignaller::alive([42]);
    let signaller_handle = signaller.clone();
    let mut deps = LifecycleDeps::new(temp.store.clone(), registry.clone(), default_settings());
    deps.now = Some(Arc::new(move || clock.load(Ordering::SeqCst)));
    deps.signaller = Some(signaller);
    deps.orphan_kill_delay_ms = Some(0);
    let context = resolve_context(deps);

    let mut record = seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a001",
            status: Some(TaskStatus::Running),
            residency_state: Some(ResidencyState::PersistedOnly),
            execution_mode: Some("process"),
            pid: Some(42),
            run_epoch: Some(7),
            ..Default::default()
        },
    );
    record.host_pid = Some(context.host_pid);
    record.residency_claim = Some("claim-1".into());
    temp.store.replace(&record).expect("replace");

    crate::lifecycle::suspended_expiry::expire_suspended_child(&context, &record, &|| true)
        .expect("first expire");
    let claim = temp
        .store
        .load("st_0000a001")
        .expect("load")
        .expect("record")
        .residency_claim
        .clone();
    let ledger = crate::lifecycle::suspended_expiry::stop_retry_ledger(&context);
    assert_eq!(ledger.token("st_0000a001"), claim);
    assert_eq!(ledger.get("st_0000a001").unwrap().attempt, 1);
    let first_signals = signaller_handle.signals().len();
    assert_eq!(first_signals, 2);

    for (delay, expected_extra) in [(4_999i64, 0usize), (1, 2usize)] {
        now.fetch_add(delay, Ordering::SeqCst);
        let before = signaller_handle.signals().len();
        let r = temp
            .store
            .load("st_0000a001")
            .expect("load")
            .expect("record");
        crate::lifecycle::suspended_expiry::expire_suspended_child(&context, &r, &|| true)
            .expect("retry expire");
        let after = signaller_handle.signals().len();
        assert_eq!(after - before, expected_extra, "delay={delay}");
    }
    assert_eq!(
        temp.store
            .load("st_0000a001")
            .expect("load")
            .expect("record")
            .residency_claim,
        claim
    );
    assert_eq!(ledger.get("st_0000a001").unwrap().attempt, 2);

    crate::lifecycle::suspended_expiry::dispose_stop_retries(&context);
    assert!(crate::lifecycle::suspended_expiry::stop_retry_ledger(&context).is_empty());
}

#[test]
fn a_second_expiry_does_not_repeat_a_stop_already_in_flight() {
    let temp = temp_store();
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (resume_tx, resume_rx) = mpsc::sync_channel(1);
    let resume = Mutex::new(resume_rx);
    let signaller = Arc::new(FakeSignaller::with_alive([42]).with_hook(Box::new(
        move |_, signal| {
            if signal == OrphanSignal::Term {
                entered_tx.send(()).expect("observe stop");
                resume
                    .lock()
                    .expect("resume lock")
                    .recv_timeout(Duration::from_secs(10))
                    .expect("resume stop");
            }
        },
    )));
    let mut deps = LifecycleDeps::new(
        temp.store.clone(),
        Arc::new(FakeRegistry::default()),
        default_settings(),
    );
    deps.signaller = Some(signaller.clone());
    deps.orphan_kill_delay_ms = Some(0);
    let context = resolve_context(deps);
    let record = seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a003",
            status: Some(TaskStatus::Running),
            residency_state: Some(ResidencyState::PersistedOnly),
            execution_mode: Some("process"),
            pid: Some(42),
            ..Default::default()
        },
    );
    let first_context = context.clone();
    let first = std::thread::spawn(move || {
        crate::lifecycle::suspended_expiry::expire_suspended_child(&first_context, &record, &|| {
            true
        })
    });
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("first stop entered");
    let fresh = temp
        .store
        .load("st_0000a003")
        .expect("load")
        .expect("record");
    crate::lifecycle::suspended_expiry::expire_suspended_child(&context, &fresh, &|| true)
        .expect("duplicate expiry returns");
    assert_eq!(signaller.signals(), vec![(42, "SIGTERM")]);
    crate::lifecycle::suspended_expiry::dispose_stop_retries(&context);
    resume_tx.send(()).expect("resume first stop");
    first.join().expect("expiry thread").expect("expiry result");
    assert_eq!(signaller.signals(), vec![(42, "SIGTERM"), (42, "SIGKILL")]);
    assert!(crate::lifecycle::suspended_expiry::stop_retry_ledger(&context).is_empty());
}

#[test]
fn a_scan_does_not_remove_a_retry_replaced_after_its_snapshot() {
    let temp = temp_store();
    let context = resolve_context(LifecycleDeps::new(
        temp.store.clone(),
        Arc::new(FakeRegistry::default()),
        default_settings(),
    ));
    let ledger = crate::lifecycle::suspended_expiry::stop_retry_ledger(&context);
    let retry = crate::lifecycle::suspended_expiry::StopRetry {
        token: "old".into(),
        epoch: 1,
        attempt: 0,
        retry_at: 0,
    };
    assert!(ledger.insert("st_0000a004".into(), retry.clone()));
    let snapshot = ledger.tracked();
    let newer = crate::lifecycle::suspended_expiry::StopRetry {
        token: "new".into(),
        epoch: 2,
        ..retry
    };
    assert!(ledger.insert("st_0000a004".into(), newer.clone()));

    ledger.release_obsolete_since(&context, &snapshot, &[]);

    assert_eq!(ledger.get("st_0000a004"), Some(newer));
}

#[test]
fn stop_retry_ledger_releases_obsolete_on_scan() {
    let temp = temp_store();
    let registry = Arc::new(FakeRegistry::default());
    let mut deps = LifecycleDeps::new(temp.store.clone(), registry.clone(), default_settings());
    deps.live_parent_recovery =
        Some(crate::lifecycle::live_parent_recovery::RecoverySchedule::Disabled);
    let context = resolve_context(deps);

    let mut record = seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000a002",
            status: Some(TaskStatus::Running),
            residency_state: Some(ResidencyState::PersistedOnly),
            execution_mode: Some("in-process"),
            run_epoch: Some(3),
            ..Default::default()
        },
    );
    record.host_pid = Some(context.host_pid);
    record.residency_claim = Some("tok".into());
    temp.store.replace(&record).expect("replace");

    let ledger = crate::lifecycle::suspended_expiry::stop_retry_ledger(&context);
    assert!(ledger.insert(
        "st_0000a002".into(),
        crate::lifecycle::suspended_expiry::StopRetry {
            token: "tok".into(),
            epoch: 3,
            attempt: 1,
            retry_at: 0,
        },
    ));
    assert!(ledger.has("st_0000a002"));

    temp.store
        .transition(
            "st_0000a002",
            &crate::state::TaskTransition::Fail {
                timestamp: crate::shared::iso_from_ms(1_000_000),
                error_message: "external".into(),
                killed: false,
                run_stats: None,
            },
        )
        .expect("fail");

    let recovery = crate::lifecycle::live_parent_recovery::LiveParentRecovery::default();
    recovery.scan(&context).expect("scan");
    assert!(!ledger.has("st_0000a002"));
}
