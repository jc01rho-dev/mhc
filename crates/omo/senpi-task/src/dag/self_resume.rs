//! The DAG side of the self-resume fence (#11381, #12134): whether a turn a settled workflow child
//! starts on its own may run, and what a refusal does to it.
//!
//! The decision rests on the run's durable checkpoint. The claim must be the node's current one and
//! the run must not be settled, being cancelled or stopped by the user. A refusal says what happens to
//! the turn it stops: a superseded or removed claim, or a cancelled or cancelling run, is retired; a
//! current claim of a failed or completed run is held (only the unsolicited turn stops, the child stays
//! as finished and revivable as it was). A turn held while the user stopped the run is recorded on its
//! node. A run paused for a shutdown allows the turn: the scheduler that next holds the run follows it.

use std::sync::Arc;

use crate::dag::manager::DagRunRecordV1;
use crate::dag::owner::DagTaskOwner;
use crate::dag::store::DagFileStore;
use crate::dag::types::{DagNodeId, DagRunStatus};
use crate::manager::types::{OwnerResumeFence, OwnerResumeVerdict};
use crate::state::TaskRecord;

/// Why `owner`'s child `task_id` is not the current claim of its node, or `None` when it is: the node
/// was removed, a retry or an amendment moved it to a newer attempt, or another task holds it.
pub fn superseded_claim_reason(
    record: &DagRunRecordV1,
    owner: &DagTaskOwner,
    task_id: &str,
) -> Option<String> {
    let Some(node) = record.nodes.iter().find(|node| node.id == owner.node_id) else {
        return Some(format!(
            "node \"{}\" was removed from workflow run \"{}\".",
            owner.node_id, owner.run_id
        ));
    };
    // The owner stamp carries the attempt the child was started for, so a node a retry or an
    // amendment moved on supersedes the child even while the node names no task.
    let current_fingerprint = crate::dag::scheduler::owner_of(record, &owner.node_id).fingerprint;
    let superseded = current_fingerprint != owner.fingerprint
        || node
            .task_id
            .as_deref()
            .is_some_and(|current| current != task_id);
    superseded.then(|| {
        format!(
            "this child is no longer the current attempt of node \"{}\" in workflow run \"{}\".",
            owner.node_id, owner.run_id
        )
    })
}

/// The one decision about a turn a settled child of `record`'s run started on its own.
pub fn self_resume_verdict(
    record: &DagRunRecordV1,
    owner: &DagTaskOwner,
    task_id: &str,
    cancelling: bool,
) -> OwnerResumeVerdict {
    if let Some(reason) = superseded_claim_reason(record, owner, task_id) {
        return OwnerResumeVerdict::Retire { reason };
    }
    let run_id = &record.run_id;
    match record.status {
        DagRunStatus::Cancelled => {
            return OwnerResumeVerdict::Retire {
                reason: format!("its DAG run \"{run_id}\" was cancelled"),
            };
        }
        DagRunStatus::Completed | DagRunStatus::Failed => {
            return OwnerResumeVerdict::Hold {
                reason: format!("its DAG run \"{run_id}\" is {}", record.status.as_str()),
            };
        }
        DagRunStatus::Pending | DagRunStatus::Running | DagRunStatus::Paused => {}
    }
    if cancelling {
        return OwnerResumeVerdict::Retire {
            reason: format!("its DAG run \"{run_id}\" is being cancelled"),
        };
    }
    if record.status == DagRunStatus::Paused
        && record
            .pause
            .as_ref()
            .is_some_and(|pause| pause.reason == "user_stop")
    {
        return OwnerResumeVerdict::Hold {
            reason: format!("its DAG run \"{run_id}\" is stopped by the user"),
        };
    }
    OwnerResumeVerdict::Allow
}

pub type CancellingProbe = Arc<dyn Fn(&str) -> bool + Send + Sync>;
pub type HeldTriggerWriter = Arc<dyn Fn(&DagRunRecordV1, &DagNodeId) + Send + Sync>;

/// The fence the task manager asks before a settled workflow child's record reopens. `cancelling`
/// answers for a run whose cancellation started but has not journaled yet; `record_held` writes the
/// hold of a user-stopped run onto its node.
pub fn dag_owner_resume_fence(
    store: Arc<DagFileStore>,
    cancelling: CancellingProbe,
    record_held: HeldTriggerWriter,
) -> OwnerResumeFence {
    Arc::new(move |task: &TaskRecord| {
        let Some(owner) = task.owner.as_ref() else {
            return OwnerResumeVerdict::Allow;
        };
        let run = match store.read_checkpoint::<DagRunRecordV1>(&owner.run_id) {
            Ok(Some(run)) => run,
            // A run this store does not know is not judged.
            Ok(None) => return OwnerResumeVerdict::Allow,
            // A run that cannot be read may be stopped or settled: the turn is held, never allowed.
            Err(error) => {
                utils::logger::log(
                    "senpi-task could not read a DAG run to fence a self-started turn",
                    Some(&serde_json::json!({ "runId": owner.run_id, "error": error.to_string() })),
                );
                return OwnerResumeVerdict::Hold {
                    reason: format!(
                        "its DAG run \"{}\" could not be read: {error}",
                        owner.run_id
                    ),
                };
            }
        };
        let verdict = self_resume_verdict(&run, owner, &task.task_id, cancelling(&owner.run_id));
        if matches!(verdict, OwnerResumeVerdict::Hold { .. }) && run.status == DagRunStatus::Paused
        {
            record_held(&run, &owner.node_id);
        }
        verdict
    })
}
