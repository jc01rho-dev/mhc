//! Producer-independent contract tests for the isolation CONSUMER.
//!
//! These exercise the consumer orchestration (prepare refusal / settle / salvage / details) against a
//! FakeIsolationRuntime that performs NO real cloning, so the contract is pinned without a real
//! sandbox. The fake implements the port with canned values and records the calls it received,
//! mirroring packages/senpi-task/src/manager/__fixtures__/isolation-fakes.ts.
//!
//! The producer owns the private fields of `IsolationHandle`; handle-dependent tests obtain one
//! through the producer's test backend instead of constructing a fake handle.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use isolation_core::{
    BackendKind, DeltaPatchResult, IsolationError, IsolationHandle, IsolationMergeOptions,
    IsolationMergeResult, IsolationOwner, MergeKind, MergeState, OwnerProbe, RepoBaseline,
    SweepResult, WorktreeBaseline,
};

use crate::isolation::details::{isolation_details, isolation_line};
use crate::isolation::prepare::{IsolationPreparation, PrepareIsolationInput, prepare_isolation};
use crate::isolation::runtime::{EnsureInput, IsolationRuntime};
use crate::isolation::salvage::{needs_crash_salvage, owes_isolated_work, sweep_roots_for};
use crate::isolation::settle::{SettleIsolationInput, settle_isolation};
use crate::manager::isolation_wiring::IsolationSettings;
use crate::state::{
    IsolationMergeMode, IsolationMergeResult as TaskMergeResult, IsolationRecord,
    TaskIsolationSpec, TaskRecord, TaskStatus, create_task_record,
};

/// A fake runtime that performs no cloning and records the calls it received.
#[derive(Default)]
struct FakeRuntime {
    repo_root: Option<PathBuf>,
    baseline_fails: bool,
    drop_fails: bool,
    handle: Mutex<Option<IsolationHandle>>,
    merge_fails: bool,
    cleanup_fails: bool,
    calls: Mutex<Vec<String>>,
    roots: Vec<PathBuf>,
}

