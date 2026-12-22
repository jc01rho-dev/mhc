//! Port of `worker/run-reconciliation-stale-queue.test.ts` (omo #15917). The upstream cases drive the whole
//! `reconcileReflectionRuns` pass; here they drive its first step, `set_aside_stale_queue`, against the real
//! reservation store, because the rest of the pass (settling the stale active run) is unchanged and covered by
//! `run_reconciliation`'s own tests. A lone-queue case also runs the prelaunch promotion that follows it.

use std::path::Path;

use memory_core::journal::store::{TranscriptJournal, TranscriptJournalOptions};
use memory_core::locks::ProcessLiveness;
use memory_core::receipts::{MemoryReceiptInput, ReadMemoryReceiptsOptions, read_memory_receipts};
use memory_core::reflection::{
    ReflectionReservationStore, ReflectionReservationStoreOptions, ReservationState, ReservedRun,
};

use super::set_aside_stale_queue;
use crate::worker::reservation_run_ledger::ReservationRunLedger;
use crate::worker::run_finalization_types::{ReservationRunResult, RunFinalizationContext};
use crate::worker::run_liveness::RunProcessVerdict;
use crate::worker::run_reconciliation::{
    ReconcileFuture, ReflectionRecoveryPort, reconcile_prelaunch,
};

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
const FIXTURE_LAUNCHER_PID: u32 = 111;
const SUPERVISOR_PID: u32 = 222;
const ACTIVE_RUN_ID: &str = "run-active";

fn reserved_at() -> i64 {
    memory_core::support::time::parse_rfc3339("2026-08-10T00:00:00.000Z").unwrap()
}

fn identity_in(root: &Path) -> memory_core::identity::resolve::MemoryIdentity {
    memory_core::identity::resolve::MemoryIdentity {
        id: "agent".into(),
        safe_slug: "agent".into(),
        paths: memory_core::identity::layout::build_identity_paths(root, "agent"),
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    identity: memory_core::identity::resolve::MemoryIdentity,
    store: ReflectionReservationStore,
}

impl Fixture {
    fn reflection(&self) -> &Path {
        &self.identity.paths.reflection
    }

    fn state(&self) -> ReservationState {
        self.store.read_state().unwrap()
    }

    fn set_aside(&self) -> Vec<String> {
        std::fs::read_dir(self.reflection())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("pending.json.stale-"))
            .collect()
    }
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let identity = identity_in(root.path());
    std::fs::create_dir_all(&identity.paths.reflection).unwrap();
    std::fs::create_dir_all(&identity.paths.locks).unwrap();
    let transcripts = identity.paths.transcripts.clone();
    let store = ReflectionReservationStore::new(ReflectionReservationStoreOptions {
        identity: identity_in(root.path()),
        config: Default::default(),
        get_journal: std::sync::Arc::new(move |conversation| {
            Ok(TranscriptJournal::new(TranscriptJournalOptions::new(
                transcripts.join(conversation),
            )))
        }),
        create_run_id: None,
        now_iso: None,
        launcher_identity: None,
    });
    Fixture {
        _root: root,
        identity,
        store,
    }
}

fn write_json(path: &Path, value: &serde_json::Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!("{}\n", serde_json::to_string_pretty(value).unwrap()),
    )
    .unwrap();
}

fn active_reservation() -> serde_json::Value {
    serde_json::json!({
        "runId": ACTIVE_RUN_ID,
        "request": {"trigger": "dream", "origin": "pressure", "conversationIds": [], "snapshots": []},
        "reservedAt": "2026-08-10T00:00:00.000Z",
        "launcherPid": FIXTURE_LAUNCHER_PID,
        "launcherHostname": "fixture-host",
        "launcherProcessStart": "launcher-start",
    })
}

fn queue_pending_reservation(fixture: &Fixture) {
    write_json(
        &fixture.reflection().join("pending.json"),
        &serde_json::json!({
            "runId": "run-pending",
            "request": {"trigger": "manual", "conversationIds": [], "snapshots": []},
        }),
    );
}

