use super::types::{TaskRecord, TaskStatus};

/// Pre-field records retain one fixed run key even when their notification epoch moves.
pub const LEGACY_RUN_START_EPOCH: i64 = -1;

pub(crate) fn is_legacy_run_start_epoch(epoch: &i64) -> bool {
    *epoch == LEGACY_RUN_START_EPOCH
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunFence {
    Live,
    Superseded,
    Legacy,
    Unknown,
}

/// Whether an issued epoch still belongs to the record's current run.
pub fn fence_run(record: &TaskRecord, reference_epoch: i64) -> RunFence {
    let current = record.notification.run_epoch;
    if reference_epoch > current {
        return RunFence::Unknown;
    }
    if record.run_start_epoch == LEGACY_RUN_START_EPOCH {
        return if reference_epoch == current {
            RunFence::Live
        } else {
            RunFence::Legacy
        };
    }
    if reference_epoch >= record.run_start_epoch {
        RunFence::Live
    } else {
        RunFence::Superseded
    }
}

/// No record means no run; old persisted records use the fixed legacy key.
pub fn current_run_start_epoch(record: Option<&TaskRecord>) -> Option<i64> {
    record.map(|record| record.run_start_epoch)
}

/// The epoch the next run of this record takes: above every epoch already issued, including one a
/// rollback took back (a handle may still name it), so no run is ever issued twice.
pub fn next_run_epoch(record: &TaskRecord) -> i64 {
    record
        .notification
        .run_epoch
        .max(record.burnt_epoch.unwrap_or(0.0) as i64)
        + 1
}

/// A stop accepted for the running run (durable `cancel_requested`, written before its terminal)
/// owns how that run ends: a revival rollback never takes such a run back.
pub fn accepted_stop_owns_run(record: &TaskRecord) -> bool {
    record.status == TaskStatus::Running && record.cancel_requested.is_some()
}

/// `restored` with the run `undone` was running burnt: a rollback took that run back, but its epoch
/// was issued once (a handle may name it), so `next_run_epoch` starts every later run above it.
pub fn burn_undone_run(mut restored: TaskRecord, undone: &TaskRecord) -> TaskRecord {
    restored.burnt_epoch = Some(
        restored
            .burnt_epoch
            .unwrap_or(0.0)
            .max(undone.burnt_epoch.unwrap_or(0.0))
            .max(undone.notification.run_epoch as f64),
    );
    restored
}