impl FakeRuntime {
    fn recording(&self, call: &str) {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(call.to_string());
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

fn baseline(repo_root: &Path) -> WorktreeBaseline {
    WorktreeBaseline {
        root: RepoBaseline {
            repo_root: repo_root.to_path_buf(),
            head_commit: "deadbeef".to_string(),
            staged: String::new(),
            unstaged: String::new(),
            untracked_files: Vec::new(),
            untracked_patch: String::new(),
        },
        nested: Vec::new(),
    }
}

impl IsolationRuntime for FakeRuntime {
    fn resolve_repo_root(&self, _cwd: &Path) -> Option<PathBuf> {
        self.recording("resolve_repo_root");
        self.repo_root.clone()
    }

    fn capture_baseline(&self, repo_root: &Path) -> Result<WorktreeBaseline, IsolationError> {
        self.recording("capture_baseline");
        if self.baseline_fails {
            return Err(IsolationError::other("baseline boom"));
        }
        Ok(baseline(repo_root))
    }

    fn ensure(&self, _input: &EnsureInput) -> Result<IsolationHandle, IsolationError> {
        self.recording("ensure");
        self.handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| IsolationError::other("fake runtime does not build a real handle"))
    }

    fn drop_uncloned_ignored_repos(
        &self,
        _isolation_dir: &Path,
        baseline: WorktreeBaseline,
    ) -> Result<WorktreeBaseline, IsolationError> {
        self.recording("drop_uncloned_ignored_repos");
        if self.drop_fails {
            return Err(IsolationError::other("clone is missing"));
        }
        Ok(baseline)
    }

    fn capture_delta(
        &self,
        _merged_dir: &Path,
        _baseline: &WorktreeBaseline,
    ) -> Result<DeltaPatchResult, IsolationError> {
        self.recording("capture_delta");
        Ok(DeltaPatchResult {
            root_patch: "patch".to_string(),
            nested_patches: Vec::new(),
        })
    }

    fn merge(
        &self,
        _options: IsolationMergeOptions,
    ) -> Result<IsolationMergeResult, IsolationError> {
        self.recording("merge");
        if self.merge_fails {
            return Err(IsolationError::other("merge boom"));
        }
        Ok(IsolationMergeResult {
            state: MergeState::new(MergeKind::Applied, true),
            patch_path: Some("patch.diff".to_string()),
            nested_patch_paths: None,
            summary_path: "summary.md".to_string(),
            files_changed: 1,
        })
    }

    fn cleanup(&self, _handle: &IsolationHandle) -> Result<(), IsolationError> {
        self.recording("cleanup");
        if self.cleanup_fails {
            return Err(IsolationError::other("workspace busy"));
        }
        Ok(())
    }

    fn retain(
        &self,
        base_dir: &Path,
        _backend: BackendKind,
        reason: &str,
    ) -> Result<PathBuf, IsolationError> {
        self.recording(&format!("retain:{reason}"));
        Ok(PathBuf::from(format!("{}.retained-1", base_dir.display())))
    }

    fn mark_saved(&self, _base_dir: &Path) -> Result<(), IsolationError> {
        self.recording("mark_saved");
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
        self.recording("reclaim");
        Ok(())
    }

    fn write_owner(&self, _base_dir: &Path, _id: &str, _owner: &IsolationOwner) {
        self.recording("write_owner");
    }

    fn sweep(
        &self,
        roots: &[PathBuf],
        _probe: Arc<dyn OwnerProbe>,
        _saved: std::collections::HashMap<PathBuf, String>,
    ) -> Result<SweepResult, IsolationError> {
        self.recording(&format!("sweep:{}", roots.len()));
        Ok(SweepResult::default())
    }

    fn sweep_roots(&self) -> Vec<PathBuf> {
        self.roots.clone()
    }
}

fn spec() -> TaskIsolationSpec {
    TaskIsolationSpec {
        backend: BackendKind::Rcopy,
        fell_back: Some(false),
        merged_dir: "/iso/t1/m".to_string(),
        base_dir: "/iso/t1".to_string(),
        mode: IsolationMergeMode::Patch,
        apply: true,
    }
}

fn record_with(isolation: Option<IsolationRecord>) -> TaskRecord {
    let input = crate::state::TaskRecordInput {
        parent_session_id: "parent".to_string(),
        root_session_id: "parent".to_string(),
        depth: 1,
        execution_mode: "in-process".to_string(),
        model: "offline/offline".to_string(),
        ..Default::default()
    };
    let record = create_task_record(input, Some(0)).expect("record");
    TaskRecord {
        status: TaskStatus::Completed,
        isolation,
        ..record
    }
}

#[test]
fn prepare_refuses_a_non_git_checkout_without_touching_the_child_cwd() {
    let runtime = FakeRuntime::default();
    let dir = tempfile::tempdir().expect("tempdir");
    let preparation = prepare_isolation(&PrepareIsolationInput {
        runtime: &runtime,
        cwd: dir.path(),
        task_id: "st_00000001",
        state_dir: dir.path(),
        backend: Some(BackendKind::Rcopy),
        mode: IsolationMergeMode::Patch,
        apply: true,
        host_pid: 1,
    });
    assert!(
        matches!(preparation, IsolationPreparation::Refused { reason } if reason == "not a git checkout")
    );
    assert_eq!(runtime.calls(), vec!["resolve_repo_root".to_string()]);
}

#[test]
fn prepare_refuses_when_the_baseline_cannot_be_captured() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runtime = FakeRuntime {
        repo_root: Some(dir.path().to_path_buf()),
        baseline_fails: true,
        ..FakeRuntime::default()
    };
    let preparation = prepare_isolation(&PrepareIsolationInput {
        runtime: &runtime,
        cwd: dir.path(),
        task_id: "st_00000001",
        state_dir: dir.path(),
        backend: Some(BackendKind::Rcopy),
        mode: IsolationMergeMode::Patch,
        apply: true,
        host_pid: 1,
    });
    assert!(
        matches!(preparation, IsolationPreparation::Refused { ref reason } if reason.starts_with("baseline capture failed"))
    );
}

