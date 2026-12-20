//! Incremental recovery (omo #12355, pin `run-reconciliation-incremental.test.ts`): a terminal run never
//! changes again, so a pass must not re-read and re-append the receipt of every run the identity ever kept.

use super::*;
use crate::receipts_port::MemoryReceiptsPort;
use crate::worker::run_artifacts::write_run_json_atomic;
use memory_core::receipts::MemoryReceiptInput;
use std::path::PathBuf;
use std::sync::Mutex;

struct IdleReservation;
impl super::super::runner_types::ReflectionReservationPort for IdleReservation {
    fn read_state(&self) -> Result<memory_core::reflection::ReservationState, String> {
        Ok(Default::default())
    }
    fn complete(
        &self,
        _: &str,
        _: memory_core::reflection::ReflectionOutcome,
    ) -> Result<memory_core::reflection::CompletionResult, String> {
        panic!("a terminal run never completes the reservation")
    }
}

/// Terminal runs never reach the recovery port: every call is a test failure.
struct NoRecovery;
impl ReflectionRecoveryPort for NoRecovery {
    fn hostname(&self) -> String {
        "host".into()
    }
    fn pid_liveness(&self, _: u32) -> memory_core::locks::ProcessLiveness {
        memory_core::locks::ProcessLiveness::Dead
    }
    fn process_start(&self, _: u32) -> Option<String> {
        None
    }
    fn classify(&self, _: Option<u64>, _: Option<Option<&str>>) -> RunProcessVerdict {
        panic!("a terminal run is never classified")
    }
    fn wait_outcome<'a>(
        &'a self,
        _: &'a Path,
        _: f64,
        _: Option<&'a maho_ext_api::AbortSignal>,
    ) -> ReconcileFuture<'a> {
        panic!("a terminal run is never awaited")
    }
    fn wait_until<'a>(
        &'a self,
        _: f64,
        _: Option<&'a maho_ext_api::AbortSignal>,
    ) -> ReconcileFuture<'a> {
        panic!("a terminal run is never awaited")
    }
    fn signal_group(&self, _: u64, _: &str) -> Result<(), String> {
        panic!("a terminal run is never signalled")
    }
    fn fail(
        &self,
        _: &Path,
        _: &ReservationRunLedger,
        _: bool,
        _: bool,
    ) -> Result<Option<ReservationRunResult>, String> {
        panic!("a terminal run is never failed again")
    }
    fn abandon(
        &self,
        _: &Path,
        _: &ReservationRunLedger,
    ) -> Result<Option<ReservationRunResult>, String> {
        panic!("a terminal run is never abandoned again")
    }
}

/// Records the run id of every receipt a pass appends, and reports each one written.
#[derive(Default)]
struct RecordingReceipts {
    appended: Mutex<Vec<String>>,
}
impl MemoryReceiptsPort for RecordingReceipts {
    fn append(&self, _runtime_dir: &Path, input: &MemoryReceiptInput) -> Result<bool, String> {
        let id = match input {
            MemoryReceiptInput::Run { run_id, .. } => run_id.clone(),
            MemoryReceiptInput::Facts { batch_id, .. } => batch_id.clone(),
        };
        self.appended.lock().unwrap().push(id);
        Ok(true)
    }
}
impl RecordingReceipts {
    fn take(&self) -> Vec<String> {
        let mut appended = std::mem::take(&mut *self.appended.lock().unwrap());
        appended.sort();
        appended
    }
}

struct FinalizedRuns {
    _root: tempfile::TempDir,
    identity: memory_core::identity::resolve::MemoryIdentity,
    runs_dir: PathBuf,
    run_ids: Vec<String>,
}

fn run_ledger(run_id: &str, started_at: &str) -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "runId": run_id,
        "category": "deep",
        "conversationIds": ["conversation-a"],
        "kind": "reflection",
        "trigger": "step-count",
        "startedAt": started_at,
        "hardDeadlineAt": 1,
        "terminationGraceMs": 1,
        "deadlineAt": 2,
        "mergePolicy": "auto",
        "worktreeDir": "/tmp/worktree",
        "worktreeBranch": format!("memory/{run_id}"),
        "baseSha": "base",
        "gitFilePath": "/tmp/worktree/.git",
        "gitFileSnapshot": "gitdir: x\n",
        "commonConfigPath": "/tmp/config",
        "commonConfigSnapshot": null,
    })
}

