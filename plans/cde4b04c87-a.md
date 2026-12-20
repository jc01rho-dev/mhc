# Port plan: cde4b04c87-a — fence DAG reclamation and keep retention off the read path (senpi-task side)

## Verdict

port

The fork's `DagFileStore::prune_expired` still walks every checkpoint, parses it, and immediately unlinks its artifacts with no lock, lease-holder, or running-child fence and no per-run error isolation. `DagStoreOptions` has no `has_live_children` seam, `index_run_artifacts` indexes every `*.lock`, and `prune_run_artifacts` unlinks task-owner locks by scanning the checkpoint's nodes. `manager.rs` has no `recorded_lease_holder` helper (only `live_foreign_lease_holder`/`live_lease_holder`, which ignore `previousLeaseHolderPid` in the foreign-holder path), and the lease-holder fence needed by pruning is therefore unavailable. The Rust list path already does not reclaim expired runs, so the "keep retention off the read path" half is already in the new shape; only the store-level fencing half is missing. `dag_engine.rs` builds the store with `Default::default()` options and never injects a live-children probe.

## Upstream behavior

Source: `packages/senpi-task/src/dag/{store.ts,manager.ts,outstanding-stop.ts,run-lease.ts}`.

- `StoreOptions` gains `hasLiveChildren?: (record) => boolean`. `pruneExpired(now?, onFailure?)` now fences each candidate:
  - read checkpoint; skip if not expired terminal.
  - acquire the run lock non-blockingly (`tryLocked`); if busy, skip the run (no error).
  - re-read the checkpoint; skip if no longer expired.
  - `holder = recordedLeaseHolder(record)` (`leaseHolderPid ?? previousLeaseHolderPid`); if `holder !== undefined && (holder === process.pid || isProcessAlive(holder))`, skip.
  - if `hasLiveChildren?.(record) ?? record.nodes.some(running|scheduled)`, skip.
  - `pruneRunArtifacts` now acquires every key lock and task-owner lock non-blockingly in a fixed order before unlinking; if any is busy, the whole run is skipped (returns false) and retried later.
  - `pruneRunArtifacts` only unlinks a key file when its current `runId` still equals this run (rebound keys are left alone), and no longer scans the checkpoint's nodes for task-owner locks (those are indexed as `task-owner-*.lock`).
  - `indexRunArtifacts` only indexes lock files whose name starts with `task-owner-`.
  - each run is wrapped in try/catch; failures are reported through `onFailure(runId, error)` and the sweep continues with the other runs; a run that failed (e.g. EBUSY on its event file) is retried on the next sweep.
  - default `onFailure` warns `DAG retention failed for ${runId}`.
- `recordedLeaseHolder(record)` is added to `run-lease.ts` and used by the GC fence (GC never takes over even its own lease).
- `manager.ts`: `CachedRunSummary` drops `retainUntil` and gains `activeNodes: readonly {taskId,state}[]` (running/scheduled nodes with a taskId); `runSummary` returns the cached entry; `list()` no longer tracks `expiredObserved` and never calls `store.pruneExpired`. Outstanding stop on a listed summary is computed from the cached active nodes via `outstandingRunStop(tasks, summary, () => activeNodes)`, so no checkpoint is re-read on the list path.
- `outstanding-stop.ts`: `summaryOutstandingStop` is removed; `outstandingRunStop`'s doc updated to note listings cache the active node references.
- `run-lease.ts`: `recordedLeaseHolder` added.

## Upstream tests

- `store.test.ts` (new):
  - `#given an expired failed run under revival #when pruning #then its lock and leased checkpoint survive` — a run with `leaseHolderPid === process.pid` keeps its lock bytes and checkpoint when pruned under its own run lock; the sibling run is pruned; after the lock is released, writing the run without the lease and re-pruning reclaims it.
  - `#given an undeletable event file #when pruning #then other runs are reclaimed and the failed one retries` — `fs.rmSync` throwing `EBUSY` on one run's event file reports that run through `onFailure` and still prunes the other; a later sweep reclaims the failed run.
  - existing `#given expired terminal artifacts and equally old live artifacts...` now opens the store with `isProcessAlive: (pid) => pid === process.pid`.
- `manager-list-cache.test.ts`: renamed test now asserts expired checkpoints stay on disk and are served from cache until `pruneExpired` is called explicitly (no reclamation during `list()`).
- `manager.ts`/`outstanding-stop.ts` changes have no new named tests in this commit beyond the list-cache rename.

## Fork counterpart