#[test]
fn prepare_cleans_up_and_refuses_when_the_clone_cannot_be_matched_to_the_baseline() {
    let fixture = isolation_core::test_support::fixture();
    let handle = isolation_core::ensure_isolation(isolation_core::EnsureIsolationOptions {
        repo_root: fixture.repo_root.clone(),
        id: "st_00000001".into(),
        preferred: Some(BackendKind::Rcopy),
        backends: vec![isolation_core::test_support::backend()],
        platform: None,
        home_dir: Some(fixture.home_dir.clone()),
        owner: None,
        max_copy_bytes: None,
    })
    .expect("isolation handle");
    let runtime = FakeRuntime {
        repo_root: Some(fixture.repo_root.clone()),
        drop_fails: true,
        handle: Mutex::new(Some(handle)),
        ..FakeRuntime::default()
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let preparation = prepare_isolation(&PrepareIsolationInput {
        runtime: &runtime,
        cwd: &fixture.repo_root,
        task_id: "st_00000001",
        state_dir: dir.path(),
        backend: Some(BackendKind::Rcopy),
        mode: IsolationMergeMode::Patch,
        apply: true,
        host_pid: 1,
    });
    assert!(
        matches!(preparation, IsolationPreparation::Refused { ref reason } if reason.starts_with("baseline could not be matched to the clone: clone is missing")),
        "the failed match must refuse the spawn"
    );
    assert_eq!(
        runtime.calls(),
        vec![
            "resolve_repo_root".to_string(),
            "capture_baseline".to_string(),
            "ensure".to_string(),
            "drop_uncloned_ignored_repos".to_string(),
            "cleanup".to_string(),
        ]
    );
}

#[test]
fn settle_merges_a_completed_child_and_projects_the_result() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runtime = FakeRuntime::default();
    let isolation = spec();
    let baseline = baseline(dir.path());
    let result = settle_isolation(&SettleIsolationInput {
        runtime: &runtime,
        state_dir: dir.path(),
        task_id: "st_00000001",
        isolation: &isolation,
        claim_apply: Some(&|| true),
        reason: None,
        baseline: Some(&baseline),
        handle: None,
    });
    assert_eq!(result.kind, MergeKind::Applied);
    assert!(result.changes_applied);
    assert!(runtime.calls().contains(&"merge".to_string()));
}

#[test]
fn cleanup_failure_preserves_the_applied_result_and_reports_a_warning() {
    let fixture = isolation_core::test_support::fixture();
    let handle = isolation_core::ensure_isolation(isolation_core::EnsureIsolationOptions {
        repo_root: fixture.repo_root.clone(),
        id: "st_00000001".into(),
        preferred: Some(BackendKind::Rcopy),
        backends: vec![isolation_core::test_support::backend()],
        platform: None,
        home_dir: Some(fixture.home_dir.clone()),
        owner: None,
        max_copy_bytes: None,
    })
    .expect("isolation handle");
    let runtime = FakeRuntime {
        cleanup_fails: true,
        ..FakeRuntime::default()
    };
    let isolation = spec();
    let baseline = baseline(&fixture.repo_root);
    let result = settle_isolation(&SettleIsolationInput {
        runtime: &runtime,
        state_dir: &fixture.root,
        task_id: "st_00000001",
        isolation: &isolation,
        claim_apply: Some(&|| true),
        reason: None,
        baseline: Some(&baseline),
        handle: Some(&handle),
    });
    assert_eq!(result.kind, MergeKind::Applied);
    assert!(result.changes_applied);
    assert!(result.error.is_some());
    assert!(runtime.calls().contains(&"cleanup".to_string()));
}

#[test]
fn settle_retains_when_the_merge_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runtime = FakeRuntime {
        merge_fails: true,
        ..FakeRuntime::default()
    };
    let isolation = spec();
    let baseline = baseline(dir.path());
    let result = settle_isolation(&SettleIsolationInput {
        runtime: &runtime,
        state_dir: dir.path(),
        task_id: "st_00000001",
        isolation: &isolation,
        claim_apply: Some(&|| true),
        reason: Some("host_crashed"),
        baseline: Some(&baseline),
        handle: None,
    });
    assert_eq!(result.kind, MergeKind::Retained);
    assert!(!result.changes_applied);
    assert_eq!(result.reason.as_deref(), Some("host_crashed"));
    // The clone is the only copy of the work: it is renamed aside, and the result says where.
    assert!(runtime.calls().contains(&"retain:unsettled".to_string()));
    let kept = Path::new("/iso/t1.retained-1").join("m");
    assert_eq!(result.retained_dir.as_deref(), kept.to_str());
}

#[test]
fn a_finished_tasks_work_is_owed_until_its_delta_reached_the_artifacts() {
    let terminal = |record: &TaskRecord| record.status.is_terminal();
    let settled = |kind, summary: Option<&str>| {
        record_with(Some(IsolationRecord {
            merge_result: Some(TaskMergeResult {
                kind,
                summary_path: summary.map(str::to_owned),
                ..TaskMergeResult::retained(None, None, 1)
            }),
            ..IsolationRecord::new(spec())
        }))
    };
    for (record, owed) in [
        (record_with(None), false),
        (record_with(Some(IsolationRecord::new(spec()))), true),
        (settled(MergeKind::Retained, None), true),
        (settled(MergeKind::NotApplied, Some("summary.md")), true),
        (settled(MergeKind::Retained, Some("summary.md")), false),
        (settled(MergeKind::Applied, Some("summary.md")), false),
    ] {
        assert_eq!(owes_isolated_work(&record, &terminal), owed);
    }
    let applied = settled(MergeKind::Applied, Some("summary.md"));
    assert!(owes_isolated_work(&applied, &|_| false));
}

