//! A run queued behind a stale reservation is never replayed (omo #15917); port of
//! `worker/run-reconciliation-stale-queue.ts`.

use std::path::Path;

use memory_core::reflection::{
    LauncherHostOwnership, LauncherHostProbe, ReflectionTrigger, ReservationState, ReservedRun,
    launcher_host_ownership,
};

use super::{
    reservation_run_ledger::parse_reservation_run_ledger, run_artifacts::read_run_json,
    run_finalization_types::RunFinalizationContext, run_reconciliation::ReflectionRecoveryPort,
};

/// How long past its holder's lease a queued run may still launch; a reboot mid-run is recovered well inside it.
pub const STALE_QUEUE_GRACE_MS: i64 = 24 * 60 * 60_000;
const LAUNCH_WINDOW_MS: i64 = 60_000;

/// A run queued behind a reservation whose holder is gone must not be replayed days later (omo #15917). Before
/// anything promotes `pending.json`, it is set aside (moved, never deleted, with a receipt) when either:
/// - the active reservation's launcher is proven dead on this machine (by the shared machine-aware ownership
///   rule, [`launcher_is_local`]) and its lease (the launch window after `reservedAt`, extended to the run
///   ledger's hard deadline) ended more than [`STALE_QUEUE_GRACE_MS`] ago; or
/// - no reservation is active, no run dir holds an unfinished run (no lease record of any kind, on any host),
///   and `pending.json` was last written more than [`STALE_QUEUE_GRACE_MS`] ago.
///
/// A live, unprovable or other-host launcher, or any unfinished run, keeps the queue. To replay a set-aside run
/// on purpose, while no reflection is active (no `active.lock`) copy it back with
/// `cp pending.json.stale-<time> pending.json` in `runtime/reflection/`: the copy gets a fresh mtime, so the
/// 24 h rule does not set it aside again, and the next session promotes and launches it. The active
/// reservation itself is settled by the rest of the pass as before; the triggers then request whatever the
/// current state needs. A deferred pass that meets a held scheduler lock sets nothing aside.
/// Outcome of checking the stale pending queue before prelaunch reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleQueueCheck {
    /// Queue check completed (whether or not a stale pending run was set aside).
    Checked,
    /// Scheduler lock contention deferred this pass; caller must skip prelaunch and pass completion.
    Deferred,
}

pub fn set_aside_stale_queue(
    context: &RunFinalizationContext<'_>,
    recovery: &dyn ReflectionRecoveryPort,
    defer_on_scheduler_contention: bool,
) -> Result<StaleQueueCheck, String> {
    let is_stale = |state: &ReservationState, pending_written_at: Option<i64>| {
        is_stale_queue(context, recovery, state, pending_written_at)
    };
    let set_aside = match context
        .reservation
        .set_aside_pending(&is_stale, defer_on_scheduler_contention.then_some(0))
    {
        Ok(Some(run)) => run,
        Ok(None) => return Ok(StaleQueueCheck::Checked),
        Err(memory_core::reflection::ReservationError::Contention(_))
            if defer_on_scheduler_contention =>
        {
            return Ok(StaleQueueCheck::Deferred);
        }
        Err(error) => return Err(error.to_string()),
    };
    let request = &set_aside.request;
    let kind = if request.trigger == ReflectionTrigger::Dream {
        "dream"
    } else {
        "reflection"
    };
    let trigger = match request.origin {
        Some(origin) => wire_name(&origin),
        None => wire_name(&request.trigger),
    };
    crate::receipts_port::emit_memory_receipt(
        &context.identity.paths.runtime,
        &memory_core::receipts::MemoryReceiptInput::Run {
            kind: kind.to_owned(),
            run_id: set_aside.run_id.clone(),
            trigger,
            event: "abandoned".to_owned(),
            generation: memory_core::support::time::format_rfc3339_millis((context.now_ms)()),
            sha: None,
            reason: Some("queue_stale".to_owned()),
            detail: None,
        },
        context.receipts,
        context
            .warn
            .map(|warn| warn as &dyn Fn(&str, &std::collections::BTreeMap<String, String>)),
    );
    Ok(StaleQueueCheck::Checked)
}