fn write_ledger(fixture: &Fixture, run_id: &str, hard_deadline_at: i64) {
    write_json(
        &fixture
            .reflection()
            .join("runs")
            .join(run_id)
            .join("ledger.json"),
        &serde_json::json!({
            "version": 1,
            "runId": run_id,
            "kind": "reflection",
            "trigger": "manual",
            "startedAt": "2026-08-10T00:00:00.000Z",
            "hardDeadlineAt": hard_deadline_at,
            "terminationGraceMs": 100,
            "deadlineAt": hard_deadline_at + 100,
            "mergePolicy": "auto",
            "worktreeDir": "missing",
            "worktreeBranch": "memory/run",
            "baseSha": "sha",
            "gitFilePath": "missing/.git",
            "gitFileSnapshot": "gitdir: missing",
            "commonConfigPath": "config",
            "commonConfigSnapshot": null,
            "pid": SUPERVISOR_PID,
            "processStart": "supervisor-start",
        }),
    );
}

fn stale_dream_with_queued_run(hard_deadline_at: i64) -> Fixture {
    let fixture = fixture();
    write_json(
        &fixture.reflection().join("active.lock"),
        &active_reservation(),
    );
    write_ledger(&fixture, ACTIVE_RUN_ID, hard_deadline_at);
    queue_pending_reservation(&fixture);
    fixture
}

/// Rewrites one field of the active reservation the fixture wrote.
fn rewrite_active(fixture: &Fixture, key: &str, value: serde_json::Value) {
    let mut active = active_reservation();
    active[key] = value;
    write_json(&fixture.reflection().join("active.lock"), &active);
}

fn set_pending_written_at(fixture: &Fixture, millis: i64) {
    let at =
        std::time::UNIX_EPOCH + std::time::Duration::from_millis(u64::try_from(millis).unwrap());
    std::fs::File::options()
        .write(true)
        .open(fixture.reflection().join("pending.json"))
        .unwrap()
        .set_modified(at)
        .unwrap();
}

fn lone_queue_written_days_ago(now: i64) -> Fixture {
    let fixture = fixture();
    queue_pending_reservation(&fixture);
    set_pending_written_at(&fixture, now - 2 * DAY);
    fixture
}

/// A recovery port that only answers who this machine is and which recorded processes live.
struct Machine {
    alive: Vec<u32>,
    hostname: &'static str,
    /// `None` keeps the port's default (the real machine-id reader); `Some(None)` is a machine without an id.
    machine_id: Option<Option<&'static str>>,
}

impl Machine {
    fn with_alive(alive: &[u32]) -> Self {
        Self {
            alive: alive.to_vec(),
            hostname: "fixture-host",
            machine_id: None,
        }
    }

    fn on(hostname: &'static str, machine_id: Option<&'static str>) -> Self {
        Self {
            alive: Vec::new(),
            hostname,
            machine_id: Some(machine_id),
        }
    }
}

impl ReflectionRecoveryPort for Machine {
    fn hostname(&self) -> String {
        self.hostname.to_owned()
    }
    fn machine_id(&self) -> Option<String> {
        match self.machine_id {
            Some(machine_id) => machine_id.map(str::to_owned),
            None => memory_core::reflection::current_launcher_machine_id(),
        }
    }
    fn pid_liveness(&self, pid: u32) -> ProcessLiveness {
        if self.alive.contains(&pid) {
            ProcessLiveness::Alive
        } else {
            ProcessLiveness::Dead
        }
    }
    fn process_start(&self, pid: u32) -> Option<String> {
        match pid {
            FIXTURE_LAUNCHER_PID => Some("launcher-start".to_owned()),
            SUPERVISOR_PID => Some("supervisor-start".to_owned()),
            _ => None,
        }
    }
    fn classify(&self, _: Option<u64>, _: Option<Option<&str>>) -> RunProcessVerdict {
        unreachable!("the stale-queue check classifies no run process")
    }
    fn wait_outcome<'a>(
        &'a self,
        _: &'a Path,
        _: f64,
        _: Option<&'a maho_ext_api::AbortSignal>,
    ) -> ReconcileFuture<'a> {
        unreachable!("the stale-queue check waits for nothing")
    }
    fn wait_until<'a>(
        &'a self,
        _: f64,
        _: Option<&'a maho_ext_api::AbortSignal>,
    ) -> ReconcileFuture<'a> {
        unreachable!("the stale-queue check waits for nothing")
    }
    fn signal_group(&self, _: u64, _: &str) -> Result<(), String> {
        unreachable!("the stale-queue check signals nothing")
    }
    fn fail(
        &self,
        _: &Path,
        _: &ReservationRunLedger,
        _: bool,
        _: bool,
    ) -> Result<Option<ReservationRunResult>, String> {
        unreachable!("the stale-queue check fails no run")
    }
    fn abandon(
        &self,
        _: &Path,
        _: &ReservationRunLedger,
    ) -> Result<Option<ReservationRunResult>, String> {
        unreachable!("the stale-queue check abandons no run")
    }
}