#[test]
fn needs_crash_salvage_is_true_only_for_a_terminal_isolated_record_without_a_merge_result() {
    let terminal = |record: &TaskRecord| record.status.is_terminal();
    let bare = record_with(Some(IsolationRecord::new(spec())));
    assert!(needs_crash_salvage(&bare, &terminal));
    let merged = record_with(Some(IsolationRecord {
        merge_result: Some(TaskMergeResult::retained(None, None, 1)),
        ..IsolationRecord::new(spec())
    }));
    assert!(!needs_crash_salvage(&merged, &terminal));
    assert!(!needs_crash_salvage(&record_with(None), &terminal));
}

#[test]
fn sweep_roots_union_the_runtime_roots_with_every_record_base_dir() {
    let runtime = FakeRuntime {
        roots: vec![PathBuf::from("/home/.omo/wt")],
        ..FakeRuntime::default()
    };
    let record = record_with(Some(IsolationRecord::new(spec())));
    let roots = sweep_roots_for(&runtime, std::slice::from_ref(&record));
    assert!(roots.contains(&PathBuf::from("/home/.omo/wt")));
    assert!(roots.contains(&PathBuf::from("/iso")));
}

#[test]
fn isolation_details_and_line_project_the_persisted_facts() {
    let record = record_with(Some(IsolationRecord {
        merge_result: Some(TaskMergeResult::retained(None, None, 1)),
        ..IsolationRecord::new(spec())
    }));
    let details = isolation_details(&record).expect("details");
    assert_eq!(details.backend, "rcopy");
    assert_eq!(isolation_line(&details), "isolation: retained via rcopy");
    assert!(!details.changes_applied);
}

#[test]
fn isolation_settings_from_config_keeps_auto_as_no_preference() {
    let auto = IsolationSettings::from_config(&serde_json::json!({
        "isolation": { "enabled": true, "backend": "auto", "apply": true, "merge": "patch" }
    }));
    assert_eq!(
        auto.backend, None,
        "the config sentinel 'auto' is not a backend"
    );
    assert!(auto.enabled);
    assert!(auto.apply);
    let pinned = IsolationSettings::from_config(&serde_json::json!({
        "isolation": { "enabled": true, "backend": "rcopy", "apply": false, "merge": "branch" }
    }));
    assert_eq!(pinned.backend, Some(BackendKind::Rcopy));
    assert!(!pinned.apply);
    assert_eq!(pinned.merge, IsolationMergeMode::Branch);
}

#[test]
fn isolation_settings_defaults_match_the_config_schema() {
    let default = IsolationSettings::from_config(&serde_json::json!({}));
    assert_eq!(default, IsolationSettings::default());
    assert!(!default.enabled);
    assert_eq!(
        default.backend, None,
        "the schema default backend is 'auto'"
    );
    assert!(default.apply, "the schema default for apply is true");
    assert_eq!(default.merge, IsolationMergeMode::Patch);
}

// --- a clone that differs from its baseline is refused before the child starts (7a315da0934) -----

struct DivergingRuntime {
    inner: Arc<dyn IsolationRuntime>,
    file: PathBuf,
    committed: String,
    uncommitted: String,
    handles: Mutex<Vec<PathBuf>>,
}

