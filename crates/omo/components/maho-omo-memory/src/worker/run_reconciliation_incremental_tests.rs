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

/// `write_run_json_atomic`'s own steps, with the rename handed back to the caller: the temporary is written
/// and synced now, and published whenever the caller renames it.
fn prepare_atomic_rewrite(path: &Path, value: &serde_json::Value) -> (PathBuf, PathBuf) {
    use std::io::Write;
    let temporary = path.with_file_name(format!(
        "{}.prepared-{}",
        path.file_name().unwrap().to_string_lossy(),
        std::process::id()
    ));
    let mut file = std::fs::File::create_new(&temporary).unwrap();
    file.write_all(serde_json::to_string_pretty(value).unwrap().as_bytes())
        .unwrap();
    file.write_all(b"\n").unwrap();
    file.sync_all().unwrap();
    (temporary, path.to_path_buf())
}

/// Prepares the run's next generation during its first receipt append, and appends for real.
struct RewritingReceipts {
    run_dir: PathBuf,
    run_id: String,
    next_generation: &'static str,
    publications: Mutex<Vec<(PathBuf, PathBuf)>>,
}
impl MemoryReceiptsPort for RewritingReceipts {
    fn append(&self, runtime_dir: &Path, input: &MemoryReceiptInput) -> Result<bool, String> {
        let mut publications = self.publications.lock().unwrap();
        if publications.is_empty()
            && matches!(input, MemoryReceiptInput::Run { run_id, .. } if *run_id == self.run_id)
        {
            for (file, field) in [("ledger.json", "startedAt"), ("final.json", "generation")] {
                let path = self.run_dir.join(file);
                let mut value: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                value[field] = serde_json::Value::from(self.next_generation);
                publications.push(prepare_atomic_rewrite(&path, &value));
            }
        }
        memory_core::receipts::append_memory_receipt_once(runtime_dir, input)
    }
}

// Review 6288686758: an atomic rewrite whose temporary was written before the marker and renamed after the
// pass keeps the temporary's mtime, so the published files look older than the marker that certified the
// old generation.
#[tokio::test]
async fn given_a_new_generation_prepared_during_the_receipt_append_and_renamed_after_the_pass_when_the_next_full_pass_runs_then_both_generations_have_a_receipt()
 {
    // given
    let runs = finalized_runs(1);
    let run_id = runs.run_ids[0].clone();
    let receipts = RewritingReceipts {
        run_dir: runs.runs_dir.join(&run_id),
        run_id: run_id.clone(),
        next_generation: "2026-08-12T10:00:00.000Z",
        publications: Mutex::new(Vec::new()),
    };
    let context = RunFinalizationContext {
        identity: &runs.identity,
        reservation: &IdleReservation,
        launch: None,
        now_ms: &|| 1_723_370_460_000,
        receipts: Some(&receipts),
        warn: None,
    };
    assert_eq!(
        reconcile_reflection_runs_with_signal(&context, &NoRecovery, None, true, None).await,
        Ok(Vec::new())
    );
    let publications = std::mem::take(&mut *receipts.publications.lock().unwrap());
    assert_eq!(publications.len(), 2);
    for (temporary, path) in publications {
        std::fs::rename(temporary, path).unwrap();
    }

    // when
    assert_eq!(
        reconcile_reflection_runs_with_signal(&context, &NoRecovery, None, true, None).await,
        Ok(Vec::new())
    );

    // then
    let generations: std::collections::BTreeSet<String> =
        memory_core::receipts::read_memory_receipts(
            &runs.identity.paths.runtime,
            &Default::default(),
        )
        .unwrap()
        .receipts
        .into_iter()
        .filter_map(|receipt| match receipt.input {
            MemoryReceiptInput::Run {
                run_id: receipted,
                generation,
                ..
            } if receipted == run_id => Some(generation),
            _ => None,
        })
        .collect();
    assert!(
        generations.contains("2026-08-12T10:00:00.000Z"),
        "{generations:?}"
    );
    assert_eq!(generations.len(), 2, "{generations:?}");
}

#[tokio::test]
async fn given_a_version_one_marker_without_fingerprints_when_the_next_pass_runs_then_the_run_is_reread_and_the_marker_replaced()
 {
    // given
    let runs = finalized_runs(1);
    let run_dir = runs.runs_dir.join(&runs.run_ids[0]);
    write_run_json_atomic(
        &run_dir.join(RUN_RECONCILED_MARKER),
        &serde_json::json!({ "version": 1, "runId": runs.run_ids[0] }),
        0o600,
    )
    .unwrap();
    let receipts = RecordingReceipts::default();

    // when
    let unsettled = pass(&runs, &receipts).await;

    // then
    assert_eq!(receipts.take(), runs.run_ids);
    assert_eq!(unsettled, Some(0));
    let marker: serde_json::Value = read_run_json(&run_dir.join(RUN_RECONCILED_MARKER)).unwrap();
    assert_eq!(marker["version"], 2);
}