- `crates/omo/senpi-task/src/dag/store.rs`
  - `DagStoreOptions` (line 231), `DagFileStore` (line 378), `create_dag_file_store` (line 399).
  - `DagFileStore::prune_expired` (line 719).
  - `DagFileStore::with_lock` (line 1013), `index_run_artifacts` (line 1241), `prune_run_artifacts` (line 1277).
  - `host_pid` (line 1660), `parse_date_ms` (line 1677).
- `crates/omo/senpi-task/src/dag/manager.rs`
  - `CachedRunSummary` (line 284), `DagManagerInner::list` (line 544).
  - `live_foreign_lease_holder` (line 1338), `live_lease_holder` (line 1344).
  - `DagRunRecordV1` (line 218) with `lease_holder_pid`/`previous_lease_holder_pid`/`completed_at`.
- `crates/omo/components/maho-omo-task/src/dag_engine.rs`
  - store construction (line ~420) passing `Default::default()` options; retention sweep scheduling (line ~444).

## Gap

- `DagStoreOptions`/`DagFileStore` have no `has_live_children` probe.
- `prune_expired` takes only `prune_now`; no `on_failure` callback, no fencing, no per-run isolation.
- `with_lock` has no non-blocking mode; prune cannot skip a busy run.
- `index_run_artifacts` indexes every `*.lock`, including run/key/session locks.
- `prune_run_artifacts` takes a checkpoint value, unlinks task-owner locks by scanning checkpoint nodes, does not fence keys/locks, and does not guard against rebound keys.
- `manager.rs` has no `recorded_lease_holder`; `live_foreign_lease_holder` ignores `previous_lease_holder_pid`, so the GC fence cannot see a shutdown-paused lease holder.
- `dag_engine.rs` never injects a live-children probe, so even after the store gains the seam the fence would fall back to the checkpoint's node states only.

## Implementation plan

### 1. `crates/omo/senpi-task/src/dag/store.rs`

a. Add the probe to options and store:

```rust
// in DagStoreOptions
pub has_live_children: Option<Arc<dyn Fn(&DagRunRecordV1) -> bool + Send + Sync>>,

// in DagFileStore
has_live_children: Option<Arc<dyn Fn(&DagRunRecordV1) -> bool + Send + Sync>>,
```

Import `crate::dag::manager::DagRunRecordV1` at the top of `store.rs`. Assign in `create_dag_file_store`.

b. Change the public signature (keep the old one-arg call sites compiling by updating them to pass `None`):

```rust
pub fn prune_expired(
    &self,
    prune_now: Option<i64>,
    on_failure: Option<Arc<dyn Fn(DagRunId, &DagStoreError) + Send + Sync>>,
) -> Result<Vec<DagRunId>, DagStoreError>
```

Implementation:

```rust
let prune_now = prune_now.unwrap_or_else(|| (self.now)());
let retention_ms = i64::try_from(self.retention_days).unwrap_or(i64::MAX).saturating_mul(DAY_MS);
let cutoff = prune_now.saturating_sub(retention_ms);
let mut pruned = Vec::new();
let artifacts = self.index_run_artifacts()?;
for name in list_files(&self.paths.runs, ".json")? {
    let stem = name.strip_suffix(".json").unwrap_or(&name);
    let run_id = stem.to_string();
    let checkpoint = match self.read_checkpoint::<DagRunRecordV1>(&run_id) {
        Ok(cp) => cp,
        Err(error) => {
            if let Some(cb) = &on_failure { cb(run_id, &error); }
            continue;
        }
    };
    if !expired(checkpoint.as_ref(), cutoff) { continue; }
    let reclaimed = self.with_lock_nonblocking(&self.paths.run_lock(&run_id), Some(&run_id), || -> Result<bool, DagStoreError> {
        let fresh = self.read_checkpoint::<DagRunRecordV1>(&run_id)?;
        if !expired(fresh.as_ref(), cutoff) { return Ok(false); }
        let fresh = fresh.expect("expired implies Some");
        let holder = fresh.lease_holder_pid.or(fresh.previous_lease_holder_pid);
        if let Some(pid) = holder {
            if pid == host_pid() || self.alive(pid) { return Ok(false); }
        }
        let has_live = self.has_live_children.as_ref().map(|f| f(&fresh))
            .unwrap_or_else(|| fresh.nodes.iter().any(|n| matches!(n.state, DagNodeState::Running | DagNodeState::Scheduled)));
        if has_live { return Ok(false); }
        self.prune_run_artifacts(&run_id, &artifacts)
    });
    match reclaimed {
        Ok(Some(true)) => pruned.push(run_id),
        Ok(Some(false)) | Ok(None) => {}
        Err(error) => {
            if let Some(cb) = &on_failure { cb(run_id, &error); }
        }
    }
}
Ok(pruned)
```

