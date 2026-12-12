//! Shared ownership, journal, and error context for node-control verbs.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::dag::journal::{DagJournal, DagJournalOptions, create_dag_journal};
use crate::dag::manager::{DagRunRecordV1, live_foreign_lease_holder};
pub use crate::dag::scheduler::{
    DagNodeControlError, DagNodeControlErrorCode, DagSchedulerOptions, apply_dag_scheduler_event,
};
use crate::dag::store::{DagFileStore, DagStoreError};
use crate::dag::types::{DagNodeError, DagNodeId, DagNodeState, DagRunId};

/// Why a settled run refuses a verb while it still owes a stop, or `None`: a terminal run owes a
/// stop exactly while it owns a live child that no node of it is running (a node a send revived
/// runs its child under this process's lease, so that child is not owed). `except` leaves out the
/// task the verb acts on itself. A repeated cancel is what finishes the job.
pub fn outstanding_stop_refusal(
    options: &DagSchedulerOptions,
    record: &DagRunRecordV1,
    except: Option<&str>,
) -> Option<String> {
    if !record.status.is_terminal() {
        return None;
    }
    let running: Vec<&str> = record
        .nodes
        .iter()
        .filter(|node| matches!(node.state, DagNodeState::Running | DagNodeState::Scheduled))
        .filter_map(|node| node.task_id.as_deref())
        .collect();
    let live: Vec<String> = options
        .task_manager
        .live_owned_tasks(&record.run_id)
        .into_iter()
        .map(|task| task.task_id)
        .filter(|task_id| !running.contains(&task_id.as_str()) && Some(task_id.as_str()) != except)
        .collect();
    if live.is_empty() {
        return None;
    }
    Some(format!(
        "dag run \"{}\" is {} but its children {} are still live; cancel the run again to finish stopping them",
        record.run_id,
        record.status.as_str(),
        live.join(", ")
    ))
}

fn host_pid() -> i64 {
    i64::from(std::process::id())
}

/// Takes a settled run over for this process while a node revived by a message runs, so no other
/// live process retries, amends or revives it meanwhile. Returns whether this call took the lease
/// (false: this process already held it), or refuses when another live process holds the run.
pub fn claim_revival_lease(
    options: &DagSchedulerOptions,
    run_id: &DagRunId,
) -> Result<bool, DagNodeControlError> {
    let store_error = |error: DagStoreError| {
        DagNodeControlError::new(DagNodeControlErrorCode::InvalidArguments, error.to_string())
            .with_run_id(run_id.clone())
    };
    let claim = options
        .store
        .with_run_lock(run_id, || -> Result<Result<bool, i64>, DagStoreError> {
            let Some(mut record) = options.store.read_checkpoint::<DagRunRecordV1>(run_id)? else {
                return Ok(Ok(false));
            };
            if let Some(pid) = live_foreign_lease_holder(&record) {
                return Ok(Err(pid));
            }
            if record.lease_holder_pid == Some(host_pid()) {
                return Ok(Ok(false));
            }
            record.lease_holder_pid = Some(host_pid());
            options.store.write_checkpoint(run_id, &record)?;
            Ok(Ok(true))
        })
        .and_then(|claimed| claimed)
        .map_err(store_error)?;
    claim.map_err(|pid| {
        DagNodeControlError::new(
            DagNodeControlErrorCode::RunStillActive,
            format!("dag run \"{run_id}\" is held by live process {pid}"),
        )
        .with_run_id(run_id.clone())
    })
}

/// Gives the run back once no node of it runs any more; a lease another process holds stays.
pub fn release_revival_lease(options: &DagSchedulerOptions, run_id: &DagRunId) {
    let released = options
        .store
        .with_run_lock(run_id, || -> Result<(), DagStoreError> {
            let Some(mut record) = options.store.read_checkpoint::<DagRunRecordV1>(run_id)? else {
                return Ok(());
            };
            if record.lease_holder_pid != Some(host_pid())
                || record
                    .nodes
                    .iter()
                    .any(|node| node.state == DagNodeState::Running)
            {
                return Ok(());
            }
            record.lease_holder_pid = None;
            options.store.write_checkpoint(run_id, &record)
        })
        .and_then(|released| released);
    if let Err(error) = released {
        utils::logger::log(
            "senpi-task failed to release the revival lease",
            Some(&serde_json::json!({ "runId": run_id, "error": error.to_string() })),
        );
    }
}

pub fn owned_record(
    options: &DagSchedulerOptions,
    run_id: &DagRunId,
) -> Result<DagRunRecordV1, DagNodeControlError> {
    if run_id != &options.initial_record.run_id {
        return Err(DagNodeControlError::new(
            DagNodeControlErrorCode::RunNotOwned,
            format!("dag run \"{run_id}\" is not owned by this scheduler"),
        )
        .with_run_id(run_id.clone()));
    }
    read_record(&options.store, run_id)
        .map_err(|error| {
            DagNodeControlError::new(DagNodeControlErrorCode::InvalidArguments, error.to_string())
                .with_run_id(run_id.clone())
        })?
        .ok_or_else(|| {
            DagNodeControlError::new(
                DagNodeControlErrorCode::RunNotFound,
                format!("unknown dag run \"{run_id}\""),
            )
            .with_run_id(run_id.clone())
        })
}

pub fn read_record(
    store: &DagFileStore,
    run_id: &DagRunId,
) -> Result<Option<DagRunRecordV1>, DagStoreError> {
    store.read_checkpoint(run_id)
}

pub fn current_record(
    options: &DagSchedulerOptions,
    run_id: &DagRunId,
) -> Result<DagRunRecordV1, DagStoreError> {
    Ok(read_record(&options.store, run_id)?.unwrap_or_else(|| options.initial_record.clone()))
}

/// A separate journal recovers the latest durable checkpoint before writing control events.
pub fn control_journal(
    options: &DagSchedulerOptions,
    record: DagRunRecordV1,
    pending_errors: BTreeMap<DagNodeId, DagNodeError>,
) -> Result<Arc<DagJournal<DagRunRecordV1>>, DagStoreError> {
    let store = Arc::clone(&options.store);
    let errors = Arc::new(pending_errors);
    let now = options.now.clone().unwrap_or_else(|| {
        Arc::new(|| i64::try_from(crate::state::system_now_ms()).unwrap_or(i64::MAX))
    });
    create_dag_journal(DagJournalOptions {
        store,
        run_id: record.run_id.clone(),
        initial_checkpoint: record,
        apply_event: Arc::new(move |checkpoint, event| {
            apply_dag_scheduler_event(checkpoint, event, errors.as_ref())
        }),
        subscriber_ring: options.subscriber_ring,
        now: Some(now),
    })
}

pub fn control_error_message(error: &dyn std::fmt::Display) -> String {
    error.to_string()
}