fn finalized_runs(count: usize) -> FinalizedRuns {
    let root = tempfile::tempdir().unwrap();
    let identity = memory_core::identity::resolve::MemoryIdentity {
        id: "agent-test".into(),
        safe_slug: "agent-test".into(),
        paths: memory_core::identity::layout::build_identity_paths(root.path(), "agent-test"),
    };
    let runs_dir = identity.paths.reflection.join("runs");
    let mut run_ids = Vec::new();
    for index in 0..count {
        let run_id = format!("run-finished-{index}");
        let run_dir = runs_dir.join(&run_id);
        std::fs::create_dir_all(&run_dir).unwrap();
        let generation = "2026-08-10T00:00:00.000Z";
        write_run_json_atomic(
            &run_dir.join("ledger.json"),
            &run_ledger(&run_id, generation),
            0o600,
        )
        .unwrap();
        write_run_json_atomic(
            &run_dir.join("final.json"),
            &serde_json::json!({
                "version": 1,
                "runId": run_id,
                "outcome": "merged",
                "finishedAt": "2026-08-10T00:10:00.000Z",
                "kind": "reflection",
                "generation": generation,
                "integrationSha": "abc123",
            }),
            0o600,
        )
        .unwrap();
        run_ids.push(run_id);
    }
    FinalizedRuns {
        _root: root,
        identity,
        runs_dir,
        run_ids,
    }
}

/// One pass over the fixture; returns the pass's unsettled count when it completed.
async fn pass(runs: &FinalizedRuns, receipts: &RecordingReceipts) -> Option<usize> {
    let reported = std::cell::Cell::new(None);
    let on_pass_complete = |state: ReconcilePassState| reported.set(Some(state.unsettled_runs));
    let context = RunFinalizationContext {
        identity: &runs.identity,
        reservation: &IdleReservation,
        launch: None,
        now_ms: &|| 1_723_370_460_000,
        receipts: Some(receipts),
        warn: None,
    };
    let results = reconcile_reflection_runs_observed(
        &context,
        &NoRecovery,
        None,
        true,
        None,
        Some(&on_pass_complete),
    )
    .await;
    assert_eq!(results, Ok(Vec::new()));
    reported.get()
}

#[tokio::test]
async fn given_terminal_runs_whose_receipts_a_pass_backfilled_when_the_next_pass_runs_then_it_does_no_backfill_work()
 {
    // given
    let runs = finalized_runs(3);
    let receipts = RecordingReceipts::default();
    let first = pass(&runs, &receipts).await;
    assert_eq!(receipts.take(), runs.run_ids);

    // when
    let second = pass(&runs, &receipts).await;

    // then
    assert_eq!(receipts.take(), Vec::<String>::new());
    assert_eq!([first, second], [Some(0), Some(0)]);
}

#[tokio::test]
async fn given_a_reconciled_run_whose_ledger_is_rewritten_by_a_new_generation_when_the_next_pass_runs_then_that_run_is_backfilled_again()
 {
    // given
    let runs = finalized_runs(2);
    let receipts = RecordingReceipts::default();
    pass(&runs, &receipts).await;
    receipts.take();
    let rewritten = runs.run_ids[0].clone();
    write_run_json_atomic(
        &runs.runs_dir.join(&rewritten).join("ledger.json"),
        &run_ledger(&rewritten, "2026-08-11T00:00:00.000Z"),
        0o600,
    )
    .unwrap();

    // when
    pass(&runs, &receipts).await;

    // then
    assert_eq!(receipts.take(), vec![rewritten]);
}

#[tokio::test]
async fn given_a_terminal_run_whose_receipt_write_fails_when_passes_run_then_it_stays_unsettled_and_is_retried()
 {
    // given
    struct FailingReceipts;
    impl MemoryReceiptsPort for FailingReceipts {
        fn append(&self, _: &Path, _: &MemoryReceiptInput) -> Result<bool, String> {
            Err("disk full".into())
        }
    }
    let runs = finalized_runs(1);
    let reported = std::cell::Cell::new(None);
    let on_pass_complete = |state: ReconcilePassState| reported.set(Some(state.unsettled_runs));
    let context = RunFinalizationContext {
        identity: &runs.identity,
        reservation: &IdleReservation,
        launch: None,
        now_ms: &|| 1_723_370_460_000,
        receipts: Some(&FailingReceipts),
        warn: None,
    };

    // when
    let results = reconcile_reflection_runs_observed(
        &context,
        &NoRecovery,
        None,
        true,
        None,
        Some(&on_pass_complete),
    )
    .await;

    // then
    assert_eq!(results, Ok(Vec::new()));
    assert_eq!(reported.get(), Some(1));
    assert!(
        !runs
            .runs_dir
            .join(&runs.run_ids[0])
            .join(RUN_RECONCILED_MARKER)
            .exists()
    );
}