Add:

```rust
fn expired(checkpoint: Option<&DagRunRecordV1>, cutoff: i64) -> bool {
    let Some(cp) = checkpoint else { return false; };
    if !cp.status.is_terminal() { return false; }
    let terminal_at = cp.completed_at.clone().unwrap_or_else(|| cp.updated_at.clone());
    match parse_date_ms(&terminal_at) {
        Some(ms) => ms <= cutoff,
        None => true, // NaN never compares greater in TS
    }
}
```

c. Add non-blocking lock helper (used by prune only):

```rust
fn with_lock_nonblocking<T, F>(
    &self,
    path: &Path,
    run_id: Option<&str>,
    operation: F,
) -> Result<Option<T>, DagStoreError>
where
    F: FnOnce() -> Result<T, DagStoreError>,
{
    // assert_safe_segment on lock name
    let content = self.lock_content(run_id);
    if self.try_create_lock(path, &content)? {
        let acquired = LockHolder { pid: Some(host_pid()), content };
        let result = operation()?;
        self.remove_observed_lock(path, Some(&acquired), |_| true)?;
        return Ok(Some(result));
    }
    let Some(observed) = read_lock_holder(path)? else {
        // raced and lost; treat as busy
        return Ok(None);
    };
    if observed.pid.is_none_or(|pid| !self.alive(pid)) {
        if let Some(reclaimed) = self.reclaim_observed_lock(path, &observed, run_id)? {
            let result = operation()?;
            self.remove_observed_lock(path, Some(&reclaimed), |_| true)?;
            return Ok(Some(result));
        }
    }
    Ok(None)
}
```

d. `index_run_artifacts`: filter the lock directory to task-owner locks:

```rust
for name in list_files(&self.paths.locks, ".lock")? {
    if !name.starts_with("task-owner-") { continue; }
    ...
}
```

e. Replace `prune_run_artifacts` with the fenced version:

```rust
fn prune_run_artifacts(
    &self,
    run_id: &str,
    artifacts: &RunArtifactIndex,
) -> Result<bool, DagStoreError> {
    let keys = artifacts.key_files_by_run.get(run_id).cloned().unwrap_or_default();
    let mut locks: Vec<String> = keys
        .iter()
        .map(|name| format!("key-{}.lock", name.trim_end_matches(".json")))
        .collect();
    if let Some(task_locks) = artifacts.lock_files_by_run.get(run_id) {
        locks.extend(task_locks.clone());
    }
    self.prune_run_artifacts_locked(run_id, &keys, &locks, 0)
}

fn prune_run_artifacts_locked(
    &self,
    run_id: &str,
    keys: &[String],
    locks: &[String],
    index: usize,
) -> Result<bool, DagStoreError> {
    if index < locks.len() {
        let path = self.paths.locks.join(&locks[index]);
        return match self.with_lock_nonblocking(&path, Some(run_id), || {
            self.prune_run_artifacts_locked(run_id, keys, locks, index + 1)
        })? {
            Some(ok) => Ok(ok),
            None => Ok(false),
        };
    }
    remove_force(&self.paths.event(run_id))?;
    remove_dir_force(&self.paths.results.join(run_id))?;
    remove_force(&self.paths.root.join("skills").join(format!("{run_id}.json")))?;
    for name in keys {
        let key_path = self.paths.keys.join(name);
        if read_optional_string(read_json_file(&key_path, None, &system_now)?, "runId").as_deref()
            == Some(run_id)
        {
            remove_force(&key_path)?;
        }
    }
    remove_force(&self.paths.run(run_id))?;
    Ok(true)
}
```

The old `checkpoint` parameter is no longer needed. Update the single call site inside `prune_expired`.

f. Import `DagNodeState` in `store.rs` (for the fallback node scan).

### 2. `crates/omo/senpi-task/src/dag/manager.rs`

Add `recorded_lease_holder` and use it in the foreign-holder check:

```rust
pub fn recorded_lease_holder(record: &DagRunRecordV1) -> Option<i64> {
    record.lease_holder_pid.or(record.previous_lease_holder_pid)
}

pub fn live_foreign_lease_holder(record: &DagRunRecordV1) -> Option<i64> {
    recorded_lease_holder(record)
        .filter(|pid| *pid != i64::from(std::process::id()) && process_is_alive(*pid))
}
```

`live_lease_holder` can be left as-is (it already does the same `or` + alive).

