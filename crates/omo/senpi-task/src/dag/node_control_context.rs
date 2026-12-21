//! Shared ownership, journal, and error context for node-control verbs.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use crate::dag::journal::{DagJournal, DagJournalOptions, create_dag_journal};
use crate::dag::manager::{DagRunRecordV1, live_foreign_lease_holder};
pub use crate::dag::scheduler::{
    DagNodeControlError, DagNodeControlErrorCode, DagSchedulerOptions, apply_dag_scheduler_event,
};
use crate::dag::store::{DagFileStore, DagStoreError};
use crate::dag::types::{
    DagDiagnostic, DagNode, DagNodeError, DagNodeId, DagNodeState, DagOutstandingStop,
    DagRunEventPayload, DagRunId, DagRunStatus,
};

pub use crate::dag::types::HELD_TRIGGER_MARK;

/// A finished node's child started work on its own while the user had stopped the run: the turn is
/// held, and the node shows that (how often, first and last time) on its one held-trigger flag. The
/// run's reducer folds each signal into that flag, so concurrent holds count correctly. Resume shows
/// the record; it does not continue the child by itself.
pub fn record_held_trigger(
    options: &DagSchedulerOptions,
    run: &DagRunRecordV1,
    node_id: &DagNodeId,
) -> Result<(), DagStoreError> {
    let now = options.now.clone().unwrap_or_else(|| {
        Arc::new(|| i64::try_from(crate::state::system_now_ms()).unwrap_or(i64::MAX))
    });
    let journal = control_journal(options, run.clone(), BTreeMap::new())?;
    journal.append(DagRunEventPayload::DiagnosticAdded {
        diagnostic: DagDiagnostic::NodeFlag {
            node_id: node_id.clone(),
            message: HELD_TRIGGER_MARK.to_string(),
            at: crate::shared::iso_from_ms(now()),
            invalidated_by: None,
        },
    })?;
    Ok(())
}

/// A node reference a run listing caches with its summary: only a node that can still run a
/// child (running or scheduled, with a task) is kept, so a listing derives the run's stop without
/// reading its checkpoint again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DagActiveNode {
    pub task_id: String,
    pub state: DagNodeState,
}

/// The active node references a run listing keeps with its summary.
pub fn active_nodes_of(nodes: &[DagNode]) -> Vec<DagActiveNode> {
    nodes
        .iter()
        .filter(|node| matches!(node.state, DagNodeState::Running | DagNodeState::Scheduled))
        .filter_map(|node| {
            node.task_id.as_ref().map(|task_id| DagActiveNode {
                task_id: task_id.clone(),
                state: node.state,
            })
        })
        .collect()
}

/// The live children a settled run owes a stop for: those it owns that no active node of it runs.
/// `except` leaves out the task a verb acts on itself.
fn owed_live_task_ids<'a>(
    status: DagRunStatus,
    live_task_ids: impl IntoIterator<Item = String>,
    active_nodes: impl IntoIterator<Item = (&'a str, DagNodeState)>,
    except: Option<&str>,
) -> Vec<String> {
    if !status.is_terminal() {
        return Vec::new();
    }
    let active: HashSet<&str> = active_nodes
        .into_iter()
        .filter(|(_, state)| matches!(state, DagNodeState::Running | DagNodeState::Scheduled))
        .map(|(task_id, _)| task_id)
        .collect();
    live_task_ids
        .into_iter()
        .filter(|task_id| !active.contains(task_id.as_str()) && Some(task_id.as_str()) != except)
        .collect()
}

fn outstanding_live_task_ids_from<'a>(
    task_manager: &crate::manager::TaskManager,
    run_id: &DagRunId,
    status: DagRunStatus,
    active_nodes: impl IntoIterator<Item = (&'a str, DagNodeState)>,
    except: Option<&str>,
) -> Vec<String> {
    if !status.is_terminal() {
        return Vec::new();
    }
    owed_live_task_ids(
        status,
        task_manager
            .live_owned_tasks(run_id)
            .into_iter()
            .map(|task| task.task_id),
        active_nodes,
        except,
    )
}

/// The live children a settled run owes a stop for: those it owns that no node of it runs (a node a
/// send revived runs its child under this process's lease, so that child is not owed). Empty for a
/// run that is not settled. `except` leaves out the task a verb acts on itself.
pub fn outstanding_live_task_ids(
    task_manager: &crate::manager::TaskManager,
    record: &DagRunRecordV1,
    except: Option<&str>,
) -> Vec<String> {
    outstanding_live_task_ids_from(
        task_manager,
        &record.run_id,
        record.status,
        record
            .nodes
            .iter()
            .filter_map(|node| node.task_id.as_deref().map(|task_id| (task_id, node.state))),
        except,
    )
}

/// The listing's form of the stop a settled run owes: the summary's identity and the active node
/// references cached with it. Live child ownership is read fresh from `task_manager`, never cached.
pub fn outstanding_stop_from_active_nodes(
    task_manager: &crate::manager::TaskManager,
    run_id: &DagRunId,
    status: DagRunStatus,
    active_nodes: &[DagActiveNode],
) -> Option<DagOutstandingStop> {
    let live_task_ids = outstanding_live_task_ids_from(
        task_manager,
        run_id,
        status,
        active_nodes
            .iter()
            .map(|node| (node.task_id.as_str(), node.state)),
        None,
    );
    (!live_task_ids.is_empty()).then_some(DagOutstandingStop { live_task_ids })
}

/// The snapshot's form of the stop a settled run owes.
pub fn outstanding_stop_of(
    task_manager: &crate::manager::TaskManager,
    record: &DagRunRecordV1,
) -> Option<DagOutstandingStop> {
    let live_task_ids = outstanding_live_task_ids(task_manager, record, None);
    (!live_task_ids.is_empty()).then_some(DagOutstandingStop { live_task_ids })
}

/// Why a settled run with an outstanding stop refuses a verb, or `None` when it owes none. A
/// repeated cancel is what finishes the job.
pub fn outstanding_stop_refusal(
    options: &DagSchedulerOptions,
    record: &DagRunRecordV1,
    except: Option<&str>,
) -> Option<String> {
    let live = outstanding_live_task_ids(&options.task_manager, record, except);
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
