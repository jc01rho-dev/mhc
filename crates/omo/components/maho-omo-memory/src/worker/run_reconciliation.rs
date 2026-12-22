use super::{
    reservation_run_ledger::{ReservationRunLedger, parse_reservation_run_ledger},
    run_artifacts::{RunOutcome, read_run_json, run_outcome_matches_ledger},
    run_finalization_types::{ReservationRunResult, RunFinalizationContext},
    run_liveness::RunProcessVerdict,
};
use std::{future::Future, path::Path, pin::Pin};
pub type ReconcileFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + 'a>>;
pub trait ReflectionRecoveryPort {
    fn hostname(&self) -> String;
    /// This machine's launcher machine hash (memory-core `launcher_host`), for the machine-aware ownership rule.
    fn machine_id(&self) -> Option<String> {
        memory_core::reflection::current_launcher_machine_id()
    }
    fn pid_liveness(&self, pid: u32) -> memory_core::locks::ProcessLiveness;
    fn process_start(&self, pid: u32) -> Option<String>;
    fn classify(&self, pid: Option<u64>, start: Option<Option<&str>>) -> RunProcessVerdict;
    /// Both waits take the observation signal; an aborted wait is NOT a timeout and resolves `Err`.
    fn wait_outcome<'a>(
        &'a self,
        path: &'a Path,
        deadline: f64,
        signal: Option<&'a maho_ext_api::AbortSignal>,
    ) -> ReconcileFuture<'a>;
    fn wait_until<'a>(
        &'a self,
        deadline: f64,
        signal: Option<&'a maho_ext_api::AbortSignal>,
    ) -> ReconcileFuture<'a>;
    fn signal_group(&self, pid: u64, signal: &str) -> Result<(), String>;
    fn fail(
        &self,
        dir: &Path,
        ledger: &ReservationRunLedger,
        timed_out: bool,
        recover_worktree_tip: bool,
    ) -> Result<Option<ReservationRunResult>, String>;
    fn abandon(
        &self,
        dir: &Path,
        ledger: &ReservationRunLedger,
    ) -> Result<Option<ReservationRunResult>, String>;
}
pub type RecoveryTerminalGate<'a> = dyn Fn(
        &Path,
        &str,
        &mut dyn FnMut() -> Result<Option<ReservationRunResult>, String>,
    ) -> Result<Option<ReservationRunResult>, String>
    + 'a;
