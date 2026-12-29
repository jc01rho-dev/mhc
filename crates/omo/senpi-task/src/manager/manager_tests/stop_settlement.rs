//! Deterministic single-owner cancellation settlement (upstream `stopSettlement`,
//! `manager/manager-outcome.ts:38`).
//!
//! A manager-initiated cancel destroys the resident task, which forgets the live handle; the outcome
//! watcher's ownership re-check then fails and, without the pending-stop settlement, an isolated
//! child's `merge_result` is silently dropped. The cancel is registered as pending BEFORE the
//! steering call and settled on every path by a drop guard, so the watcher waits for the cancel and
//! still settles the isolation, leaving the cancel as the single terminal writer.
//!
//! Regression shape: this fails before the seam exists (the settle never lands) and passes after it.
//! It subscribes to the store's OWN mutation event (the write that publishes `merge_result`) BEFORE
//! the cancel, settles the fake handle's outcome itself (the fake's `abort` only counts), then waits
//! on that signal with a task-id predicate under one shared mutex, so it never polls and never races
//! the persistence it asserts. The state dir carries no baseline, so the settle resolves through the
//! independent baseline-unavailable path and never reaches the isolation runtime.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Instant;

use isolation_core::{
    BackendKind, DeltaPatchResult, IsolationError, IsolationHandle, IsolationMergeOptions,
    IsolationMergeResult, IsolationOwner, OwnerProbe, SweepResult, WorktreeBaseline,
};

use crate::isolation::{EnsureInput, IsolationRuntime};
use crate::manager::isolation_wiring::IsolationSettings;
use crate::manager::manager_tests::fakes::{
    FakeRunner, HarnessOptions, Project, WAIT, base_spec, lock, make_manager,
};
use crate::manager::types::{StartResult, TaskManagerOptions};
use crate::runners::RunnerOutcome;
use crate::state::{
    IsolationMergeKind, IsolationMergeMode, IsolationRecord, TaskIsolationSpec, TaskRecord,
    TaskStatus,
};
use crate::steering::{CancelOptions, CancelOutcome};
use crate::store::TaskRecordStore;

/// Records every isolation call. `capture_delta` fails on purpose, so the settle resolves through the
/// baseline-unavailable path and lands a `retained` merge result without touching the filesystem.
#[derive(Default)]
struct RecordingRuntime {
    calls: Mutex<Vec<String>>,
}

impl RecordingRuntime {
    fn calls(&self) -> Vec<String> {
        lock(&self.calls).clone()
    }
}

impl IsolationRuntime for RecordingRuntime {
    fn resolve_repo_root(&self, _cwd: &Path) -> Option<PathBuf> {
        None
    }

    fn capture_baseline(&self, _repo_root: &Path) -> Result<WorktreeBaseline, IsolationError> {
        Err(IsolationError::other(
            "unused in the cancellation regression",
        ))
    }

    fn ensure(&self, _input: &EnsureInput) -> Result<IsolationHandle, IsolationError> {
        Err(IsolationError::other(
            "unused in the cancellation regression",
        ))
    }

    fn capture_delta(
        &self,
        _merged_dir: &Path,
        _baseline: &WorktreeBaseline,
    ) -> Result<DeltaPatchResult, IsolationError> {
        lock(&self.calls).push("capture_delta".to_string());
        Err(IsolationError::other(
            "unused in the cancellation regression",
        ))
    }

    fn merge(
        &self,
        _options: IsolationMergeOptions,
    ) -> Result<IsolationMergeResult, IsolationError> {
        lock(&self.calls).push("merge".to_string());
        Err(IsolationError::other(
            "unused in the cancellation regression",
        ))
    }

    fn cleanup(&self, _handle: &IsolationHandle) -> Result<(), IsolationError> {
        Ok(())
    }

    fn mark_saved(&self, _base_dir: &Path) -> Result<(), IsolationError> {
        Ok(())
    }

    fn may_still_write(
        &self,
        _base_dir: &Path,
        _probe: &dyn OwnerProbe,
    ) -> Result<bool, IsolationError> {
        Ok(false)
    }

    fn reclaim(&self, _base_dir: &Path, _id: &str) -> Result<(), IsolationError> {
        Ok(())
    }