impl IsolationRuntime for DivergingRuntime {
    fn resolve_repo_root(&self, cwd: &Path) -> Option<PathBuf> {
        self.inner.resolve_repo_root(cwd)
    }
    fn capture_baseline(&self, repo_root: &Path) -> Result<WorktreeBaseline, IsolationError> {
        self.inner.capture_baseline(repo_root)
    }
    fn ensure(&self, input: &EnsureInput) -> Result<IsolationHandle, IsolationError> {
        std::fs::write(&self.file, &self.committed).expect("committed content");
        let result = self.inner.ensure(input);
        std::fs::write(&self.file, &self.uncommitted).expect("uncommitted content");
        if let Ok(handle) = &result {
            self.handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(handle.base_dir.clone());
        }
        result
    }
    fn capture_delta(
        &self,
        merged_dir: &Path,
        baseline: &WorktreeBaseline,
    ) -> Result<DeltaPatchResult, IsolationError> {
        self.inner.capture_delta(merged_dir, baseline)
    }
    fn merge(
        &self,
        options: IsolationMergeOptions,
    ) -> Result<IsolationMergeResult, IsolationError> {
        self.inner.merge(options)
    }
    fn cleanup(&self, handle: &IsolationHandle) -> Result<(), IsolationError> {
        self.inner.cleanup(handle)
    }
    fn retain(
        &self,
        base_dir: &Path,
        backend: BackendKind,
        reason: &str,
    ) -> Result<PathBuf, IsolationError> {
        self.inner.retain(base_dir, backend, reason)
    }
    fn mark_saved(&self, base_dir: &Path) -> Result<(), IsolationError> {
        self.inner.mark_saved(base_dir)
    }
    fn may_still_write(
        &self,
        base_dir: &Path,
        probe: &dyn OwnerProbe,
    ) -> Result<bool, IsolationError> {
        self.inner.may_still_write(base_dir, probe)
    }
    fn reclaim(&self, base_dir: &Path, id: &str) -> Result<(), IsolationError> {
        self.inner.reclaim(base_dir, id)
    }
    fn write_owner(&self, base_dir: &Path, id: &str, owner: &IsolationOwner) {
        self.inner.write_owner(base_dir, id, owner)
    }
    fn sweep(
        &self,
        roots: &[PathBuf],
        probe: Arc<dyn OwnerProbe>,
        saved: std::collections::HashMap<PathBuf, String>,
    ) -> Result<SweepResult, IsolationError> {
        self.inner.sweep(roots, probe, saved)
    }
    fn sweep_roots(&self) -> Vec<PathBuf> {
        self.inner.sweep_roots()
    }
}

fn nested_git_repo(repo_root: &Path) -> PathBuf {
    let dir = repo_root.join("lib");
    std::fs::create_dir_all(&dir).expect("nested dir");
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init"]);
    git(&["config", "user.email", "fixture@example.invalid"]);
    git(&["config", "user.name", "Fixture"]);
    git(&["config", "core.autocrlf", "false"]);
    std::fs::write(dir.join("lib.txt"), "lib\n").expect("lib file");
    git(&["add", "."]);
    git(&["commit", "-m", "lib"]);
    dir
}

fn refuse_diverging_clone(committed: &str, uncommitted: &str, nested: bool) {
    let fixture = isolation_core::backends::git_fixture::repo();
    let (path, where_segment) = if nested {
        let dir = nested_git_repo(&fixture.repo_root);
        (dir.join("lib.txt"), "lib")
    } else {
        (fixture.repo_root.join("tracked"), ".")
    };
    std::fs::write(&path, uncommitted).expect("uncommitted parent work");
    let inner =
        crate::isolation::create_isolation_runtime(&crate::isolation::IsolationRuntimeOptions {
            home_dir: Some(fixture.home_dir.clone()),
        });
    let runtime = DivergingRuntime {
        inner,
        file: path.clone(),
        committed: committed.to_string(),
        uncommitted: uncommitted.to_string(),
        handles: Mutex::default(),
    };
    let state_dir = tempfile::tempdir().expect("state dir");

    let preparation = prepare_isolation(&PrepareIsolationInput {
        runtime: &runtime,
        cwd: &fixture.repo_root,
        task_id: "st_00000001",
        state_dir: state_dir.path(),
        backend: Some(BackendKind::Rcopy),
        mode: IsolationMergeMode::Patch,
        apply: true,
        host_pid: 1,
    });

    let IsolationPreparation::Refused { reason } = preparation else {
        panic!("expected a refusal for a clone that differs from its baseline");
    };
    assert!(
        reason.contains(crate::isolation::CLONE_BASELINE_MISMATCH),
        "{reason}"
    );
    assert!(reason.contains(&format!("({where_segment})")), "{reason}");
    let handles = runtime
        .handles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(handles.len(), 1);
    assert!(!handles[0].exists(), "the clone is removed");
    assert_eq!(
        std::fs::read_to_string(&path).expect("parent work"),
        uncommitted
    );
}

#[test]
fn prepare_refuses_a_root_clone_that_differs_from_its_baseline_and_keeps_the_parent_work() {
    refuse_diverging_clone("base\n", "work\n", false);
}

#[test]
fn prepare_refuses_a_nested_clone_that_differs_from_its_baseline_and_keeps_the_parent_work() {
    refuse_diverging_clone("lib\n", "work\n", true);
}