pub struct NativeReflectionRecovery<'a> {
    pub context: &'a RunFinalizationContext<'a>,
    pub terminal_gate: &'a RecoveryTerminalGate<'a>,
}
impl ReflectionRecoveryPort for NativeReflectionRecovery<'_> {
    fn hostname(&self) -> String {
        memory_core::support::host::hostname()
    }
    fn pid_liveness(&self, pid: u32) -> memory_core::locks::ProcessLiveness {
        memory_core::locks::get_pid_liveness(pid)
    }
    fn process_start(&self, pid: u32) -> Option<String> {
        memory_core::locks::get_process_start_identity(pid)
    }
    fn classify(&self, pid: Option<u64>, start: Option<Option<&str>>) -> RunProcessVerdict {
        super::run_liveness::classify_run_process(
            pid.and_then(|pid| u32::try_from(pid).ok()),
            start,
        )
    }
    fn wait_outcome<'a>(
        &'a self,
        path: &'a Path,
        deadline: f64,
        signal: Option<&'a maho_ext_api::AbortSignal>,
    ) -> ReconcileFuture<'a> {
        Box::pin(async move {
            super::run_sentinel::wait_for_run_sentinel(
                path,
                deadline,
                || (self.context.now_ms)() as f64,
                signal,
            )
            .await;
            Ok(())
        })
    }
    fn wait_until<'a>(
        &'a self,
        deadline: f64,
        signal: Option<&'a maho_ext_api::AbortSignal>,
    ) -> ReconcileFuture<'a> {
        Box::pin(async move {
            super::run_liveness::wait_until_signal(
                deadline,
                || (self.context.now_ms)() as f64,
                signal,
            )
            .await
        })
    }
    fn signal_group(&self, pid: u64, signal: &str) -> Result<(), String> {
        super::supervisor_process_identity::signal_supervisor_process_group(
            u32::try_from(pid).map_err(|error| error.to_string())?,
            signal,
            &Default::default(),
        )
        .map_err(|error| error.to_string())
    }
    fn fail(
        &self,
        dir: &Path,
        ledger: &ReservationRunLedger,
        timed_out: bool,
        recover_worktree_tip: bool,
    ) -> Result<Option<ReservationRunResult>, String> {
        super::run_finalization::fail_reservation_run(
            self.context,
            dir,
            ledger,
            timed_out,
            None,
            recover_worktree_tip,
            |operation| (self.terminal_gate)(dir, ledger.run_id(), operation),
        )
    }
    fn abandon(
        &self,
        dir: &Path,
        ledger: &ReservationRunLedger,
    ) -> Result<Option<ReservationRunResult>, String> {
        super::run_finalization::abandon_reservation_run(
            self.context,
            dir,
            ledger,
            |pid, start| self.classify(pid, start),
            |operation| (self.terminal_gate)(dir, ledger.run_id(), operation),
        )
    }
}
fn matching(path: &Path, ledger: &ReservationRunLedger) -> Result<bool, String> {
    if !path.exists() {
        return Ok(false);
    }
    let outcome: RunOutcome = read_run_json(path).map_err(|error| error.to_string())?;
    let attempt = ledger.value()["attempt"]
        .as_u64()
        .map(|attempt| u32::try_from(attempt).map_err(|error| error.to_string()))
        .transpose()?;
    Ok(run_outcome_matches_ledger(attempt, &outcome))
}
pub async fn reconcile_run(
    context: &RunFinalizationContext<'_>,
    dir: &Path,
    ledger: ReservationRunLedger,
    recovery: &dyn ReflectionRecoveryPort,
) -> Result<Option<ReservationRunResult>, String> {
    reconcile_run_with_signal(context, dir, ledger, recovery, None).await
}
/// [`reconcile_run`] observable-abortable: the signal cancels observation only and never turns a live
/// run into a terminal outcome (it is checked before every terminal claim).
pub async fn reconcile_run_with_signal(
    context: &RunFinalizationContext<'_>,
    dir: &Path,
    ledger: ReservationRunLedger,
    recovery: &dyn ReflectionRecoveryPort,
    signal: Option<&maho_ext_api::AbortSignal>,
) -> Result<Option<ReservationRunResult>, String> {
    reconcile_run_observing(context, dir, ledger, recovery, signal, true).await
}
/// [`reconcile_run_with_signal`] with a choice for a run whose supervisor is still alive and whose deadline has not
/// passed. `wait_for_live` waits for its outcome (up to its deadline); without it the run is left to its supervisor
/// and owner and settled by a later pass, so a session that only sweeps at start is not held behind another
/// session's reflection or dream run, which can run for a quarter of an hour.
pub async fn reconcile_run_observing(
    context: &RunFinalizationContext<'_>,
    dir: &Path,
    ledger: ReservationRunLedger,
    recovery: &dyn ReflectionRecoveryPort,
    signal: Option<&maho_ext_api::AbortSignal>,
    wait_for_live: bool,
) -> Result<Option<ReservationRunResult>, String> {
    use super::run_liveness::throw_if_aborted;
    let outcome = dir.join("outcome.json");
    let is_matching = matching(&outcome, &ledger)?;
    throw_if_aborted(signal)?;
    if is_matching {
        return super::run_finalization::finalize_recorded_outcome(context, dir, &ledger);
    }
    let launching = |ledger: &ReservationRunLedger| {
        ledger.value()["launching"] == true
            && (context.now_ms)() as f64
                <= ledger.value()["hardDeadlineAt"]
                    .as_f64()
                    .unwrap_or(f64::NAN)
    };
    if launching(&ledger) {
        return Ok(None);
    }
    let classify = |ledger: &ReservationRunLedger, pid: &str, start: &str| {
        recovery.classify(
            ledger.value()[pid].as_u64(),
            ledger.value().get(start).map(serde_json::Value::as_str),
        )
    };
    let queued = |ledger: &ReservationRunLedger| ledger.value()["queued"] == true;
    let supervisor = classify(&ledger, "pid", "processStart");
    throw_if_aborted(signal)?;
    // A supervisor that is still waiting for machine admission is not late: its deadlines only start once admitted.
    if queued(&ledger)
        && matches!(
            supervisor,
            RunProcessVerdict::Alive | RunProcessVerdict::Unknown
        )
    {
        return Ok(None);
    }
    if !wait_for_live
        && matches!(
            supervisor,
            RunProcessVerdict::Alive | RunProcessVerdict::Unknown
        )
        && ledger.value()["deadlineAt"]
            .as_f64()
            .is_some_and(|deadline| (context.now_ms)() as f64 <= deadline)
    {
        return Ok(None);
    }
    let ledger = if matches!(
        supervisor,
        RunProcessVerdict::Alive | RunProcessVerdict::Unknown
    ) {
        recovery
            .wait_outcome(
                &outcome,
                ledger.value()["deadlineAt"]
                    .as_f64()
                    .ok_or("Missing deadlineAt")?,
                signal,
            )
            .await?;
        // The sentinel's abort result is also "timeout". It is NOT evidence the run timed out: leave
        // its artifacts and reservation intact for the next observer before any terminal claim.
        throw_if_aborted(signal)?;
        let refreshed = parse_reservation_run_ledger(
            read_run_json(&dir.join("ledger.json")).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        let refreshed_matching = matching(&outcome, &refreshed)?;
        throw_if_aborted(signal)?;
        if refreshed_matching {
            return super::run_finalization::finalize_recorded_outcome(context, dir, &refreshed);
        }
        if launching(&refreshed) {
            return Ok(None);
        }
        let fresh_supervisor = classify(&refreshed, "pid", "processStart");
        throw_if_aborted(signal)?;
        if queued(&refreshed)
            && matches!(
                fresh_supervisor,
                RunProcessVerdict::Alive | RunProcessVerdict::Unknown
            )
        {
            return Ok(None);
        }
        match fresh_supervisor {
            RunProcessVerdict::Unknown | RunProcessVerdict::Absent => {
                return recovery.abandon(dir, &refreshed);
            }
            RunProcessVerdict::Alive => return Ok(None),
            RunProcessVerdict::Dead => refreshed,
        }
    } else {
        ledger
    };
    let mut child = classify(&ledger, "childPid", "childProcessStart");
    throw_if_aborted(signal)?;
    match child {
        RunProcessVerdict::Unknown => return recovery.abandon(dir, &ledger),
        RunProcessVerdict::Dead | RunProcessVerdict::Absent => {
            return recovery.fail(dir, &ledger, false, true);
        }
        RunProcessVerdict::Alive => {}
    }
    recovery
        .wait_until(
            ledger.value()["hardDeadlineAt"]
                .as_f64()
                .ok_or("Missing hardDeadlineAt")?,
            signal,
        )
        .await?;
    throw_if_aborted(signal)?;
    child = classify(&ledger, "childPid", "childProcessStart");
    throw_if_aborted(signal)?;
    if child == RunProcessVerdict::Dead {
        return recovery.fail(dir, &ledger, false, true);
    }
    if child == RunProcessVerdict::Unknown {
        return recovery.abandon(dir, &ledger);
    }
    if let Some(pid) = ledger.value()["childPid"].as_u64() {
        recovery.signal_group(pid, "SIGTERM")?;
    }
    recovery
        .wait_until(
            ledger.value()["deadlineAt"]
                .as_f64()
                .ok_or("Missing deadlineAt")?,
            signal,
        )
        .await?;
    throw_if_aborted(signal)?;
    child = classify(&ledger, "childPid", "childProcessStart");
    throw_if_aborted(signal)?;
    if child == RunProcessVerdict::Unknown {
        return recovery.abandon(dir, &ledger);
    }
    if child == RunProcessVerdict::Alive
        && let Some(pid) = ledger.value()["childPid"].as_u64()
    {
        recovery.signal_group(pid, "SIGKILL")?;
        child = classify(&ledger, "childPid", "childProcessStart");
        throw_if_aborted(signal)?;
    }
    if child == RunProcessVerdict::Dead {
        recovery.fail(dir, &ledger, true, false)
    } else {
        Ok(None)
    }
}
pub async fn reconcile_reflection_runs(
    context: &RunFinalizationContext<'_>,
    recovery: &dyn ReflectionRecoveryPort,
) -> Result<Vec<(String, String)>, String> {
    reconcile_reflection_runs_with_logger(context, recovery, None).await
}
pub async fn reconcile_reflection_runs_with_logger(
    context: &RunFinalizationContext<'_>,
    recovery: &dyn ReflectionRecoveryPort,
    logger: Option<&(dyn super::run_reconciliation_sweep::ReflectionSweepLogger + Sync)>,
) -> Result<Vec<(String, String)>, String> {
    reconcile_reflection_runs_with_options(context, recovery, logger, false).await
}
pub async fn reconcile_reflection_runs_with_options(
    context: &RunFinalizationContext<'_>,
    recovery: &dyn ReflectionRecoveryPort,
    logger: Option<&(dyn super::run_reconciliation_sweep::ReflectionSweepLogger + Sync)>,
    defer_on_scheduler_contention: bool,
) -> Result<Vec<(String, String)>, String> {
    reconcile_reflection_runs_with_signal(
        context,
        recovery,
        logger,
        defer_on_scheduler_contention,
        None,
    )
    .await
}
/// Reconciliation whose observation `signal` cancels waiting only; it never settles a live run.
pub async fn reconcile_reflection_runs_with_signal(
    context: &RunFinalizationContext<'_>,
    recovery: &dyn ReflectionRecoveryPort,
    logger: Option<&(dyn super::run_reconciliation_sweep::ReflectionSweepLogger + Sync)>,
    defer_on_scheduler_contention: bool,
    signal: Option<&maho_ext_api::AbortSignal>,
) -> Result<Vec<(String, String)>, String> {
    reconcile_reflection_runs_observed(
        context,
        recovery,
        logger,
        defer_on_scheduler_contention,
        signal,
        None,
    )
    .await
}

/// What a completed pass left behind (upstream `onPassComplete` state).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReconcilePassState {
    /// Run directories the pass could not mark reconciled.
    pub unsettled_runs: usize,
}

/// Marks a terminal run directory whose receipt is backfilled and which holds no temporary, so later
/// passes skip it. A terminal run never changes again; re-reading every one of them on every pass made
/// a pass grow with every run the identity ever kept (omo #12355). The marker records each state file's
/// publication fingerprint and is honoured only while every one is unchanged. Modification times alone
/// cannot order a publication: an atomic rewrite renames a temporary that keeps the mtime it was written
/// with, so a generation written before the marker and renamed after it still looks older. The rename
/// publishes a new inode and moves its change time, which the fingerprint sees.
const RUN_RECONCILED_MARKER: &str = "reconciled.json";
const RUN_STATE_FILES: [&str; 4] = [
    "ledger.json",
    "final.json",
    "abandoned.json",
    "quarantined.json",
];