fn is_stale_queue(
    context: &RunFinalizationContext<'_>,
    recovery: &dyn ReflectionRecoveryPort,
    state: &ReservationState,
    pending_written_at: Option<i64>,
) -> bool {
    let now = (context.now_ms)();
    let Some(active) = &state.active else {
        return pending_written_at.is_some_and(|written| now - written > STALE_QUEUE_GRACE_MS)
            && !has_unfinished_run(&context.identity.paths.reflection);
    };
    let Some(lease_ended_at) = read_lease_end(context, active) else {
        return false;
    };
    if now - lease_ended_at <= STALE_QUEUE_GRACE_MS {
        return false;
    }
    let Some(pid) = active.launcher_pid else {
        return false;
    };
    launcher_is_local(recovery, active)
        && super::run_liveness::is_launcher_dead_with(
            pid,
            active.launcher_process_start.as_deref(),
            |pid| recovery.pid_liveness(pid),
            |pid| recovery.process_start(pid),
        )
}

/// The recovery port seen as the probe the shared ownership rule reads.
struct RecoveryHost<'a>(&'a dyn ReflectionRecoveryPort);

impl LauncherHostProbe for RecoveryHost<'_> {
    fn hostname(&self) -> String {
        self.0.hostname()
    }
    fn machine_id(&self) -> Option<String> {
        self.0.machine_id()
    }
}

/// The shared rule (memory-core `reflection/launcher_host.rs`, omo #11818, #11822): only a launcher on this
/// machine counts as local. A recorded machine hash decides alone (a renamed host is still local, the same
/// hostname on another machine is not, an unreadable local id is never local); a record without one falls
/// back to the exact hostname.
pub fn launcher_is_local(recovery: &dyn ReflectionRecoveryPort, active: &ReservedRun) -> bool {
    let Some(hostname) = active.launcher_hostname.as_deref() else {
        return false;
    };
    launcher_host_ownership(
        hostname,
        active.launcher_machine_id.as_deref(),
        &RecoveryHost(recovery),
    ) == LauncherHostOwnership::Local
}

const TERMINAL_SENTINELS: [&str; 3] = ["final.json", "abandoned.json", "quarantined.json"];

/// Whether any entry under `runs/` (other than a `.`-prefixed tombstone) lacks a terminal sentinel. A runs
/// directory that cannot be listed counts as unfinished, so the queue is kept (upstream fails the pass).
fn has_unfinished_run(reflection_dir: &Path) -> bool {
    let runs = reflection_dir.join("runs");
    let mut entries = match std::fs::read_dir(&runs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    entries.any(|entry| {
        let Ok(entry) = entry else {
            return true;
        };
        !entry.file_name().to_string_lossy().starts_with('.')
            && !TERMINAL_SENTINELS
                .iter()
                .any(|file| entry.path().join(file).exists())
    })
}

/// A lease never ends before the launch window after `reservedAt`: a ledger left by an older generation of the
/// same run id carries an earlier hard deadline that says nothing about this reservation. An unreadable ledger
/// proves no lease: the queue is kept and the pass quarantines the run as before.
fn read_lease_end(context: &RunFinalizationContext<'_>, active: &ReservedRun) -> Option<i64> {
    let reserved_at = memory_core::support::time::parse_rfc3339(active.reserved_at.as_deref()?)?;
    let floor = reserved_at + LAUNCH_WINDOW_MS;
    let ledger_path = context
        .identity
        .paths
        .reflection
        .join("runs")
        .join(&active.run_id)
        .join("ledger.json");
    if !ledger_path.exists() {
        return Some(floor);
    }
    let ledger = parse_reservation_run_ledger(read_run_json(&ledger_path).ok()?).ok()?;
    let hard_deadline_at = ledger.value()["hardDeadlineAt"].as_f64()?;
    Some(floor.max(hard_deadline_at as i64))
}

/// The JSON wire name of a trigger or origin (`"manual"`, `"step-count"`, ...).
fn wire_name<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "run_reconciliation_stale_queue_tests.rs"]
mod tests;