No change to `CachedRunSummary`/`list()` is required for the Rust port: the list path already never reclaims expired runs and never reads a checkpoint for outstanding stop (outstanding stop is computed only on the snapshot/amend paths via `set_outstanding_stop_source`). Document this in the plan so the implementer does not chase the TS `activeNodes` cache change.

### 3. `crates/omo/components/maho-omo-task/src/dag_engine.rs`

Inject the live-children probe when opening the store. Replace `Default::default()` options with:

```rust
let has_live_children = {
    let task_manager = engine.manager.clone();
    Arc::new(move |record: &senpi_task::dag::manager::DagRunRecordV1| {
        if !task_manager.live_owned_tasks(&record.run_id).is_empty() {
            return true;
        }
        for node in &record.nodes {
            if let Some(task_id) = &node.task_id {
                if let Some(task) = task_manager.get(task_id) {
                    if task.owner.is_none() && !task.status.is_terminal() {
                        return true;
                    }
                }
            }
        }
        false
    })
};
let store = Arc::new(senpi_task::dag::store::create_dag_file_store(
    &...config...,
    senpi_task::dag::store::DagStoreOptions {
        has_live_children: Some(has_live_children),
        ..Default::default()
    },
)?);
```

`Arc` is already in scope in `dag_engine.rs` (used elsewhere); `DagRunRecordV1` is reachable as `senpi_task::dag::manager::DagRunRecordV1`.

## Test plan

- `crates/omo/senpi-task/src/dag/store_tests.rs`
  - Add `given_an_expired_failed_run_under_revival_when_pruning_then_its_lock_and_leased_checkpoint_survive`: seed two expired failed runs, one with `leaseHolderPid = process.pid`; under `store.with_run_lock(run_id, ...)` assert `prune_expired(None, None)` returns only the other run, the locked run's lock bytes are unchanged and its checkpoint still exists; after release, rewrite the locked run without the lease and assert a second `prune_expired(None, None)` reclaims it.
  - Add `given_an_undeletable_event_file_when_pruning_then_other_runs_are_reclaimed_and_the_failed_one_retries`: spy on `fs::remove_file`/`fs::remove_dir_all` (or a `DagFs` impl) to throw `io::ErrorKind::Other` with message "sharing violation" for one run's event path; pass `Some(Arc::new(|id, err| failures.push((id, err))))`; assert the returned vec contains only the other run, `failures == [(run_id, _)]`, and a second `prune_expired(None, None)` reclaims the failed run once the fault is removed. Rust equivalent of the TS `spyOn(fs, "rmSync")`.
  - Update `retention_store` (or the specific test) to pass `is_process_alive: Some(Arc::new(|pid| pid == host_pid()))` where the test relies on a dead owner, matching the upstream change. Existing call sites `prune_expired(None)` / `prune_expired(Some(now))` become `prune_expired(None, None)` / `prune_expired(Some(now), None)`.
- `crates/omo/senpi-task/src/dag/manager_tests.rs`: no new test required; the list path already does not reclaim. The TS `manager-list-cache.test.ts` rename has no Rust counterpart file.
- `crates/omo/components/maho-omo-task/src/dag_retention_sweep.rs` (task-b): sweep should call `store.prune_expired(None, Some(callback))` so per-run failures are logged per run; see overlap.

## Overlap and risks

- Sibling `cde4b04c87-b` owns `dag-retention-sweep.ts`/`dag-runtime.ts`. In Rust that maps to `crates/omo/components/maho-omo-task/src/dag_retention_sweep.rs` and `dag_engine.rs`. This plan touches `dag_engine.rs` only to inject `has_live_children`; the sweep's move to `repeat`/cancel and per-run failure logging belongs to task-b. Coordinate so task-b's sweep calls the new two-arg `prune_expired`.
- `dag-retention-sweep.rs` currently calls `store.prune_expired(None)`; after this change it must compile against the new signature (`prune_expired(None, None)` or with a callback). Task-b should land after this plan's store change.
- `live_foreign_lease_holder` now consults `previous_lease_holder_pid`. Callers in `node_control_context.rs` and `node_retry.rs` already treat any `Some(pid)` as "held by another live process", so behavior only widens (a shutdown-paused lease holder is now seen). Verify no test asserts the old narrower behavior.
- `prune_run_artifacts` signature change is private; only `prune_expired` calls it, so no external breakage. `DagStoreOptions` gains an `Option` field and remains `Default`.
- Risk: `with_lock_nonblocking` reuses `reclaim_observed_lock`, which may sleep on Windows cleanup retries; acceptable because it only happens for stale locks. Busy live locks return immediately.
- Risk: the fallback node-state scan uses `DagNodeState::Running/Scheduled`; ensure `DagNodeState` is imported in `store.rs`.