/// [`reconcile_reflection_runs_with_signal`] that reports a completed pass to `on_pass_complete`. A pass
/// deferred on scheduler contention, aborted or failed never reports.
pub async fn reconcile_reflection_runs_observed(
    context: &RunFinalizationContext<'_>,
    recovery: &dyn ReflectionRecoveryPort,
    logger: Option<&(dyn super::run_reconciliation_sweep::ReflectionSweepLogger + Sync)>,
    defer_on_scheduler_contention: bool,
    signal: Option<&maho_ext_api::AbortSignal>,
    on_pass_complete: Option<&dyn Fn(ReconcilePassState)>,
) -> Result<Vec<(String, String)>, String> {
    use super::run_liveness::throw_if_aborted;
    throw_if_aborted(signal)?;
    let mut results = vec![];
    if defer_on_scheduler_contention {
        match context.reservation.read_state_with_wait(Some(0)) {
            Ok(_) => {}
            Err(memory_core::reflection::ReservationError::Contention(_)) => return Ok(results),
            Err(error) => return Err(error.to_string()),
        }
    }
    if super::run_reconciliation_stale_queue::set_aside_stale_queue(
        context,
        recovery,
        defer_on_scheduler_contention,
    )? == super::run_reconciliation_stale_queue::StaleQueueCheck::Deferred
    {
        return Ok(results);
    }
    throw_if_aborted(signal)?;
    let prelaunch = reconcile_prelaunch_with_signal(context, recovery, signal)?;
    throw_if_aborted(signal)?;
    if let Some(result) = prelaunch {
        results.push(result);
    }
    let dir = context.identity.paths.reflection.join("runs");
    let completions = context.identity.paths.reflection.join("completions");
    let liveness = |pid: u32| recovery.pid_liveness(pid);
    super::run_temporaries::sweep_stranded_run_temporaries(
        &completions,
        (context.now_ms)() as f64,
        &liveness,
    )?;
    let mut paths = vec![];
    match std::fs::read_dir(&dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|error| error.to_string())?;
                if entry
                    .file_type()
                    .map_err(|error| error.to_string())?
                    .is_dir()
                    && !entry.file_name().to_string_lossy().starts_with('.')
                {
                    paths.push(entry.path());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    paths.sort();
    let mut reserved: Option<memory_core::reflection::ReservationState> = None;
    let mut unsettled_runs = 0;
    for path in paths {
        throw_if_aborted(signal)?;
        if is_reconciled_run(&path)? {
            continue;
        }
        let kept_temporaries = super::run_temporaries::sweep_stranded_run_temporaries(
            &path,
            (context.now_ms)() as f64,
            &liveness,
        )?;
        throw_if_aborted(signal)?;
        if path.join("final.json").exists()
            || path.join("abandoned.json").exists()
            || path.join("quarantined.json").exists()
        {
            // Fingerprinted before the backfill reads the run, so the marker certifies only what it read.
            let state = state_fingerprints(&path)?;
            let backfilled = super::run_receipt_backfill::backfill_run_receipt_sync(
                &context.identity.paths.runtime,
                &path,
                context.receipts,
                context
                    .warn
                    .map(|warn| warn as &dyn Fn(&str, &std::collections::BTreeMap<String, String>)),
            );
            let settled = backfilled && kept_temporaries == 0 && mark_reconciled(&path, &state)?;
            if !settled {
                unsettled_runs += 1;
            }
            continue;
        }
        unsettled_runs += 1;
        let ledger = if path.join("ledger.json").exists() {
            read_ledger_or_none(&path)
        } else {
            None
        };
        throw_if_aborted(signal)?;
        let Some(ledger) = ledger else {
            // No ledger, or one that cannot be read: the active run is prelaunch's, any other run
            // that is provably dead gets its terminal sentinel here so it stops counting as live
            // (omo #11920, #11976).
            if reserved.is_none() {
                reserved = Some(
                    context
                        .reservation
                        .read_state_with_wait(defer_on_scheduler_contention.then_some(0))
                        .map_err(|error| error.to_string())?,
                );
            }
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let held = reserved.as_ref().is_some_and(|state| {
                [state.active.as_ref(), state.pending.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|run| run.run_id == name)
            });
            if !held && let Some(result) = settle_stranded_run(context, recovery, &path, &name)? {
                results.push(result);
            }
            continue;
        };
        if let Some(result) = reconcile_run_observing(
            context,
            &path,
            ledger,
            recovery,
            signal,
            !defer_on_scheduler_contention,
        )
        .await?
        {
            results.push((result.run_id, result.outcome));
        }
    }
    throw_if_aborted(signal)?;
    super::run_reconciliation_sweep::sweep_reflection_run_orphans(
        &super::run_reconciliation_sweep::ReflectionOrphanSweepContext {
            identity: context.identity,
            reservation: context.reservation,
            now_ms: (context.now_ms)() as f64,
            logger: logger.map(|logger| {
                logger as &dyn super::run_reconciliation_sweep::ReflectionSweepLogger
            }),
            defer_on_scheduler_contention,
            signal,
        },
    )?;
    if let Some(on_pass_complete) = on_pass_complete {
        on_pass_complete(ReconcilePassState { unsettled_runs });
    }
    Ok(results)
}
/// Publishes the reconciled marker for the generation the pass read (`state`, fingerprinted before the
/// read), and only while the run still holds it: the marker is removed when a fingerprint moved by the
/// time it is written. A publication after that changes a fingerprint, so a later pass rereads the run.
fn mark_reconciled(run_dir: &Path, state: &StateFingerprints) -> Result<bool, String> {
    let run_id = run_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let marker = run_dir.join(RUN_RECONCILED_MARKER);
    super::run_artifacts::write_run_json_atomic(
        &marker,
        &serde_json::json!({ "version": 2, "runId": run_id, "state": state }),
        0o600,
    )
    .map_err(|error| error.to_string())?;
    if state_fingerprints(run_dir)? == *state {
        return Ok(true);
    }
    match std::fs::remove_file(&marker) {
        Ok(()) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}
fn is_reconciled_run(run_dir: &Path) -> Result<bool, String> {
    let marker = run_dir.join(RUN_RECONCILED_MARKER);
    if !marker.exists() {
        return Ok(false);
    }
    let Ok(recorded) = read_run_json::<serde_json::Value>(&marker) else {
        return Ok(false);
    };
    // A marker without fingerprints (version 1) is reread once and replaced by the pass that settles the run.
    let Some(recorded) = recorded.get("state").and_then(serde_json::Value::as_object) else {
        return Ok(false);
    };
    let current = state_fingerprints(run_dir)?;
    Ok(RUN_STATE_FILES.iter().all(|file| {
        recorded.get(*file).and_then(serde_json::Value::as_str)
            == current.get(*file).and_then(Option::as_deref)
    }))
}
/// Each state file's publication fingerprint, `None` when it is absent.
type StateFingerprints = std::collections::BTreeMap<String, Option<String>>;
fn state_fingerprints(run_dir: &Path) -> Result<StateFingerprints, String> {
    let mut fingerprints = StateFingerprints::new();
    for file in RUN_STATE_FILES {
        let fingerprint = match std::fs::metadata(run_dir.join(file)) {
            Ok(metadata) => Some(file_fingerprint(&metadata)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.to_string()),
        };
        fingerprints.insert(file.to_owned(), fingerprint);
    }
    Ok(fingerprints)
}
/// inode, size, and nanosecond modification and change times.
#[cfg(unix)]
fn file_fingerprint(metadata: &std::fs::Metadata) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    let nanos = |seconds: i64, nanoseconds: i64| {
        i128::from(seconds) * 1_000_000_000 + i128::from(nanoseconds)
    };
    Ok(format!(
        "{}:{}:{}:{}",
        metadata.ino(),
        metadata.size(),
        nanos(metadata.mtime(), metadata.mtime_nsec()),
        nanos(metadata.ctime(), metadata.ctime_nsec()),
    ))
}
/// Size and nanosecond modification and creation times: std exposes no stable inode or change time
/// here, so a rename that keeps both times is not seen.
#[cfg(not(unix))]
fn file_fingerprint(metadata: &std::fs::Metadata) -> Result<String, String> {
    let nanos = |time: std::io::Result<std::time::SystemTime>| {
        time.ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_nanos())
    };
    Ok(format!(
        "{}:{}:{}",
        metadata.len(),
        nanos(metadata.modified()),
        nanos(metadata.created()),
    ))
}
fn read_ledger_or_none(run_dir: &Path) -> Option<ReservationRunLedger> {
    parse_reservation_run_ledger(read_run_json(&run_dir.join("ledger.json")).ok()?).ok()
}