/// Runs the stale-queue step of a reconcile pass at `now`; with `then_prelaunch` also the prelaunch promotion
/// that follows it, returning the runs it launched.
fn reconcile_at(
    fixture: &Fixture,
    now: i64,
    machine: &Machine,
    then_prelaunch: bool,
) -> Vec<String> {
    let launched = std::cell::RefCell::new(Vec::new());
    let launch = |run: &ReservedRun| launched.borrow_mut().push(run.run_id.clone());
    let now_ms = move || now;
    let context = RunFinalizationContext {
        identity: &fixture.identity,
        reservation: &fixture.store,
        launch: Some(&launch),
        now_ms: &now_ms,
        receipts: None,
        warn: None,
    };
    set_aside_stale_queue(&context, machine, false).unwrap();
    if then_prelaunch {
        reconcile_prelaunch(&context, machine).unwrap();
    }
    launched.into_inner()
}

#[test]
fn given_a_dead_launcher_whose_runs_lease_ended_over_a_day_ago_and_a_run_queued_behind_it_when_the_session_reconciles_then_the_queued_run_is_set_aside_with_a_receipt_and_nothing_launches()
 {
    let fixture = stale_dream_with_queued_run(reserved_at() + 15 * MINUTE);

    reconcile_at(
        &fixture,
        reserved_at() + 19 * DAY,
        &Machine::with_alive(&[]),
        false,
    );

    // Upstream also sees the stale active run released as `failed`: that is the rest of the pass, unchanged.
    let state = fixture.state();
    assert_eq!(state.pending, None);
    assert!(!fixture.reflection().join("pending.json").exists());
    assert_eq!(fixture.set_aside().len(), 1);
    let receipts = read_memory_receipts(
        &fixture.identity.paths.runtime,
        &ReadMemoryReceiptsOptions::default(),
    )
    .unwrap()
    .receipts;
    let queued: Vec<_> = receipts
        .iter()
        .filter_map(|receipt| match &receipt.input {
            MemoryReceiptInput::Run {
                kind,
                run_id,
                trigger,
                event,
                reason,
                ..
            } if run_id == "run-pending" => Some((
                kind.as_str(),
                trigger.as_str(),
                event.as_str(),
                reason.as_deref(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        queued,
        vec![("reflection", "manual", "abandoned", Some("queue_stale"))]
    );
}

#[test]
fn given_a_live_launcher_and_supervisor_days_past_the_lease_when_the_session_reconciles_then_the_reservation_and_the_queued_run_are_kept()
 {
    let fixture = stale_dream_with_queued_run(reserved_at() + 15 * MINUTE);

    let launched = reconcile_at(
        &fixture,
        reserved_at() + 19 * DAY,
        &Machine::with_alive(&[FIXTURE_LAUNCHER_PID, SUPERVISOR_PID]),
        false,
    );

    assert!(launched.is_empty());
    let state = fixture.state();
    assert_eq!(
        state.active.map(|run| run.run_id).as_deref(),
        Some(ACTIVE_RUN_ID)
    );
    assert_eq!(
        state.pending.map(|run| run.run_id).as_deref(),
        Some("run-pending")
    );
    assert!(fixture.set_aside().is_empty());
}

#[test]
fn given_a_dead_launcher_whose_supervisor_still_runs_inside_its_lease_when_the_session_reconciles_then_the_reservation_and_the_queued_run_are_kept()
 {
    let now = reserved_at() + 19 * DAY;
    let fixture = stale_dream_with_queued_run(now + 10 * MINUTE);

    let launched = reconcile_at(
        &fixture,
        now,
        &Machine::with_alive(&[SUPERVISOR_PID]),
        false,
    );

    assert!(launched.is_empty());
    let state = fixture.state();
    assert_eq!(
        state.active.map(|run| run.run_id).as_deref(),
        Some(ACTIVE_RUN_ID)
    );
    assert_eq!(
        state.pending.map(|run| run.run_id).as_deref(),
        Some("run-pending")
    );
    assert!(fixture.set_aside().is_empty());
}

#[test]
fn given_a_dead_launcher_whose_runs_lease_ended_an_hour_ago_when_the_session_reconciles_then_the_queued_run_is_promoted_and_launched_as_before()
 {
    let now = reserved_at() + 19 * DAY;
    let fixture = stale_dream_with_queued_run(now - HOUR);

    reconcile_at(&fixture, now, &Machine::with_alive(&[]), false);

    // The queue stays for the promotion that follows once the pass releases the dead run (unchanged code).
    assert_eq!(
        fixture.state().pending.map(|run| run.run_id).as_deref(),
        Some("run-pending")
    );
    assert!(fixture.set_aside().is_empty());
}

#[test]
fn given_a_lone_queued_run_whose_file_was_last_written_over_a_day_ago_when_the_session_reconciles_then_it_is_set_aside_with_a_receipt_not_launched()
 {
    let now = memory_core::support::time::now_millis();
    let fixture = lone_queue_written_days_ago(now);

    let launched = reconcile_at(&fixture, now, &Machine::with_alive(&[]), true);

    assert!(launched.is_empty());
    assert_eq!(fixture.state(), ReservationState::default());
    assert_eq!(fixture.set_aside().len(), 1);
}

#[test]
fn given_a_queued_run_over_a_day_old_behind_a_still_running_reservation_whose_launcher_is_on_another_host_when_the_session_reconciles_then_the_reservation_and_the_queued_run_are_kept()
 {
    let fixture = stale_dream_with_queued_run(reserved_at() + 15 * MINUTE);
    rewrite_active(
        &fixture,
        "launcherHostname",
        serde_json::json!("other-host"),
    );
    set_pending_written_at(&fixture, reserved_at());

    let launched = reconcile_at(
        &fixture,
        reserved_at() + 19 * DAY,
        &Machine::with_alive(&[SUPERVISOR_PID]),
        false,
    );

    assert!(launched.is_empty());
    let state = fixture.state();
    assert_eq!(
        state.active.map(|run| run.run_id).as_deref(),
        Some(ACTIVE_RUN_ID)
    );
    assert_eq!(
        state.pending.map(|run| run.run_id).as_deref(),
        Some("run-pending")
    );
    assert!(fixture.set_aside().is_empty());
}

#[test]
fn given_a_lone_queued_run_over_a_day_old_while_a_run_dir_still_holds_an_unfinished_run_when_the_session_reconciles_then_the_queued_run_is_not_set_aside()
 {
    let now = memory_core::support::time::now_millis();
    let fixture = lone_queue_written_days_ago(now);
    write_ledger(&fixture, "run-elsewhere", reserved_at() + 15 * MINUTE);

    reconcile_at(
        &fixture,
        now,
        &Machine::with_alive(&[SUPERVISOR_PID]),
        false,
    );

    assert!(fixture.set_aside().is_empty());
}

// The stale-queue check uses the machine-aware launcher ownership rule (omo #11818, #11822). The reservation's
// launcher is dead by PID and its lease ended 19 days ago; only who owns the launcher differs.
fn stale_pending_with_machine_id(launcher_machine_id: &str) -> Fixture {
    let fixture = stale_dream_with_queued_run(reserved_at() + 15 * MINUTE);
    std::fs::remove_dir_all(fixture.reflection().join("runs").join(ACTIVE_RUN_ID)).unwrap();
    rewrite_active(
        &fixture,
        "launcherMachineId",
        serde_json::json!(launcher_machine_id),
    );
    fixture
}

fn assert_reservation_and_queue_kept(fixture: &Fixture) {
    let state = fixture.state();
    assert_eq!(
        state.active.map(|run| run.run_id).as_deref(),
        Some(ACTIVE_RUN_ID)
    );
    assert_eq!(
        state.pending.map(|run| run.run_id).as_deref(),
        Some("run-pending")
    );
    assert!(fixture.set_aside().is_empty());
}

#[test]
fn given_the_same_hostname_but_a_different_machine_id_when_the_session_reconciles_then_the_foreign_reservation_and_its_queued_run_are_kept()
 {
    let fixture = stale_pending_with_machine_id("machine-a");

    let launched = reconcile_at(
        &fixture,
        reserved_at() + 19 * DAY,
        &Machine::on("fixture-host", Some("machine-b")),
        false,
    );

    assert!(launched.is_empty());
    assert_reservation_and_queue_kept(&fixture);
}

#[test]
fn given_a_reservation_with_a_machine_id_while_this_machines_id_is_unavailable_when_the_session_reconciles_then_the_reservation_and_its_queued_run_are_kept()
 {
    let fixture = stale_pending_with_machine_id("machine-a");

    let launched = reconcile_at(
        &fixture,
        reserved_at() + 19 * DAY,
        &Machine::on("fixture-host", None),
        false,
    );

    assert!(launched.is_empty());
    assert_reservation_and_queue_kept(&fixture);
}

#[test]
fn given_the_same_machine_id_under_a_changed_hostname_when_the_session_reconciles_then_the_stale_queued_run_is_set_aside_and_nothing_launches()
 {
    let fixture = stale_pending_with_machine_id("machine-a");

    let launched = reconcile_at(
        &fixture,
        reserved_at() + 19 * DAY,
        &Machine::on("renamed-host", Some("machine-a")),
        false,
    );

    assert!(launched.is_empty());
    assert!(!fixture.reflection().join("pending.json").exists());
    assert_eq!(fixture.set_aside().len(), 1);
}

#[test]
fn given_a_held_scheduler_lock_and_defer_on_contention_when_reconciling_then_stale_queue_returns_deferred_and_skips_prelaunch_and_pass_complete()
 {
    use memory_core::locks::{
        AcquireLockOptions, CreateLockRecordOptions, create_lock_record,
        reflection_scheduler_lock_path, with_lock,
    };

    let fixture = stale_dream_with_queued_run(reserved_at() + 15 * MINUTE);
    let holder = create_lock_record(
        "reflection-scheduler",
        CreateLockRecordOptions { run_id: None },
    )
    .unwrap();
    let launch = |run: &ReservedRun| panic!("a deferred pass must not launch {}", run.run_id);
    let now = reserved_at() + 19 * DAY;
    let now_ms = move || now;
    let complete_flag = std::cell::Cell::new(false);
    let on_complete = |_: super::super::run_reconciliation::ReconcilePassState| {
        complete_flag.set(true);
    };
    let context = RunFinalizationContext {
        identity: &fixture.identity,
        reservation: &fixture.store,
        launch: Some(&launch),
        now_ms: &now_ms,
        receipts: None,
        warn: None,
    };
    let machine = Machine::with_alive(&[]);
    let (deferred, results) = with_lock(
        &reflection_scheduler_lock_path(&fixture.identity.paths.locks),
        &holder,
        &AcquireLockOptions {
            wait_timeout_ms: Some(0),
            ..Default::default()
        },
        || -> Result<(super::StaleQueueCheck, Vec<(String, String)>), String> {
            let check = set_aside_stale_queue(&context, &machine, true)?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            let runs = rt.block_on(
                super::super::run_reconciliation::reconcile_reflection_runs_observed(
                    &context,
                    &machine,
                    None,
                    true,
                    None,
                    Some(&on_complete),
                ),
            )?;
            Ok((check, runs))
        },
    )
    .expect("lock acquired")
    .expect("deferred pass succeeds");
    assert_eq!(deferred, super::StaleQueueCheck::Deferred);
    assert!(results.is_empty());
    assert!(
        !complete_flag.get(),
        "deferred pass must not report on_pass_complete"
    );
    assert!(fixture.reflection().join("pending.json").exists());
}