    fn retain(
        &self,
        _base_dir: &Path,
        _backend: isolation_core::BackendKind,
        _reason: &str,
    ) -> Result<PathBuf, IsolationError> {
        Err(IsolationError::other(
            "unused in the cancellation regression",
        ))
    }

    fn write_owner(&self, _base_dir: &Path, _id: &str, _owner: &IsolationOwner) {}

    fn sweep(
        &self,
        _roots: &[PathBuf],
        _probe: Arc<dyn OwnerProbe>,
        _saved: std::collections::HashMap<PathBuf, String>,
    ) -> Result<SweepResult, IsolationError> {
        Ok(SweepResult::default())
    }

    fn sweep_roots(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergePause {
    Capture,
    Apply,
}

struct BlockingMergeRuntime {
    phase: MergePause,
    entered: mpsc::SyncSender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
    applied: Mutex<Vec<bool>>,
}

impl IsolationRuntime for BlockingMergeRuntime {
    fn resolve_repo_root(&self, _cwd: &Path) -> Option<PathBuf> {
        None
    }

    fn capture_baseline(&self, _repo_root: &Path) -> Result<WorktreeBaseline, IsolationError> {
        Err(IsolationError::other("baseline is supplied"))
    }

    fn ensure(&self, _input: &EnsureInput) -> Result<IsolationHandle, IsolationError> {
        Err(IsolationError::other("no handle needed"))
    }

    fn capture_delta(
        &self,
        merged_dir: &Path,
        baseline: &WorktreeBaseline,
    ) -> Result<DeltaPatchResult, IsolationError> {
        let delta = isolation_core::capture_delta_patch(merged_dir, baseline)?;
        if self.phase == MergePause::Capture {
            self.entered.send(()).expect("capture observer");
            lock(&self.resume)
                .recv_timeout(WAIT)
                .expect("resume capture");
        }
        Ok(delta)
    }

    fn merge(
        &self,
        options: IsolationMergeOptions,
    ) -> Result<IsolationMergeResult, IsolationError> {
        lock(&self.applied).push(options.apply);
        let result = isolation_core::merge_isolated_changes(options)?;
        if self.phase == MergePause::Apply {
            self.entered.send(()).expect("merge observer");
            lock(&self.resume).recv_timeout(WAIT).expect("resume merge");
        }
        Ok(result)
    }

    fn cleanup(&self, _handle: &IsolationHandle) -> Result<(), IsolationError> {
        Ok(())
    }

    fn mark_saved(&self, _base_dir: &Path) -> Result<(), IsolationError> {
        Ok(())
    }

    fn may_still_write(
        &self,
        _base_dir: &Path,
        _probe: &dyn OwnerProbe,
    ) -> Result<bool, IsolationError> {
        Ok(false)
    }

    fn reclaim(&self, _base_dir: &Path, _id: &str) -> Result<(), IsolationError> {
        Ok(())
    }

    fn retain(
        &self,
        _base_dir: &Path,
        _backend: isolation_core::BackendKind,
        _reason: &str,
    ) -> Result<PathBuf, IsolationError> {
        Err(IsolationError::other("no handle to retain"))
    }

    fn write_owner(&self, _base_dir: &Path, _id: &str, _owner: &IsolationOwner) {}

    fn sweep(
        &self,
        _roots: &[PathBuf],
        _probe: Arc<dyn OwnerProbe>,
        _saved: std::collections::HashMap<PathBuf, String>,
    ) -> Result<SweepResult, IsolationError> {
        Ok(SweepResult::default())
    }

    fn sweep_roots(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}

struct BlockingDestruction {
    target: Mutex<Option<String>>,
    entered: mpsc::SyncSender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
}

impl crate::steering::DestructionPort for BlockingDestruction {
    fn destroy_resident_task(
        &self,
        task_id: &str,
        _cause: crate::lifecycle::DestroyCause,
    ) -> Result<(), crate::host::HostError> {
        let blocks_this_task = {
            let target = lock(&self.target);
            target.as_deref() == Some(task_id)
        };
        if blocks_this_task {
            self.entered.send(()).expect("observe first cancellation");
            lock(&self.resume)
                .recv_timeout(WAIT)
                .expect("resume first cancellation");
        }
        Ok(())
    }
}

fn isolated_spec(base_dir: &Path) -> TaskIsolationSpec {
    TaskIsolationSpec {
        backend: BackendKind::Rcopy,
        fell_back: Some(false),
        merged_dir: base_dir.join("m").to_string_lossy().into_owned(),
        base_dir: base_dir.to_string_lossy().into_owned(),
        mode: IsolationMergeMode::Patch,
        apply: true,
    }
}

/// Blocks until the store PERSISTS `task_id`'s merge result. The store's mutation event is the
/// signal, and the callback and this waiter share one mutex, so a write landing between the
/// predicate read and the wait cannot be missed. Bounded by [`WAIT`]; no polling.
fn wait_for_merge_result(
    store: &TaskRecordStore,
    task_id: &str,
    signal: &Arc<(Mutex<()>, Condvar)>,
) -> TaskRecord {
    let deadline = Instant::now() + WAIT;
    let (mutex, wake) = &**signal;
    let mut guard = lock(mutex);
    loop {
        let record = store.load(task_id).expect("load").expect("record");
        if record
            .isolation
            .as_ref()
            .and_then(|isolation| isolation.merge_result.as_ref())
            .is_some()
        {
            return record;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "the cancelled run's merge result was never persisted"
        );
        guard = wake
            .wait_timeout(guard, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
}

#[test]
fn given_a_manager_cancel_of_an_isolated_run_when_the_watcher_settles_then_the_merge_result_lands_and_cancelled_stands()
 {
    let project = Project::new();
    let runner = FakeRunner::new();
    let runtime = Arc::new(RecordingRuntime::default());
    let wired: Arc<dyn IsolationRuntime> = runtime.clone();
    let harness = make_manager(HarnessOptions {
        in_process: Some(runner.clone()),
        process: Some(runner.clone()),
        customize: Some(Box::new(move |options: &mut TaskManagerOptions| {
            options.isolation = Some(wired);
            options.isolation_settings = IsolationSettings {
                enabled: false,
                backend: Some(BackendKind::Rcopy),
                merge: IsolationMergeMode::Patch,
                apply: true,
            };
        })),
        ..HarnessOptions::default()
    });

    // A normal launch first (isolation is off at spawn time), so a real handle is tracked and the
    // outcome watcher is armed exactly as production arms it.
    let task_id = match harness.manager.start(&base_spec()) {
        StartResult::Started(task) => task.task_id,
        other => panic!("expected a started task, got {other:?}"),
    };
    let handle = runner.wait_handle(&task_id);

    // The run is isolated from here on: the persisted record carries the isolation spec with no
    // merge result, exactly the state a cancelled isolated child leaves behind.
    let base_dir = project.dir.path().join("sandbox");
    harness
        .store
        .mutate(&task_id, |record| TaskRecord {
            isolation: Some(IsolationRecord::new(isolated_spec(&base_dir))),
            ..record.clone()
        })
        .expect("isolation stamped on the record");
    assert!(
        harness
            .store
            .load(&task_id)
            .expect("load")
            .is_some_and(|record| record.isolation.is_some()),
        "the record must carry the isolation spec before the cancel"
    );

    // Subscribe to the store's own mutation event BEFORE the cancel: the merge result is published by
    // the settle's write, so the WRITE is the event to await, never the runtime call that precedes it.
    let signal = Arc::new((Mutex::new(()), Condvar::new()));
    let notifier = signal.clone();
    harness.store.set_mutation_listener(Some(Arc::new(move || {
        let _guard = lock(&notifier.0);
        notifier.1.notify_all();
    })));
    let outcome = harness
        .manager
        .cancel_task(&task_id, Some("regression cancel"), Default::default())
        .expect("cancel applied");
    assert!(
        matches!(outcome, CancelOutcome::Cancelled { .. }),
        "the cancel must be applied from running, got {outcome:?}"
    );
    // The fake's `abort` only counts; the watcher needs the handle's real outcome to run.
    handle.settle(RunnerOutcome::Cancelled);
    let record = wait_for_merge_result(&harness.store, &task_id, &signal);
    harness.store.set_mutation_listener(None);
    assert_eq!(
        record.status,
        TaskStatus::Cancelled,
        "the cancel is the single terminal writer; the watcher must not overwrite it"
    );
    let merge = record
        .isolation
        .as_ref()
        .and_then(|isolation| isolation.merge_result.as_ref())
        .expect("the cancelled run's merge result");
    assert_eq!(
        merge.kind,
        IsolationMergeKind::Retained,
        "a cancel never merges"
    );
    assert!(!merge.changes_applied);
    assert_eq!(merge.reason.as_deref(), Some("child did not complete"));
    // No baseline is persisted for this task, so the settle lands the independent missing-baseline
    // result and never touches the runtime.
    assert!(merge.patch_path.is_none());
    assert!(
        merge
            .error
            .as_deref()
            .is_some_and(|error| error.contains("baseline is unavailable")),
        "expected the missing-baseline retained result, got {:?}",
        merge.error
    );
    assert!(
        runtime.calls().is_empty(),
        "the missing-baseline settle must not reach the runtime, calls: {:?}",
        runtime.calls()
    );
    harness.manager.forget(&task_id);
}

#[test]
fn a_blocked_cancel_does_not_delay_a_different_task() {
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (resume_tx, resume_rx) = mpsc::sync_channel(1);
    let destruction = Arc::new(BlockingDestruction {
        target: Mutex::new(None),
        entered: entered_tx,
        resume: Mutex::new(resume_rx),
    });
    let wired = destruction.clone();
    let runner = FakeRunner::new();
    let harness = make_manager(HarnessOptions {
        in_process: Some(runner.clone()),
        process: Some(runner.clone()),
        customize: Some(Box::new(move |options: &mut TaskManagerOptions| {
            options.destruction = Some(wired);
        })),
        ..HarnessOptions::default()
    });
    let first = match harness.manager.start(&base_spec()) {
        StartResult::Started(task) => task.task_id,
        other => panic!("expected first task, got {other:?}"),
    };
    let second = match harness.manager.start(&base_spec()) {
        StartResult::Started(task) => task.task_id,
        other => panic!("expected second task, got {other:?}"),
    };
    let first_handle = runner.wait_handle(&first);
    let second_handle = runner.wait_handle(&second);
    *lock(&destruction.target) = Some(first.clone());
    let manager = harness.manager.clone();
    let first_id = first.clone();
    let blocked =
        std::thread::spawn(move || manager.cancel_task(&first_id, None, CancelOptions::default()));
    entered_rx
        .recv_timeout(WAIT)
        .expect("first cancellation entered teardown");
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let manager = harness.manager.clone();
    let second_id = second.clone();
    let other = std::thread::spawn(move || {
        done_tx
            .send(manager.cancel_task(&second_id, None, CancelOptions::default()))
            .expect("report second cancellation");
    });
    let second_result = done_rx.recv_timeout(WAIT);
    resume_tx.send(()).expect("resume first cancellation");
    let first_result = blocked
        .join()
        .expect("first cancellation thread")
        .expect("first cancellation");
    other.join().expect("second cancellation thread");
    first_handle.settle(RunnerOutcome::Cancelled);
    second_handle.settle(RunnerOutcome::Cancelled);
    crate::manager::outcome::test_barrier::wait_until_consumed(Arc::as_ptr(&first_handle) as usize);
    crate::manager::outcome::test_barrier::wait_until_consumed(Arc::as_ptr(&second_handle) as usize);
    harness.manager.forget(&first);
    harness.manager.forget(&second);
    assert!(matches!(first_result, CancelOutcome::Cancelled { .. }));
    assert!(matches!(
        second_result
            .expect("unrelated cancellation was blocked")
            .expect("second cancellation"),
        CancelOutcome::Cancelled { .. }
    ));
}

#[test]
fn cancelling_an_isolated_child_orders_the_result_against_merge_ownership() {
    for phase in [MergePause::Capture, MergePause::Apply] {
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel(1);
        let runtime = Arc::new(BlockingMergeRuntime {
            phase,
            entered: entered_tx,
            resume: Mutex::new(resume_rx),
            applied: Mutex::new(Vec::new()),
        });
        let wired: Arc<dyn IsolationRuntime> = runtime.clone();
        let runner = FakeRunner::new();
        let harness = make_manager(HarnessOptions {
            in_process: Some(runner.clone()),
            process: Some(runner.clone()),
            customize: Some(Box::new(move |options: &mut TaskManagerOptions| {
                options.isolation = Some(wired);
                options.isolation_settings.apply = true;
            })),
            ..HarnessOptions::default()
        });
        let task_id = match harness.manager.start(&base_spec()) {
            StartResult::Started(task) => task.task_id,
            other => panic!("expected started task, got {other:?}"),
        };
        let handle = runner.wait_handle(&task_id);
        let fixture = isolation_core::backends::git_fixture::repo();
        let baseline =
            isolation_core::capture_baseline_default(&fixture.repo_root).expect("baseline");
        let base_dir = fixture.root.join("sandbox");
        std::fs::create_dir_all(&base_dir).expect("sandbox directory");
        let child_dir = base_dir.join("m");
        isolation_core::backends::git_fixture::git(
            &fixture.root,
            &[
                "clone",
                "--quiet",
                fixture.repo_root.to_str().expect("repo path"),
                child_dir.to_str().expect("child path"),
            ],
        )
        .expect("clone child checkout");
        std::fs::write(child_dir.join("tracked"), "child edit\n").expect("child change");
        harness
            .store
            .mutate(&task_id, |record| TaskRecord {
                isolation: Some(IsolationRecord::new(isolated_spec(&base_dir))),
                ..record.clone()
            })
            .expect("mark isolation");
        crate::isolation::baseline_store::write_baseline(
            harness.store.state_dir(),
            &task_id,
            &baseline,
        )
        .expect("save baseline");
        let (merged_tx, merged_rx) = mpsc::sync_channel(1);
        let watched = task_id.clone();
        let notified = std::sync::atomic::AtomicBool::new(false);
        harness
            .store
            .set_write_listener(Some(Arc::new(move |record, _| {
                if record.task_id == watched
                    && record
                        .isolation
                        .as_ref()
                        .and_then(|isolation| isolation.merge_result.as_ref())
                        .is_some()
                    && !notified.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    merged_tx.send(()).expect("merge observer");
                }
            })));
        handle.complete("done");
        entered_rx.recv_timeout(WAIT).expect("merge phase reached");
        let outcome = if phase == MergePause::Capture {
            let outcome = harness
                .manager
                .cancel_task(&task_id, None, CancelOptions::default())
                .expect("cancel before merge claim");
            resume_tx.send(()).expect("resume capture");
            outcome
        } else {
            // The merge claim has already been observed. Cancellation must never win, whether
            // it sees that claim or the terminal record after the merge settles.
            let manager = harness.manager.clone();
            let cancel_id = task_id.clone();
            let cancel = std::thread::spawn(move || {
                manager.cancel_task(&cancel_id, None, CancelOptions::default())
            });
            resume_tx.send(()).expect("resume apply");
            cancel.join().expect("cancel thread").expect("cancel")
        };
        merged_rx
            .recv_timeout(WAIT)
            .expect("merge result persisted");
        crate::manager::outcome::test_barrier::wait_until_consumed(Arc::as_ptr(&handle) as usize);
        harness.store.set_write_listener(None);
        let record = harness.store.load(&task_id).expect("load").expect("record");
        let merge = record
            .isolation
            .as_ref()
            .expect("isolation")
            .merge_result
            .as_ref()
            .expect("result");
        match phase {
            MergePause::Capture => {
                assert!(matches!(outcome, CancelOutcome::Cancelled { .. }));
                assert_eq!(record.status, TaskStatus::Cancelled);
                assert!(!merge.changes_applied);
                assert_eq!(*lock(&runtime.applied), vec![false]);
                assert_eq!(
                    std::fs::read_to_string(fixture.repo_root.join("tracked")).expect("parent"),
                    "base\n"
                );
                let patch =
                    std::fs::read_to_string(merge.patch_path.as_deref().expect("retained patch"))
                        .expect("read patch");
                assert!(patch.contains("+child edit"));
            }
            MergePause::Apply => {
                assert!(matches!(
                    outcome,
                    CancelOutcome::Noop {
                        status: TaskStatus::Completed,
                        ..
                    }
                ));
                assert!(merge.changes_applied);
                assert_eq!(*lock(&runtime.applied), vec![true]);
                assert_eq!(
                    std::fs::read_to_string(fixture.repo_root.join("tracked")).expect("parent"),
                    "child edit\n"
                );
                let completed = harness
                    .manager
                    .wait_for(&task_id, None, Some(WAIT))
                    .expect("completed");
                assert_eq!(completed.status, TaskStatus::Completed);
            }
        }
        harness.manager.forget(&task_id);
    }
}