/// Runs `task` with the reaper's probe wired to this pass's recovery port and clock.
fn with_recovery_probe<R>(
    context: &RunFinalizationContext<'_>,
    recovery: &dyn ReflectionRecoveryPort,
    task: impl FnOnce(&memory_core::reflection::StaleLockProbe<'_>) -> R,
) -> R {
    let host = || recovery.hostname();
    let liveness = |pid: u32| recovery.pid_liveness(pid);
    let start = |pid: u32| recovery.process_start(pid);
    let clock = || (context.now_ms)() as f64;
    let probe = memory_core::reflection::StaleLockProbe {
        base: memory_core::reflection::stale_holder_proof::ReflectionLockProbe {
            read_text: None,
            hostname: Some(&host),
            machine_id: None,
            pid_liveness: Some(&liveness),
            process_start: Some(&start),
        },
        now: Some(&clock),
        list_directory: None,
        modified_at: None,
    };
    task(&probe)
}

/// A run dir outside the reservation that never got a usable ledger: once provably dead it gets its
/// terminal sentinel (`memory_core::reflection::quarantine_stranded_run`, the writer the CLI reaper
/// shares). A run with a valid ledger never reaches here: `reconcile_run` settles it with
/// worktree-tip recovery.
fn settle_stranded_run(
    context: &RunFinalizationContext<'_>,
    recovery: &dyn ReflectionRecoveryPort,
    run_dir: &Path,
    run_id: &str,
) -> Result<Option<(String, String)>, String> {
    use memory_core::reflection::{
        QuarantineStrandedRunOptions, StrandedRunAction, StrandedRunDecision, decide_stranded_run,
        quarantine_stranded_run,
    };
    let decision = with_recovery_probe(context, recovery, |probe| {
        decide_stranded_run(run_dir, probe)
    });
    let StrandedRunDecision::Reap { action, .. } = decision else {
        return Ok(None);
    };
    if action == StrandedRunAction::ProcessesDead {
        return Ok(None);
    }
    let clock = || (context.now_ms)() as f64;
    let append = |runtime_dir: &Path,
                  input: &memory_core::receipts::MemoryReceiptInput|
     -> Result<(), String> {
        crate::receipts_port::emit_memory_receipt(
            runtime_dir,
            input,
            context.receipts,
            context
                .warn
                .map(|warn| warn as &dyn Fn(&str, &std::collections::BTreeMap<String, String>)),
        );
        Ok(())
    };
    let settled = quarantine_stranded_run(&QuarantineStrandedRunOptions {
        runtime_dir: &context.identity.paths.runtime,
        run_dir,
        run_id,
        action,
        now: Some(&clock),
        append_receipt: Some(&append),
    })?;
    Ok(settled.then(|| (run_id.to_owned(), "failed".to_owned())))
}

/// Runs `task` under the run's finalize lock without waiting; `None` means another process holds it.
fn with_run_finalize_lock<T>(
    locks_dir: &Path,
    run_id: &str,
    task: impl FnOnce() -> Result<T, String>,
) -> Result<Option<T>, String> {
    use memory_core::locks::{
        AcquireLockError, AcquireLockOptions, CreateLockRecordOptions, WithLockError,
        create_lock_record, run_finalization_lock_path, with_lock,
    };
    let path = run_finalization_lock_path(locks_dir, run_id).map_err(|error| error.to_string())?;
    let record = create_lock_record(
        "reflection-finalize",
        CreateLockRecordOptions {
            run_id: Some(run_id.to_owned()),
        },
    )
    .map_err(|error| error.to_string())?;
    let no_wait = AcquireLockOptions {
        wait_timeout_ms: Some(0),
        ..Default::default()
    };
    match with_lock(&path, &record, &no_wait, task) {
        Ok(value) => Ok(Some(value)),
        Err(WithLockError::Acquire(AcquireLockError::Contention(_))) => Ok(None),
        Err(WithLockError::Acquire(error)) => Err(error.to_string()),
        Err(WithLockError::User(message)) => Err(message),
    }
}

/// An earlier settle wrote this generation's sentinel and stopped before releasing (omo #12517,
/// DESIGN.r3 c.14): only the release is missing. It runs under the run's finalize lock, re-checked
/// there, so a settler still holding the lock finishes first.
fn release_settled_under_dead_launcher(
    context: &RunFinalizationContext<'_>,
    recovery: &dyn ReflectionRecoveryPort,
    active: &memory_core::reflection::ReservedRun,
) -> Result<Option<(String, String)>, String> {
    use memory_core::reflection::{
        CompleteOptions, ReflectionOutcome, is_settled_under_dead_launcher,
    };
    let reflection_dir = &context.identity.paths.reflection;
    let settled = |probe: &memory_core::reflection::StaleLockProbe<'_>| {
        is_settled_under_dead_launcher(reflection_dir, probe)
    };
    if !with_recovery_probe(context, recovery, settled) {
        return Ok(None);
    }
    let released = with_run_finalize_lock(&context.identity.paths.locks, &active.run_id, || {
        if !with_recovery_probe(context, recovery, settled) {
            return Ok(false);
        }
        context.reservation.complete_with_options(
            &active.run_id,
            ReflectionOutcome::Failed,
            CompleteOptions {
                promote_pending: false,
            },
        )?;
        Ok(true)
    })?;
    Ok((released == Some(true)).then(|| (active.run_id.clone(), "failed".to_owned())))
}

