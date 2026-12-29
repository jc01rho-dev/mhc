//! isolation/settle.ts: merge (or retain) an isolated child's clone at the end of its run.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use isolation_core::{IsolationError, IsolationHandle, WorktreeBaseline};

use crate::isolation::baseline_store::read_baseline;
use crate::isolation::runtime::IsolationRuntime;
use crate::state::{IsolationMergeKind, IsolationMergeResult, TaskIsolationSpec};

/// Merge kinds whose changes did not land: the clone is the only copy of the work, so it is renamed aside, never deleted.
pub(crate) fn unlanded_kind(kind: IsolationMergeKind) -> bool {
    matches!(
        kind,
        IsolationMergeKind::NotApplied | IsolationMergeKind::BranchMergeFailed
    )
}

/// Input of settle_isolation (TS SettleIsolationInput).
pub struct SettleIsolationInput<'a> {
    pub runtime: &'a dyn IsolationRuntime,
    pub state_dir: &'a Path,
    pub task_id: &'a str,
    pub isolation: &'a TaskIsolationSpec,
    /// Claim the right to change the parent after delta capture. Without a claim, only save
    /// artifacts: only a completed child whose run is still live and uncancelled earns a merge.
    pub claim_apply: Option<&'a dyn Fn() -> bool>,
    pub reason: Option<&'a str>,
    pub baseline: Option<&'a WorktreeBaseline>,
    pub handle: Option<&'a IsolationHandle>,
}

/// Capture the delta, merge (or retain), then dispose of the workspace.
pub fn settle_isolation(input: &SettleIsolationInput<'_>) -> IsolationMergeResult {
    let started = crate::state::system_now_ms();
    let elapsed = |now: u64| now.saturating_sub(started);
    // Nothing was saved from the clone, so it stays, marked so that no later sweep takes it.
    let unsettled = |error: String| {
        let result = IsolationMergeResult::retained(
            Some(error),
            input.reason.map(str::to_string),
            elapsed(crate::state::system_now_ms()),
        );
        dispose(input, result, Some("unsettled"))
    };

    let baseline = match input.baseline {
        Some(baseline) => Cow::Borrowed(baseline),
        None => match read_baseline(input.state_dir, input.task_id) {
            Ok(Some(baseline)) => Cow::Owned(baseline),
            Ok(None) => {
                return unsettled(
                    "isolation baseline is unavailable; the clone is left for manual inspection"
                        .to_string(),
                );
            }
            Err(error) => return unsettled(error.to_string()),
        },
    };

    let delta = match input
        .runtime
        .capture_delta(Path::new(&input.isolation.merged_dir), &baseline)
    {
        Ok(delta) => delta,
        Err(error) => return unsettled(error.to_string()),
    };

    let options = isolation_core::IsolationMergeOptions {
        id: input.task_id.to_string(),
        artifacts_dir: input.state_dir.to_path_buf(),
        lock_hook: None,
        commit_message: None,
        mode: input.isolation.mode.into(),
        apply: input.isolation.apply && input.claim_apply.is_some_and(|claim| claim()),
        repo_root: baseline.root.repo_root.clone(),
        isolation_dir: PathBuf::from(&input.isolation.merged_dir),
        baseline: baseline.into_owned(),
        delta: Some(delta),
    };
    let core = match input.runtime.merge(options) {
        Ok(core) => core,
        Err(error) => return unsettled(error.to_string()),
    };

    let result = project(&core, elapsed(crate::state::system_now_ms()), input.reason);
    let keep = unlanded_kind(result.kind).then(|| result.kind.as_str());
    dispose(input, result, keep)
}

/// Without `keep`, the reason to keep the clone, it is removed.
fn dispose(
    input: &SettleIsolationInput<'_>,
    mut result: IsolationMergeResult,
    keep: Option<&str>,
) -> IsolationMergeResult {
    match dispose_workspace(input, keep) {
        Ok(retained_dir) => result.retained_dir = retained_dir,
        Err(error) => {
            // The merge already finished. A busy workspace cannot undo changes in the parent.
            let merged_dir = &input.isolation.merged_dir;
            if keep.is_some() && Path::new(merged_dir).exists() {
                result.retained_dir = Some(merged_dir.clone());
            }
            let warning = format!("Workspace disposal failed: {error}");
            result.error = Some(match result.error.filter(|existing| !existing.is_empty()) {
                Some(existing) => format!("{existing}\n{warning}"),
                None => warning,
            });
        }
    }
    result
}

/// Project the core merge result into the task-level IsolationMergeResult.
fn project(
    core: &isolation_core::IsolationMergeResult,
    duration_ms: u64,
    reason: Option<&str>,
) -> IsolationMergeResult {
    IsolationMergeResult {
        kind: core.state.kind,
        changes_applied: core.state.changes_applied,
        duration_ms: Some(duration_ms),
        patch_path: core.patch_path.clone(),
        error: core.state.warning.clone(),
        reason: reason.map(str::to_string),
        summary_path: Some(core.summary_path.clone()),
        files_changed: Some(core.files_changed),
        nested_patch_paths: core.nested_patch_paths.clone(),
        branch_name: core.state.branch_name.clone(),
        partial: core.state.partial,
        conflict: core.state.conflict.clone(),
        manual_command: core.state.manual_command.clone(),
        retained_dir: None,
    }
}

/// A clone whose changes could not land is renamed aside instead of deleted, and the new place of the checkout is
/// returned. Without a handle (a crash salvaged by a later process) any other clone is only marked saved: the startup
/// sweep owns reclamation once the dead owner is proven.
fn dispose_workspace(
    input: &SettleIsolationInput<'_>,
    keep: Option<&str>,
) -> Result<Option<String>, IsolationError> {
    let base_dir = Path::new(&input.isolation.base_dir);
    if let Some(reason) = keep {
        let retained = input
            .runtime
            .retain(base_dir, input.isolation.backend, reason)?;
        let checkout = Path::new(&input.isolation.merged_dir)
            .strip_prefix(base_dir)
            .map_or_else(|_| retained.clone(), |inside| retained.join(inside));
        return Ok(Some(checkout.to_string_lossy().into_owned()));
    }
    let marked = input.runtime.mark_saved(base_dir);
    match input.handle {
        // On a full disk the mark fails, and removing the clone is what helps.
        Some(handle) => input.runtime.cleanup(handle)?,
        None => marked?,
    }
    Ok(None)
}