pub fn reconcile_prelaunch(
    context: &RunFinalizationContext<'_>,
    recovery: &dyn ReflectionRecoveryPort,
) -> Result<Option<(String, String)>, String> {
    reconcile_prelaunch_with_signal(context, recovery, None)
}
pub fn reconcile_prelaunch_with_signal(
    context: &RunFinalizationContext<'_>,
    recovery: &dyn ReflectionRecoveryPort,
    signal: Option<&maho_ext_api::AbortSignal>,
) -> Result<Option<(String, String)>, String> {
    use super::run_liveness::throw_if_aborted;
    throw_if_aborted(signal)?;
    let active = context.reservation.read_state()?.active;
    throw_if_aborted(signal)?;
    let Some(active) = active else {
        // A lone pending.json is what a release without promotion leaves (omo #12517, DESIGN.r2
        // 4.1b): this session promotes it, under its own pid.
        let promoted = context.reservation.promote_pending(None)?;
        throw_if_aborted(signal)?;
        if let (Some(promoted), Some(launch)) = (promoted, context.launch) {
            launch(&promoted);
        }
        return Ok(None);
    };
    if let Some(released) = release_settled_under_dead_launcher(context, recovery, &active)? {
        return Ok(Some(released));
    }
    let (Some(reserved), Some(pid), Some(host)) = (
        &active.reserved_at,
        active.launcher_pid,
        &active.launcher_hostname,
    ) else {
        return Ok(None);
    };
    let dir = context
        .identity
        .paths
        .reflection
        .join("runs")
        .join(&active.run_id);
    if dir.join("ledger.json").exists() {
        return Ok(None);
    }
    let prelaunch = dir.join("prelaunch.json");
    if dir.exists() && !prelaunch.exists() {
        return Ok(None);
    }
    let within_grace = memory_core::support::time::parse_rfc3339(reserved)
        .is_some_and(|reserved| (context.now_ms)() - reserved <= 60000);
    // `same_machine` accepts the legacy `unknown` sentinel so reservations written by older builds
    // (which never resolved a real host name) stay reclaimable instead of pinning the slot forever.
    if within_grace || !memory_core::support::host::same_machine_for(host, &recovery.hostname()) {
        return Ok(None);
    }
    // A reservation with no run directory never reached the supervisor, so its recorded launcher pid
    // proves nothing: a shutdown dream reserves first and only then tries to launch, and a launcher
    // that stays alive (or whose pid is reused) would hold the single active slot forever. Age is the
    // only proof available here, and the grace window above already protects a launch still starting.
    let never_launched = !dir.exists();
    let dead = never_launched
        || super::run_liveness::is_launcher_dead_with(
            pid,
            active.launcher_process_start.as_deref(),
            |pid| recovery.pid_liveness(pid),
            |pid| recovery.process_start(pid),
        );
    if !dead {
        return Ok(None);
    }
    if prelaunch.exists() {
        let value = super::run_artifacts::parse_run_prelaunch_artifact(
            read_run_json(&prelaunch).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        throw_if_aborted(signal)?;
        if value.run_id != active.run_id {
            return Err("Reflection prelaunch run id does not match reservation".into());
        }
        let repo = memory_core::git::GitMemoryRepo::open(
            &context.identity.paths.repo,
            &context.identity.id,
        )
        .map_err(|error| error.to_string())?;
        let exec = memory_core::git::exec::create_git_exec(Default::default());
        let cleanup = memory_core::reflection::discard_reflection_worktree(
            &repo,
            Path::new(&value.worktree_dir),
            &value.worktree_branch,
            exec.as_ref(),
        );
        if !cleanup.worktree_removed || !cleanup.branch_removed {
            return Ok(None);
        }
        std::fs::remove_dir_all(&dir).map_err(|error| error.to_string())?;
    }
    throw_if_aborted(signal)?;
    let transition = context.reservation.complete_with_options(
        &active.run_id,
        memory_core::reflection::ReflectionOutcome::Failed,
        memory_core::reflection::CompleteOptions {
            promote_pending: false,
        },
    )?;
    debug_assert!(
        transition.launch.is_none(),
        "a reclaim must never launch a fresh run"
    );
    Ok(Some((active.run_id, "failed".into())))
}

#[cfg(test)]
mod tests {
    use super::*;
    struct ContendedReservation;
    impl super::super::runner_types::ReflectionReservationPort for ContendedReservation {
        fn read_state(&self) -> Result<memory_core::reflection::ReservationState, String> {
            self.read_state_with_wait(None)
                .map_err(|error| error.to_string())
        }
        fn read_state_with_wait(
            &self,
            _: Option<u64>,
        ) -> Result<
            memory_core::reflection::ReservationState,
            memory_core::reflection::ReservationError,
        > {
            Err(memory_core::reflection::ReservationError::Contention(
                Box::new(memory_core::locks::LockContentionError::new(
                    std::path::PathBuf::from("/locks/reflection-scheduler.lock"),
                    None,
                )),
            ))
        }
        fn complete(
            &self,
            _: &str,
            _: memory_core::reflection::ReflectionOutcome,
        ) -> Result<memory_core::reflection::CompletionResult, String> {
            panic!("no reservation completion")
        }
    }
    #[tokio::test]
    async fn a_held_scheduler_lock_fails_a_non_deferred_pass() {
        let root = tempfile::tempdir().unwrap();
        let identity = memory_core::identity::resolve::MemoryIdentity {
            id: "agent".into(),
            safe_slug: "agent".into(),
            paths: memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
        };
        let receipts = crate::receipts_port::DefaultReceiptsPort;
        let warn = |_: &str, _: &std::collections::BTreeMap<String, String>| {};
        let context = RunFinalizationContext {
            identity: &identity,
            reservation: &ContendedReservation,
            launch: None,
            now_ms: &|| 0,
            receipts: Some(&receipts),
            warn: Some(&warn),
        };
        let recovery = Recovery {
            verdicts: Default::default(),
            calls: Default::default(),
        };
        let error = reconcile_reflection_runs_with_options(&context, &recovery, None, false)
            .await
            .unwrap_err();
        assert_eq!(error, "Lock is held: /locks/reflection-scheduler.lock");
    }
    #[tokio::test]
    async fn a_missing_runs_directory_still_ends_the_pass_with_the_orphan_sweep() {
        let root = tempfile::tempdir().unwrap();
        let identity = memory_core::identity::resolve::MemoryIdentity {
            id: "agent".into(),
            safe_slug: "agent".into(),
            paths: memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
        };
        std::fs::create_dir_all(&identity.paths.worktrees).unwrap();
        let repo = memory_core::git::GitMemoryRepo::open(&identity.paths.repo, "agent").unwrap();
        repo.init(Some(memory_core::git::InitializeGitRepoOptions::default()))
            .unwrap();
        let exec = repo.exec();
        let orphan = memory_core::reflection::create_reflection_worktree(
            &repo,
            "run-gone",
            &identity.paths.worktrees,
            exec.as_ref(),
            None,
        )
        .unwrap();
        let receipts = crate::receipts_port::DefaultReceiptsPort;
        let warn = |_: &str, _: &std::collections::BTreeMap<String, String>| {};
        let context = RunFinalizationContext {
            identity: &identity,
            reservation: &Reservation,
            launch: None,
            now_ms: &|| 4_000_000_000_000,
            receipts: Some(&receipts),
            warn: Some(&warn),
        };
        let recovery = Recovery {
            verdicts: Default::default(),
            calls: Default::default(),
        };
        assert_eq!(
            reconcile_reflection_runs(&context, &recovery).await,
            Ok(vec![])
        );
        assert!(!orphan.dir.exists());
        let gone = exec
            .run_in(
                &repo.dir,
                &[
                    "show-ref",
                    "--verify",
                    &format!("refs/heads/{}", orphan.branch),
                ],
            )
            .unwrap();
        assert_ne!(gone.code, 0);
    }
    #[tokio::test]
    async fn a_held_scheduler_lock_defers_the_bind_time_pass_without_sweeping() {
        use memory_core::journal::store::{TranscriptJournal, TranscriptJournalOptions};
        let root = tempfile::tempdir().unwrap();
        let identity = memory_core::identity::resolve::MemoryIdentity {
            id: "agent".into(),
            safe_slug: "agent".into(),
            paths: memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
        };
        std::fs::create_dir_all(&identity.paths.worktrees).unwrap();
        std::fs::create_dir_all(&identity.paths.locks).unwrap();
        let repo = memory_core::git::GitMemoryRepo::open(&identity.paths.repo, "agent").unwrap();
        repo.init(Some(memory_core::git::InitializeGitRepoOptions::default()))
            .unwrap();
        let exec = repo.exec();
        let orphan = memory_core::reflection::create_reflection_worktree(
            &repo,
            "run-gone",
            &identity.paths.worktrees,
            exec.as_ref(),
            None,
        )
        .unwrap();
        let transcripts = identity.paths.transcripts.clone();
        let store = memory_core::reflection::ReflectionReservationStore::new(
            memory_core::reflection::ReflectionReservationStoreOptions {
                identity: memory_core::identity::resolve::MemoryIdentity {
                    id: "agent".into(),
                    safe_slug: "agent".into(),
                    paths: identity.paths.clone(),
                },
                config: Default::default(),
                get_journal: std::sync::Arc::new(move |conversation| {
                    Ok(TranscriptJournal::new(TranscriptJournalOptions::new(
                        transcripts.join(conversation),
                    )))
                }),
                create_run_id: None,
                now_iso: None,
                launcher_identity: None,
            },
        );
        let held =
            memory_core::locks::create_lock_record("reflection-scheduler", Default::default())
                .unwrap();
        let lock_path = memory_core::locks::reflection_scheduler_lock_path(&identity.paths.locks);
        memory_core::locks::acquire_lock(
            &lock_path,
            &held,
            &memory_core::locks::AcquireLockOptions::default(),
        )
        .unwrap();
        let receipts = crate::receipts_port::DefaultReceiptsPort;
        let warn = |_: &str, _: &std::collections::BTreeMap<String, String>| {};
        let context = RunFinalizationContext {
            identity: &identity,
            reservation: &store,
            launch: None,
            now_ms: &|| 4_000_000_000_000,
            receipts: Some(&receipts),
            warn: Some(&warn),
        };
        let recovery = Recovery {
            verdicts: Default::default(),
            calls: Default::default(),
        };
        let result = reconcile_reflection_runs_with_options(&context, &recovery, None, true).await;
        memory_core::locks::release_lock(&lock_path, &held).unwrap();
        assert_eq!(result, Ok(vec![]));
        assert!(orphan.dir.exists());
        let cleanup = memory_core::reflection::discard_reflection_worktree(
            &repo,
            &orphan.dir,
            &orphan.branch,
            exec.as_ref(),
        );
        assert!(cleanup.worktree_removed && cleanup.branch_removed);
    }
    struct Reservation;
    impl super::super::runner_types::ReflectionReservationPort for Reservation {
        fn read_state(&self) -> Result<memory_core::reflection::ReservationState, String> {
            Ok(Default::default())
        }
        fn complete(
            &self,
            _: &str,
            _: memory_core::reflection::ReflectionOutcome,
        ) -> Result<memory_core::reflection::CompletionResult, String> {
            panic!("no reservation completion")
        }
    }
    struct Recovery {
        verdicts: std::cell::RefCell<std::collections::VecDeque<RunProcessVerdict>>,
        calls: std::cell::RefCell<Vec<String>>,
    }
    impl ReflectionRecoveryPort for Recovery {
        fn hostname(&self) -> String {
            "host".into()
        }
        fn pid_liveness(&self, _: u32) -> memory_core::locks::ProcessLiveness {
            panic!("no active prelaunch")
        }
        fn process_start(&self, _: u32) -> Option<String> {
            panic!("no active prelaunch")
        }
        fn classify(&self, _: Option<u64>, _: Option<Option<&str>>) -> RunProcessVerdict {
            self.verdicts
                .borrow_mut()
                .pop_front()
                .expect("scripted liveness")
        }
        fn wait_outcome<'a>(
            &'a self,
            _: &'a Path,
            deadline: f64,
            _: Option<&'a maho_ext_api::AbortSignal>,
        ) -> ReconcileFuture<'a> {
            self.calls.borrow_mut().push(format!("outcome:{deadline}"));
            Box::pin(async { Ok(()) })
        }
        fn wait_until<'a>(
            &'a self,
            deadline: f64,
            _: Option<&'a maho_ext_api::AbortSignal>,
        ) -> ReconcileFuture<'a> {
            self.calls.borrow_mut().push(format!("wait:{deadline}"));
            Box::pin(async { Ok(()) })
        }
        fn signal_group(&self, pid: u64, signal: &str) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push(format!("signal:{pid}:{signal}"));
            Ok(())
        }
        fn fail(
            &self,
            _: &Path,
            _: &ReservationRunLedger,
            timed_out: bool,
            _: bool,
        ) -> Result<Option<ReservationRunResult>, String> {
            self.calls.borrow_mut().push(format!("fail:{timed_out}"));
            Ok(None)
        }
        fn abandon(
            &self,
            _: &Path,
            _: &ReservationRunLedger,
        ) -> Result<Option<ReservationRunResult>, String> {
            self.calls.borrow_mut().push("abandon".into());
            Ok(None)
        }
    }
    fn ledger(root: &Path) -> ReservationRunLedger {
        let value = serde_json::json!({"version":1,"runId":"run","kind":"reflection","trigger":"manual","startedAt":"now","hardDeadlineAt":100,"terminationGraceMs":5,"deadlineAt":105,"mergePolicy":"auto","worktreeDir":"missing","worktreeBranch":"memory/run","baseSha":"sha","gitFilePath":"missing/.git","gitFileSnapshot":"gitdir: missing","commonConfigPath":"config","commonConfigSnapshot":null,"pid":42,"processStart":"supervisor","childPid":43,"childProcessStart":"child"});
        super::super::run_artifacts::write_run_json_atomic(
            &root.join("ledger.json"),
            &value,
            0o600,
        )
        .unwrap();
        parse_reservation_run_ledger(value).unwrap()
    }
    #[tokio::test]
    async fn dead_supervisor_live_child_receives_ordered_deadlines_and_signals() {
        let root = tempfile::tempdir().unwrap();
        let identity = memory_core::identity::resolve::MemoryIdentity {
            id: "agent".into(),
            safe_slug: "agent".into(),
            paths: memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
        };
        let receipts = crate::receipts_port::DefaultReceiptsPort;
        let warn = |_: &str, _: &std::collections::BTreeMap<String, String>| {};
        let context = RunFinalizationContext {
            identity: &identity,
            reservation: &Reservation,
            launch: None,
            now_ms: &|| 0,
            receipts: Some(&receipts),
            warn: Some(&warn),
        };
        let recovery = Recovery {
            verdicts: std::cell::RefCell::new(
                [
                    RunProcessVerdict::Dead,
                    RunProcessVerdict::Alive,
                    RunProcessVerdict::Alive,
                    RunProcessVerdict::Alive,
                    RunProcessVerdict::Dead,
                ]
                .into(),
            ),
            calls: Default::default(),
        };
        reconcile_run(&context, root.path(), ledger(root.path()), &recovery)
            .await
            .unwrap();
        assert_eq!(
            *recovery.calls.borrow(),
            [
                "wait:100",
                "signal:43:SIGTERM",
                "wait:105",
                "signal:43:SIGKILL",
                "fail:true"
            ]
        );
    }
    #[tokio::test]
    async fn unknown_supervisor_waits_then_abandons_without_signaling() {
        let root = tempfile::tempdir().unwrap();
        let identity = memory_core::identity::resolve::MemoryIdentity {
            id: "agent".into(),
            safe_slug: "agent".into(),
            paths: memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
        };
        let receipts = crate::receipts_port::DefaultReceiptsPort;
        let warn = |_: &str, _: &std::collections::BTreeMap<String, String>| {};
        let context = RunFinalizationContext {
            identity: &identity,
            reservation: &Reservation,
            launch: None,
            now_ms: &|| 0,
            receipts: Some(&receipts),
            warn: Some(&warn),
        };
        let recovery = Recovery {
            verdicts: std::cell::RefCell::new(
                [RunProcessVerdict::Unknown, RunProcessVerdict::Unknown].into(),
            ),
            calls: Default::default(),
        };
        reconcile_run(&context, root.path(), ledger(root.path()), &recovery)
            .await
            .unwrap();
        assert_eq!(*recovery.calls.borrow(), ["outcome:105", "abandon"]);
    }
    fn queued_ledger(root: &Path, process_start: Option<&str>) -> ReservationRunLedger {
        let value = serde_json::json!({"version":1,"runId":"run","kind":"reflection","trigger":"manual","startedAt":"now","hardDeadlineAt":100,"terminationGraceMs":5,"deadlineAt":105,"mergePolicy":"auto","worktreeDir":"missing","worktreeBranch":"memory/run","baseSha":"sha","gitFilePath":"missing/.git","gitFileSnapshot":"gitdir: missing","commonConfigPath":"config","commonConfigSnapshot":null,"queued":true,"launching":false,"pid":42,"processStart":process_start,"childPid":43,"childProcessStart":"child"});
        super::super::run_artifacts::write_run_json_atomic(
            &root.join("ledger.json"),
            &value,
            0o600,
        )
        .unwrap();
        parse_reservation_run_ledger(value).unwrap()
    }
    // A session that only sweeps at start must not be held behind another session's live reflection or dream run
    // (2026-11-11: new sessions on a box sat 12 minutes at the memory step until the previous run's deadline).
    fn live_context<'a>(
        identity: &'a memory_core::identity::resolve::MemoryIdentity,
        receipts: &'a crate::receipts_port::DefaultReceiptsPort,
        warn: &'a (dyn Fn(&str, &std::collections::BTreeMap<String, String>) + Send + Sync),
        now_ms: &'a dyn Fn() -> i64,
    ) -> RunFinalizationContext<'a> {
        RunFinalizationContext {
            identity,
            reservation: &Reservation,
            launch: None,
            now_ms,
            receipts: Some(receipts),
            warn: Some(warn),
        }
    }
    #[tokio::test]
    async fn a_sweep_that_does_not_wait_leaves_a_live_run_before_its_deadline() {
        let root = tempfile::tempdir().unwrap();
        let identity = memory_core::identity::resolve::MemoryIdentity {
            id: "agent".into(),
            safe_slug: "agent".into(),
            paths: memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
        };
        let receipts = crate::receipts_port::DefaultReceiptsPort;
        let warn = |_: &str, _: &std::collections::BTreeMap<String, String>| {};
        let now = || 50;
        let context = live_context(&identity, &receipts, &warn, &now);
        for verdict in [RunProcessVerdict::Alive, RunProcessVerdict::Unknown] {
            let recovery = Recovery {
                verdicts: std::cell::RefCell::new([verdict].into()),
                calls: Default::default(),
            };
            let result = reconcile_run_observing(
                &context,
                root.path(),
                ledger(root.path()),
                &recovery,
                None,
                false,
            )
            .await
            .unwrap();
            assert!(result.is_none());
            assert!(
                recovery.calls.borrow().is_empty(),
                "no wait, signal or terminal claim"
            );
        }
    }
    #[tokio::test]
    async fn a_sweep_that_does_not_wait_still_settles_a_run_past_its_deadline() {
        let root = tempfile::tempdir().unwrap();
        let identity = memory_core::identity::resolve::MemoryIdentity {
            id: "agent".into(),
            safe_slug: "agent".into(),
            paths: memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
        };
        let receipts = crate::receipts_port::DefaultReceiptsPort;
        let warn = |_: &str, _: &std::collections::BTreeMap<String, String>| {};
        let now = || 200;
        let context = live_context(&identity, &receipts, &warn, &now);
        let recovery = Recovery {
            verdicts: std::cell::RefCell::new(
                [RunProcessVerdict::Unknown, RunProcessVerdict::Unknown].into(),
            ),
            calls: Default::default(),
        };
        reconcile_run_observing(
            &context,
            root.path(),
            ledger(root.path()),
            &recovery,
            None,
            false,
        )
        .await
        .unwrap();
        // Past deadlineAt (105) nothing is skipped: the same wait and abandon as the waiting pass.
        assert_eq!(*recovery.calls.borrow(), ["outcome:105", "abandon"]);
    }
    #[tokio::test]
    async fn a_waiting_pass_still_waits_for_a_live_run() {
        let root = tempfile::tempdir().unwrap();
        let identity = memory_core::identity::resolve::MemoryIdentity {
            id: "agent".into(),
            safe_slug: "agent".into(),
            paths: memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
        };
        let receipts = crate::receipts_port::DefaultReceiptsPort;
        let warn = |_: &str, _: &std::collections::BTreeMap<String, String>| {};
        let now = || 50;
        let context = live_context(&identity, &receipts, &warn, &now);
        let recovery = Recovery {
            verdicts: std::cell::RefCell::new(
                [RunProcessVerdict::Unknown, RunProcessVerdict::Unknown].into(),
            ),
            calls: Default::default(),
        };
        reconcile_run(&context, root.path(), ledger(root.path()), &recovery)
            .await
            .unwrap();
        assert_eq!(*recovery.calls.borrow(), ["outcome:105", "abandon"]);
    }
    #[tokio::test]
    async fn a_queued_live_supervisor_survives_its_old_deadline() {
        let root = tempfile::tempdir().unwrap();
        let identity = memory_core::identity::resolve::MemoryIdentity {
            id: "agent".into(),
            safe_slug: "agent".into(),
            paths: memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
        };
        let receipts = crate::receipts_port::DefaultReceiptsPort;
        let warn = |_: &str, _: &std::collections::BTreeMap<String, String>| {};
        let context = RunFinalizationContext {
            identity: &identity,
            reservation: &Reservation,
            launch: None,
            now_ms: &|| 90_000,
            receipts: Some(&receipts),
            warn: Some(&warn),
        };
        let recovery = Recovery {
            verdicts: std::cell::RefCell::new([RunProcessVerdict::Alive].into()),
            calls: Default::default(),
        };
        assert!(
            reconcile_run(
                &context,
                root.path(),
                queued_ledger(root.path(), Some("supervisor-start")),
                &recovery
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(recovery.calls.borrow().is_empty());
        assert!(
            !root.path().join("abandoned.json").exists()
                && !root.path().join("quarantined.json").exists()
                && !root.path().join("final.json").exists()
        );
    }
    #[tokio::test]
    async fn a_queued_supervisor_with_unknown_liveness_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let identity = memory_core::identity::resolve::MemoryIdentity {
            id: "agent".into(),
            safe_slug: "agent".into(),
            paths: memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
        };
        let receipts = crate::receipts_port::DefaultReceiptsPort;
        let warn = |_: &str, _: &std::collections::BTreeMap<String, String>| {};
        let context = RunFinalizationContext {
            identity: &identity,
            reservation: &Reservation,
            launch: None,
            now_ms: &|| 90_000,
            receipts: Some(&receipts),
            warn: Some(&warn),
        };
        let recovery = Recovery {
            verdicts: std::cell::RefCell::new([RunProcessVerdict::Unknown].into()),
            calls: Default::default(),
        };
        assert!(
            reconcile_run(
                &context,
                root.path(),
                queued_ledger(root.path(), None),
                &recovery
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(recovery.calls.borrow().is_empty());
    }
    #[tokio::test]
    async fn a_queued_supervisor_proven_dead_still_settles_as_failed() {
        let root = tempfile::tempdir().unwrap();
        let identity = memory_core::identity::resolve::MemoryIdentity {
            id: "agent".into(),
            safe_slug: "agent".into(),
            paths: memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
        };
        let receipts = crate::receipts_port::DefaultReceiptsPort;
        let warn = |_: &str, _: &std::collections::BTreeMap<String, String>| {};
        let context = RunFinalizationContext {
            identity: &identity,
            reservation: &Reservation,
            launch: None,
            now_ms: &|| 99_000,
            receipts: Some(&receipts),
            warn: Some(&warn),
        };
        let recovery = Recovery {
            verdicts: std::cell::RefCell::new(
                [RunProcessVerdict::Dead, RunProcessVerdict::Absent].into(),
            ),
            calls: Default::default(),
        };
        assert!(
            reconcile_run(
                &context,
                root.path(),
                queued_ledger(root.path(), Some("supervisor-start")),
                &recovery
            )
            .await
            .unwrap()
            .is_none()
        );
        assert_eq!(*recovery.calls.borrow(), ["fail:false"]);
    }

    fn identity_in(root: &Path) -> memory_core::identity::resolve::MemoryIdentity {
        memory_core::identity::resolve::MemoryIdentity {
            id: "agent".into(),
            safe_slug: "agent".into(),
            paths: memory_core::identity::layout::build_identity_paths(root, "agent"),
        }
    }

    #[tokio::test]
    async fn a_run_whose_ledger_cannot_be_read_is_quarantined_instead_of_failing_the_pass() {
        let root = tempfile::tempdir().unwrap();
        let identity = identity_in(root.path());
        let run_dir = identity.paths.reflection.join("runs").join("run-bad");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("ledger.json"), "{ torn").unwrap();
        let receipts = crate::receipts_port::DefaultReceiptsPort;
        let warn = |_: &str, _: &std::collections::BTreeMap<String, String>| {};
        let context = RunFinalizationContext {
            identity: &identity,
            reservation: &Reservation,
            launch: None,
            now_ms: &|| 0,
            receipts: Some(&receipts),
            warn: Some(&warn),
        };
        let recovery = Recovery {
            verdicts: Default::default(),
            calls: Default::default(),
        };

        let results = reconcile_reflection_runs_with_options(&context, &recovery, None, false)
            .await
            .unwrap();

        assert_eq!(results, vec![("run-bad".to_owned(), "failed".to_owned())]);
        let quarantined: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(run_dir.join("quarantined.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(quarantined["reason"], "ledger_unreadable");
        assert!(recovery.calls.borrow().is_empty());
    }

    #[tokio::test]
    async fn the_reserved_run_and_tombstones_are_never_settled_as_stranded() {
        struct HoldsRun(memory_core::reflection::ReservedRun);
        impl super::super::runner_types::ReflectionReservationPort for HoldsRun {
            fn read_state(&self) -> Result<memory_core::reflection::ReservationState, String> {
                Ok(memory_core::reflection::ReservationState {
                    active: Some(self.0.clone()),
                    pending: None,
                })
            }
            fn complete(
                &self,
                _: &str,
                _: memory_core::reflection::ReflectionOutcome,
            ) -> Result<memory_core::reflection::CompletionResult, String> {
                panic!("no reservation completion")
            }
        }
        let root = tempfile::tempdir().unwrap();
        let identity = identity_in(root.path());
        let runs = identity.paths.reflection.join("runs");
        for name in ["run-held", ".prune-old"] {
            std::fs::create_dir_all(runs.join(name)).unwrap();
            std::fs::write(runs.join(name).join("ledger.json"), "{ torn").unwrap();
        }
        let held: memory_core::reflection::ReservedRun =
            serde_json::from_value(serde_json::json!({
                "runId": "run-held",
                "request": {"trigger": "manual", "conversationIds": [], "snapshots": []},
            }))
            .unwrap();
        let reservation = HoldsRun(held);
        let context = RunFinalizationContext {
            identity: &identity,
            reservation: &reservation,
            launch: None,
            now_ms: &|| 0,
            receipts: None,
            warn: None,
        };
        let recovery = Recovery {
            verdicts: Default::default(),
            calls: Default::default(),
        };

        let results = reconcile_reflection_runs_with_options(&context, &recovery, None, false)
            .await
            .unwrap();

        assert!(results.is_empty());
        assert!(!runs.join("run-held").join("quarantined.json").exists());
        assert!(!runs.join(".prune-old").join("quarantined.json").exists());
    }

    struct PromotingReservation {
        promoted: memory_core::reflection::ReservedRun,
    }
    impl super::super::runner_types::ReflectionReservationPort for PromotingReservation {
        fn read_state(&self) -> Result<memory_core::reflection::ReservationState, String> {
            Ok(Default::default())
        }
        fn complete(
            &self,
            _: &str,
            _: memory_core::reflection::ReflectionOutcome,
        ) -> Result<memory_core::reflection::CompletionResult, String> {
            panic!("no reservation completion")
        }
        fn promote_pending(
            &self,
            _: Option<u64>,
        ) -> Result<Option<memory_core::reflection::ReservedRun>, String> {
            Ok(Some(self.promoted.clone()))
        }
    }

    fn reserved_run(run_id: &str, launcher_pid: u32) -> memory_core::reflection::ReservedRun {
        serde_json::from_value(serde_json::json!({
            "runId": run_id,
            "request": {"trigger": "manual", "conversationIds": [], "snapshots": []},
            "reservedAt": "2020-01-01T00:00:00.000Z",
            "launcherPid": launcher_pid,
            "launcherHostname": "host",
            "launcherProcessStart": null,
        }))
        .unwrap()
    }

    #[test]
    fn a_lone_pending_run_left_by_a_release_is_promoted_and_launched_at_the_start_of_a_pass() {
        let root = tempfile::tempdir().unwrap();
        let identity = identity_in(root.path());
        let reservation = PromotingReservation {
            promoted: reserved_run("run-pending", 1),
        };
        let launched = std::cell::RefCell::new(Vec::new());
        let launch = |run: &memory_core::reflection::ReservedRun| {
            launched.borrow_mut().push(run.run_id.clone());
        };
        let context = RunFinalizationContext {
            identity: &identity,
            reservation: &reservation,
            launch: Some(&launch),
            now_ms: &|| 0,
            receipts: None,
            warn: None,
        };
        let recovery = Recovery {
            verdicts: Default::default(),
            calls: Default::default(),
        };

        let result = reconcile_prelaunch(&context, &recovery).unwrap();

        assert_eq!(result, None);
        assert_eq!(launched.into_inner(), vec!["run-pending".to_owned()]);
    }

    struct ActiveReservation {
        run: memory_core::reflection::ReservedRun,
        completed: std::cell::RefCell<Vec<(String, bool)>>,
    }
    impl super::super::runner_types::ReflectionReservationPort for ActiveReservation {
        fn read_state(&self) -> Result<memory_core::reflection::ReservationState, String> {
            Ok(memory_core::reflection::ReservationState {
                active: Some(self.run.clone()),
                pending: None,
            })
        }
        fn complete(
            &self,
            _: &str,
            _: memory_core::reflection::ReflectionOutcome,
        ) -> Result<memory_core::reflection::CompletionResult, String> {
            panic!("a settled release must never promote the pending run")
        }
        fn complete_with_options(
            &self,
            run_id: &str,
            outcome: memory_core::reflection::ReflectionOutcome,
            options: memory_core::reflection::CompleteOptions,
        ) -> Result<memory_core::reflection::CompletionResult, String> {
            self.completed
                .borrow_mut()
                .push((run_id.to_owned(), options.promote_pending));
            Ok(memory_core::reflection::CompletionResult {
                outcome,
                launch: None,
            })
        }
    }

    struct GoneLauncher;
    impl ReflectionRecoveryPort for GoneLauncher {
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
            unreachable!("a settled release classifies no recorded process")
        }
        fn wait_outcome<'a>(
            &'a self,
            _: &'a Path,
            _: f64,
            _: Option<&'a maho_ext_api::AbortSignal>,
        ) -> ReconcileFuture<'a> {
            unreachable!("a settled release waits for nothing")
        }
        fn wait_until<'a>(
            &'a self,
            _: f64,
            _: Option<&'a maho_ext_api::AbortSignal>,
        ) -> ReconcileFuture<'a> {
            unreachable!("a settled release waits for nothing")
        }
        fn signal_group(&self, _: u64, _: &str) -> Result<(), String> {
            unreachable!("a settled release signals nothing")
        }
        fn fail(
            &self,
            _: &Path,
            _: &ReservationRunLedger,
            _: bool,
            _: bool,
        ) -> Result<Option<ReservationRunResult>, String> {
            unreachable!("a settled release fails no run")
        }
        fn abandon(
            &self,
            _: &Path,
            _: &ReservationRunLedger,
        ) -> Result<Option<ReservationRunResult>, String> {
            unreachable!("a settled release abandons no run")
        }
    }

    #[test]
    fn a_reservation_whose_run_already_has_its_sentinel_is_released_without_promotion() {
        let root = tempfile::tempdir().unwrap();
        let identity = identity_in(root.path());
        let run = reserved_run("run-settled", 2_000_000_000);
        let reflection = &identity.paths.reflection;
        let run_dir = reflection.join("runs").join("run-settled");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            reflection.join("active.lock"),
            serde_json::to_string(&run).unwrap(),
        )
        .unwrap();
        std::fs::write(
            run_dir.join("abandoned.json"),
            serde_json::json!({"runId": "run-settled", "generation": "2020-01-01T00:00:00.000Z"})
                .to_string(),
        )
        .unwrap();
        let reservation = ActiveReservation {
            run,
            completed: Default::default(),
        };
        let context = RunFinalizationContext {
            identity: &identity,
            reservation: &reservation,
            launch: None,
            now_ms: &|| 0,
            receipts: None,
            warn: None,
        };

        let result = reconcile_prelaunch(&context, &GoneLauncher).unwrap();

        assert_eq!(
            result,
            Some(("run-settled".to_owned(), "failed".to_owned()))
        );
        assert_eq!(
            reservation.completed.into_inner(),
            vec![("run-settled".to_owned(), false)]
        );
    }
}
#[cfg(test)]
#[path = "run_reconciliation_incremental_tests.rs"]
mod incremental_tests;
