//! The steering engine (`steering/engine.ts`).
//!
//! Prelaunch steering is durable: sends to a still-pending child append to the record's
//! `pending_steering`, so the queue survives a restart and drains in persisted order when the
//! child launches. The record is the single source of truth - no in-memory shadow.

use sha2::{Digest, Sha256};

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};

use super::types::{
    CANCEL_PENDING_REASON, CancelAbort, CancelOptions, CancelOutcome, DEFAULT_SEND_DELIVERY,
    InterruptOutcome, RevivalAdmission, SendInput, SendOutcome, SteeringError, SteeringPort,
};
use crate::agents::interaction_policy_for_agent;
use crate::host::HostError;
use crate::lifecycle::{DestroyCause, is_host_session_record};
use crate::manager::ManagedChildHandle;
use crate::manager::child_handle::InputIdentity;
use crate::runners::rpc_host::session_wire::{
    is_host_session_detached, is_host_session_unresponsive, is_session_held_elsewhere,
};
use crate::shared::iso_from_ms;
use crate::state::{
    CancelRequest, DeliverAs, Messageability, PendingSteeringEntry, ResidencyState,
    ReviveDeliveryUncertainty, RunFence, TaskRecord, TaskStatus, TaskTransition,
    accepted_stop_owns_run, burn_undone_run, fence_run, messageability, next_run_epoch,
};
use crate::store::PersistedTaskEvent;

const TASK_OUTPUT_SUGGESTION: &str = "Use task_output to read the final result.";
/// Shown when a revival prompt's delivery could not be confirmed (senpi `deliveryUncertain`).
const UNCERTAIN_DELIVERY_REASON: &str = "Message delivery could not be confirmed durably; inspect task_output before continuing. Do not resend automatically; resending the exact same message is answered Uncertain while this run lasts (the child may already be running it), a different message is steered into the live session or, while the session is unresponsive, queued until it answers again, or cancel the task to resolve the recorded delivery.";
const NOT_FOUND_SUGGESTION: &str =
    "Use /tasks to see available tasks, or task_output to read a known task.";

pub struct SteeringEngine {
    port: SteeringPort,
    active_sends: Mutex<HashSet<String>>,
}

struct SendLease<'a> {
    active: &'a Mutex<HashSet<String>>,
    task_id: String,
}

impl Drop for SendLease<'_> {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.task_id);
    }
}

fn deliver_as_str(deliver_as: DeliverAs) -> &'static str {
    match deliver_as {
        DeliverAs::Steer => "steer",
        DeliverAs::FollowUp => "followUp",
    }
}

fn deliver(
    handle: &dyn ManagedChildHandle,
    deliver_as: DeliverAs,
    message: &str,
) -> Result<(), HostError> {
    match deliver_as {
        DeliverAs::Steer => handle.steer(message),
        DeliverAs::FollowUp => handle.follow_up(message),
    }
}

fn not_found(id_or_name: &str) -> SendOutcome {
    SendOutcome::NotFound {
        reason: format!("No task found for \"{id_or_name}\"."),
        suggestion: NOT_FOUND_SUGGESTION.to_string(),
    }
}

/// A reattach or fallback advances the epoch inside one run, so only a later run (or an epoch this record
/// never issued) makes the handle stale.
fn run_moved(record: &TaskRecord, expected_run_epoch: Option<i64>) -> bool {
    expected_run_epoch.is_some_and(|expected| fence_run(record, expected) != RunFence::Live)
}

fn stale_send(record: &TaskRecord) -> SendOutcome {
    SendOutcome::Stale {
        task_id: record.task_id.clone(),
        run_epoch: record.notification.run_epoch,
        reason: format!(
            "Task {}: the handle names an earlier run of this task.",
            record.task_id
        ),
    }
}

#[path = "host_session_cancel.rs"]
mod host_session_cancel;

fn stale_cancel(record: &TaskRecord) -> CancelOutcome {
    CancelOutcome::Stale {
        task_id: record.task_id.clone(),
        status: record.status,
        run_epoch: record.notification.run_epoch,
        reason: format!(
            "Task {}: the handle names an earlier run of this task.",
            record.task_id
        ),
    }
}

impl SteeringEngine {
    pub fn new(port: SteeringPort) -> Self {
        Self {
            port,
            active_sends: Mutex::new(HashSet::new()),
        }
    }

    pub fn has_in_flight_send(&self, task_id: &str) -> bool {
        self.active_sends
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(task_id)
    }

    pub fn has_pending_sends(&self, task_id: &str) -> bool {
        self.has_in_flight_send(task_id)
            || self.try_load(task_id).is_some_and(|record| {
                record
                    .pending_steering
                    .as_ref()
                    .is_some_and(|queue| !queue.is_empty())
            })
    }

    pub fn try_begin_send(&self, task_id: &str) -> bool {
        self.begin_send(task_id)
    }

    pub fn end_send(&self, task_id: &str) {
        self.active_sends
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(task_id);
    }

    pub fn release_send_lease(&self, task_id: &str) {
        self.end_send(task_id);
    }

    fn begin_send(&self, task_id: &str) -> bool {
        self.active_sends
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(task_id.to_string())
    }

    fn event(&self, task_id: &str, event_type: &str, payload: Value) -> Result<(), SteeringError> {
        self.port.store.append_event(
            task_id,
            &PersistedTaskEvent {
                event_type: event_type.to_string(),
                payload,
            },
        )?;
        Ok(())
    }

    fn now_iso(&self) -> String {
        iso_from_ms((self.port.now)())
    }

    fn try_load(&self, task_id: &str) -> Option<TaskRecord> {
        self.port.store.load(task_id).ok().flatten()
    }

    fn resolve(&self, id_or_name: &str) -> Result<Option<TaskRecord>, SteeringError> {
        if let Some(record) = self.try_load(id_or_name) {
            return Ok(Some(record));
        }
        // Same sorted order as `list`, but stops at the match and clones only that record.
        Ok(self
            .port
            .store
            .find_record(|record| record.name.as_deref() == Some(id_or_name))?)
    }

    pub fn send_to_task(&self, input: &SendInput) -> Result<SendOutcome, SteeringError> {
        let Some(record) = self.resolve(&input.id_or_name)? else {
            return Ok(not_found(&input.id_or_name));
        };
        if let Some(denied) = scope_denied(&record, input) {
            return Ok(denied);
        }
        if run_moved(&record, input.expected_run_epoch) {
            return Ok(stale_send(&record));
        }
        if !self.begin_send(&record.task_id) {
            return Ok(SendOutcome::NotContinuable {
                task_id: record.task_id.clone(),
                reason: format!(
                    "Task {} already has a steering operation in progress.",
                    record.task_id
                ),
                suggestion: TASK_OUTPUT_SUGGESTION.to_string(),
            });
        }
        let _lease = SendLease {
            active: &self.active_sends,
            task_id: record.task_id.clone(),
        };
        self.send_resolved(input, record)
    }

    fn send_resolved(
        &self,
        input: &SendInput,
        record: TaskRecord,
    ) -> Result<SendOutcome, SteeringError> {
        // One-shot policy runs after ownership is established but BEFORE the pending enqueue.
        if let Some(one_shot) = one_shot_policy_denial(&record) {
            return Ok(one_shot);
        }
        let settling = self
            .port
            .is_settling_isolation
            .as_ref()
            .is_some_and(|settling| settling(&record.task_id));
        // Read `settling` before judging the record: a settle that starts and finishes between
        // two reads would otherwise look like an open checkout with no merge_result. When the
        // first read saw no merge_result and settling is already clear, reload the latest record.
        let record = if !settling
            && record
                .isolation
                .as_ref()
                .is_some_and(|isolation| isolation.merge_result.is_none())
        {
            self.try_load(&record.task_id).unwrap_or(record)
        } else {
            record
        };
        if let Some(closed) = closed_isolation_denial(&record, settling) {
            return Ok(closed);
        }
        if let Some(outcome) = self
            .port
            .send_while_run_held
            .as_ref()
            .and_then(|send| send(&record, &input.message))
        {
            return outcome;
        }
        let deliver_as = input.deliver_as.unwrap_or(DEFAULT_SEND_DELIVERY);
        // A retained uncertain revival batch is never replayed implicitly. Only a resend of the
        // SAME message on the SAME epoch is blocked: the child may already be running it, so
        // replaying it would run it twice. A different message is not a replay: it follows the
        // ordinary pending/steer/revive paths below, none of which touch the owed prompt (on a
        // running record that is a live steer, or the durable queue `notify_started` drains when
        // an unresponsive session answers again). The marker leaves only when the fenced payload
        // itself is acknowledged (`clear_uncertainty_after_ack` on the warm-revival ack and on the
        // batch drain in `notify_started`), when a new epoch's `build_revived` replaces it, or when
        // the task is cancelled.
        if let Some(uncertain) = &record.revive_delivery_uncertain {
            let owed_epoch = uncertain.run_epoch as i64 == record.notification.run_epoch;
            let is_replay =
                owed_epoch && uncertain.message_sha256 == message_sha256(&input.message);
            if is_replay {
                return Ok(SendOutcome::Uncertain {
                    task_id: record.task_id.clone(),
                    run_epoch: uncertain.run_epoch as i64,
                    reason: UNCERTAIN_DELIVERY_REASON.to_string(),
                });
            }
        }
        if record.status == TaskStatus::Pending {
            return self.enqueue_pending(&record, input, deliver_as, None);
        }
        // An accepted cancel is final: nothing may revive or steer the child it is stopping (omo#9403).
        if record.status == TaskStatus::Running && record.cancel_requested.is_some() {
            return Ok(SendOutcome::NotContinuable {
                task_id: record.task_id.clone(),
                reason: format!(
                    "Task {} has a pending cancel and will not run again.",
                    record.task_id
                ),
                suggestion: TASK_OUTPUT_SUGGESTION.to_string(),
            });
        }
        let mode = messageability(record.status, record.residency_state);
        if mode == Messageability::NotContinuable {
            return Ok(SendOutcome::NotContinuable {
                task_id: record.task_id.clone(),
                reason: not_continuable_reason(&record),
                suggestion: TASK_OUTPUT_SUGGESTION.to_string(),
            });
        }
        let Some(handle) = (self.port.live_handle)(&record.task_id) else {
            return Ok(SendOutcome::NotContinuable {
                reason: format!(
                    "Task {} has no resident session in this process.",
                    record.task_id
                ),
                task_id: record.task_id,
                suggestion: TASK_OUTPUT_SUGGESTION.to_string(),
            });
        };
        if record.status.is_terminal() && handle.evict_after_outcome() {
            return Ok(SendOutcome::NotContinuable {
                task_id: record.task_id.clone(),
                reason: format!(
                    "Task {} has finished and its cloud workspace is no longer available.",
                    record.task_id
                ),
                suggestion: TASK_OUTPUT_SUGGESTION.to_string(),
            });
        }
        let Some(fresh) = self.port.store.load(&record.task_id)? else {
            return Ok(not_found(&record.task_id));
        };
        if fresh.notification.run_epoch != record.notification.run_epoch
            || fresh.status != record.status
            || fresh.residency_state != record.residency_state
        {
            return Ok(stale_send(&fresh));
        }
        if let Some(liveness) = handle.liveness().filter(|liveness| !liveness.is_running()) {
            if record.status == TaskStatus::Running {
                return self.enqueue_pending(&record, input, deliver_as, None);
            }
            // Terminal-pending never returns to running: it ends killed and a later send revives
            // it cold (#11347).
            let reason = if matches!(
                liveness,
                crate::state::host_liveness::HostLivenessStatus::TerminalPending { .. }
            ) {
                format!(
                    "Task {}'s host session is closing after it went unresponsive; nothing was sent. It never returns to running: it ends killed, and a later send revives it cold.",
                    record.task_id
                )
            } else {
                format!(
                    "Task {}'s session is unresponsive; nothing was sent. Retry when its host status returns to running.",
                    record.task_id
                )
            };
            return Ok(SendOutcome::Unresponsive {
                reason,
                task_id: record.task_id,
                retryable: true,
            });
        }
        if mode == Messageability::Steer {
            match deliver(handle.as_ref(), deliver_as, &input.message) {
                Err(error) if is_host_session_unresponsive(&error) => {
                    return self.enqueue_pending(&record, input, deliver_as, None);
                }
                Err(error)
                    if is_host_session_detached(&error) || is_session_held_elsewhere(&error) =>
                {
                    let reason = if is_session_held_elsewhere(&error) {
                        crate::state::SuspensionReason::HostDraining
                    } else {
                        crate::state::SuspensionReason::DaemonUnavailable
                    };
                    let queued = self.enqueue_pending(&record, input, deliver_as, Some(reason))?;
                    if matches!(queued, SendOutcome::Queued { .. })
                        && (self.port.live_handle)(&record.task_id)
                            .as_ref()
                            .is_some_and(|live| Arc::ptr_eq(live, &handle))
                    {
                        let _ = self.port.destruction.destroy_resident_task_if_current(
                            &record.task_id,
                            DestroyCause::RecoveryDetach,
                            &handle,
                        );
                    }
                    return Ok(queued);
                }
                delivered => delivered?,
            }
            self.event(
                &record.task_id,
                "steered",
                json!({ "delivered": deliver_as_str(deliver_as), "run_epoch": record.notification.run_epoch }),
            )?;
            return Ok(SendOutcome::Steered {
                task_id: record.task_id,
                status: record.status,
                delivered: deliver_as,
            });
        }
        // Revive is a follow-up prompt on the SAME session, not a fresh child.
        let admission = match &self.port.admit_revival {
            Some(admit) => match admit(&record)? {
                RevivalAdmission::Admitted(lease) => lease,
                RevivalAdmission::Refused(outcome) => return Ok(outcome),
            },
            None => None,
        };
        let mut revived_record = None;
        let mut terminal_before_revival = None;
        let updated = self.port.store.mutate(&record.task_id, |fresh| {
            if fresh.notification.run_epoch != record.notification.run_epoch
                || fresh.status != record.status
                || fresh.residency_state != record.residency_state
                || !fresh.status.is_terminal()
            {
                return fresh.clone();
            }
            let next = build_revived(fresh, self.now_iso());
            revived_record = Some(next.clone());
            terminal_before_revival = Some(fresh.clone());
            next
        });
        if let Some(lease) = admission {
            lease.release();
        }
        let updated = updated?;
        let Some(revived) = revived_record.filter(|_| updated.is_some()) else {
            let fresh = self.port.store.load(&record.task_id)?.ok_or_else(|| {
                SteeringError::Store(crate::store::StoreError::NotFound(record.task_id.clone()))
            })?;
            return Ok(stale_send(&fresh));
        };
        let run_epoch = revived.notification.run_epoch;
        self.event(
            &record.task_id,
            "revived",
            json!({ "run_epoch": run_epoch }),
        )?;
        if let Err(error) = handle.follow_up(&input.message) {
            // An unresponsive host session may have taken the prompt before it stopped answering:
            // the delivery is uncertain, so the revived run stays under a durable uncertainty
            // marker and is never put back as finished. Only a refusal proves the prompt was not
            // taken and restores the finished run.
            if is_host_session_unresponsive(&error) {
                self.mark_uncertain_delivery(&record.task_id, run_epoch, &input.message)?;
                return Ok(SendOutcome::Uncertain {
                    task_id: record.task_id.clone(),
                    run_epoch,
                    reason: UNCERTAIN_DELIVERY_REASON.to_string(),
                });
            }
            if let Some(terminal) = terminal_before_revival.as_ref() {
                self.restore_refused_warm_revival(terminal, &revived);
            }
            return Err(SteeringError::Host(error));
        }
        let Some(acknowledged) = self.port.store.load(&record.task_id)? else {
            return Ok(not_found(&record.task_id));
        };
        if acknowledged.status != TaskStatus::Running
            || acknowledged.host_pid != revived.host_pid
            || acknowledged.notification.run_epoch != run_epoch
        {
            return Ok(stale_send(&acknowledged));
        }
        // The prompt was acknowledged: resolve any uncertainty marker this run wrote. Delivery already
        // succeeded, so this cleanup is best-effort: a failed clear must not turn the delivered prompt
        // into an error the caller would retry (a duplicate execution).
        if let Err(error) =
            self.clear_uncertainty_after_ack(&record.task_id, run_epoch, &input.message)
        {
            utils::logger::log(
                "senpi-task uncertainty marker clear after ack failed",
                Some(&json!({ "taskId": record.task_id, "error": error.to_string() })),
            );
        }
        (self.port.reacquire_for_revive)(&record.task_id);
        Ok(SendOutcome::Revived {
            task_id: record.task_id,
            run_epoch,
        })
    }

    fn enqueue_pending(
        &self,
        record: &TaskRecord,
        input: &SendInput,
        deliver_as: DeliverAs,
        detach_reason: Option<crate::state::SuspensionReason>,
    ) -> Result<SendOutcome, SteeringError> {
        let mut position = 0;
        let mut stale: Option<SendOutcome> = None;
        let message = &input.message;
        let now = (self.port.now)();
        let updated = self.port.store.mutate(&record.task_id, |fresh| {
            // A send may survive reattachment within a run, but only the refusing epoch can be
            // parked: check the run again inside the mutation (6526fd466c).
            if run_moved(fresh, input.expected_run_epoch)
                || (detach_reason.is_some()
                    && fresh.notification.run_epoch != record.notification.run_epoch)
            {
                stale = Some(stale_send(fresh));
                return fresh.clone();
            }
            if !matches!(fresh.status, TaskStatus::Pending | TaskStatus::Running)
                || fresh.killed == Some(true)
                || fresh.cancel_requested.is_some()
            {
                return fresh.clone();
            }
            let mut queue = fresh.pending_steering.clone().unwrap_or_default();
            queue.push(PendingSteeringEntry {
                id: format!("ps-{now}-{}", queue.len() + 1),
                message: message.to_string(),
                deliver_as,
                workpool: None,
            });
            position = queue.len();
            let mut next = TaskRecord {
                pending_steering: Some(queue),
                ..fresh.clone()
            };
            if let Some(reason) = detach_reason {
                next.residency_state = crate::state::ResidencyState::RpcDetached;
                next.suspension_reason = Some(reason);
            }
            next
        })?;
        // The run moved under the record lock: the refusal belongs to the replaced run, so
        // nothing was parked (6526fd466c).
        if let Some(stale) = stale {
            return Ok(stale);
        }
        let Some(updated) = updated else {
            return Ok(not_found(&record.task_id));
        };
        if position == 0 {
            let detail = [
                updated.error_message.as_deref(),
                updated.final_response.as_deref(),
            ]
            .into_iter()
            .flatten()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
            return Ok(SendOutcome::NotContinuable {
                reason: if detail.is_empty() {
                    format!("Task {} is {}.", updated.task_id, updated.status.as_str())
                } else {
                    detail
                },
                task_id: updated.task_id,
                suggestion: TASK_OUTPUT_SUGGESTION.to_string(),
            });
        }
        self.event(
            &record.task_id,
            "steer_queued",
            json!({ "queue_position": position, "deliverAs": deliver_as_str(deliver_as) }),
        )?;
        Ok(SendOutcome::Queued {
            task_id: record.task_id.clone(),
            queue_position: position,
        })
    }

    /// Discards a pending child's durable queue (the child will never start).
    pub fn drop_pending(&self, task_id: &str) -> Result<(), SteeringError> {
        self.clear_persisted_queue(task_id, None)
    }

    /// With `drained_ids`, only the just-delivered entries are cleared so a concurrent enqueue
    /// survives; without it the whole queue goes.
    fn clear_persisted_queue(
        &self,
        task_id: &str,
        drained_ids: Option<&BTreeSet<String>>,
    ) -> Result<(), SteeringError> {
        self.port.store.mutate(task_id, |fresh| {
            let Some(queue) = fresh.pending_steering.as_ref().filter(|q| !q.is_empty()) else {
                return fresh.clone();
            };
            let remaining: Vec<PendingSteeringEntry> = match drained_ids {
                None => Vec::new(),
                Some(ids) => queue
                    .iter()
                    .filter(|entry| !ids.contains(&entry.id))
                    .cloned()
                    .collect(),
            };
            if remaining.len() == queue.len() {
                return fresh.clone();
            }
            TaskRecord {
                pending_steering: (!remaining.is_empty()).then_some(remaining),
                ..fresh.clone()
            }
        })?;
        Ok(())
    }

    /// Drains the FRESH record's durable queue onto the now-live handle, in persisted order.
    pub fn notify_started(&self, task_id: &str) -> Result<(), SteeringError> {
        let Some(fresh) = self.try_load(task_id) else {
            return Ok(());
        };
        if !matches!(fresh.status, TaskStatus::Pending | TaskStatus::Running)
            || fresh.killed == Some(true)
            || fresh.cancel_requested.is_some()
        {
            return Ok(());
        }
        // Pool assignments are captured by their admitted worker turn, never replayed as individual
        // sends; with nothing else persisted, the launch has nothing to deliver (#10399).
        let queue: Vec<PendingSteeringEntry> = fresh
            .pending_steering
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| entry.workpool.is_none())
            .collect();
        if queue.is_empty() {
            return Ok(());
        }
        let Some(handle) = (self.port.live_handle)(task_id) else {
            return Ok(());
        };
        if handle
            .liveness()
            .is_some_and(|liveness| !liveness.is_running())
        {
            return Ok(());
        }
        let mut ids = BTreeSet::new();
        for entry in &queue {
            // The entry's own id travels with it, so the child holds it under the id it was queued
            // with and a repeated drain replays it instead of sending a second copy (#2838 step 4).
            let identity = InputIdentity {
                client_message_id: entry.id.clone(),
            };
            let delivered = match entry.deliver_as {
                DeliverAs::Steer => handle.steer_with_identity(&entry.message, &identity),
                DeliverAs::FollowUp => handle.follow_up_with_identity(&entry.message, &identity),
            };
            match delivered {
                Ok(()) => self.event(
                    task_id,
                    "steered",
                    json!({ "delivered": deliver_as_str(entry.deliver_as), "queued": true }),
                )?,
                // Nothing was sent: the rest stays queued until the session responds again.
                Err(error) if is_host_session_unresponsive(&error) => break,
                Err(error) => {
                    utils::logger::log(
                        "senpi-task steering queued delivery failed",
                        Some(&json!({ "taskId": task_id, "error": error.to_string() })),
                    );
                    if is_host_session_detached(&error) || is_session_held_elsewhere(&error) {
                        let reason = if is_session_held_elsewhere(&error) {
                            crate::state::SuspensionReason::HostDraining
                        } else {
                            crate::state::SuspensionReason::DaemonUnavailable
                        };
                        let mut parked = false;
                        self.port.store.mutate(task_id, |current| {
                            if current.status != TaskStatus::Running
                                || current.killed == Some(true)
                                || current.notification.run_epoch != fresh.notification.run_epoch
                            {
                                return current.clone();
                            }
                            parked = true;
                            TaskRecord {
                                residency_state: ResidencyState::RpcDetached,
                                suspension_reason: Some(reason),
                                ..current.clone()
                            }
                        })?;
                        if parked
                            && (self.port.live_handle)(task_id)
                                .as_ref()
                                .is_some_and(|live| Arc::ptr_eq(live, &handle))
                        {
                            let _ = self.port.destruction.destroy_resident_task_if_current(
                                task_id,
                                DestroyCause::RecoveryDetach,
                                &handle,
                            );
                        }
                        break;
                    }
                }
            }
            ids.insert(entry.id.clone());
        }
        self.clear_persisted_queue(task_id, Some(&ids))?;
        // A drained batch acknowledges only the entries it actually delivered and removed; resolve
        // the uncertainty marker only when the fenced payload is among them (same epoch, same
        // sha256). Entries the child refused stay queued and keep fencing their resend.
        if let Some(marker) = fresh.revive_delivery_uncertain.clone() {
            let run_epoch = marker.run_epoch as i64;
            let acked_entry = queue
                .iter()
                .find(|entry| ids.contains(&entry.id))
                .filter(|entry| {
                    marker.message_sha256 == message_sha256(&entry.message)
                        && run_epoch == fresh.notification.run_epoch
                });
            if let Some(entry) = acked_entry {
                // The entries are already delivered and removed from the queue, so a failed clear
                // must not fail the drain: the marker no longer has a queued payload to fence, and
                // an error here would be unrecoverable on retry (the queue is already empty).
                if let Err(error) =
                    self.clear_uncertainty_after_ack(task_id, run_epoch, &entry.message)
                {
                    utils::logger::log(
                        "senpi-task uncertainty marker clear after drained ack failed",
                        Some(&json!({ "taskId": task_id, "error": error.to_string() })),
                    );
                }
            }
        }
        Ok(())
    }

    pub fn interrupt_task(&self, id_or_name: &str) -> Result<InterruptOutcome, SteeringError> {
        let Some(record) = self.resolve(id_or_name)? else {
            return Ok(InterruptOutcome::NotFound {
                reason: format!("No task found for \"{id_or_name}\"."),
            });
        };
        if record.status != TaskStatus::Running {
            return Ok(InterruptOutcome::Noop {
                reason: format!(
                    "Task {} is {}, not running.",
                    record.task_id,
                    record.status.as_str()
                ),
                task_id: record.task_id,
                status: record.status,
            });
        }
        // An accepted cancel owns this run's ending: an interrupt cannot turn it into a resumable stop.
        if record.cancel_requested.is_some() {
            return Ok(InterruptOutcome::Noop {
                reason: format!(
                    "Task {} has a pending cancel; it ends cancelled.",
                    record.task_id
                ),
                task_id: record.task_id,
                status: record.status,
            });
        }
        // Transition BEFORE abort so steering is the single terminal writer.
        let result = self.port.store.transition(
            &record.task_id,
            &TaskTransition::Interrupt {
                timestamp: self.now_iso(),
                error_message: None,
                run_stats: None,
            },
        )?;
        if !result.applied {
            return Ok(InterruptOutcome::Noop {
                reason: format!(
                    "Task {} could not be interrupted from running.",
                    record.task_id
                ),
                task_id: record.task_id,
                status: result.record.status,
            });
        }
        let handle = (self.port.live_handle)(&record.task_id);
        if let Some(handle) = &handle {
            handle.abort()?;
        }
        let partial = handle.and_then(|handle| handle.last_assistant_text());
        if let Some(partial) = partial.filter(|text| !text.is_empty()) {
            self.port.store.replace(&TaskRecord {
                final_response: Some(partial),
                ..result.record
            })?;
        }
        self.event(
            &record.task_id,
            "interrupted",
            json!({ "previous_status": "running" }),
        )?;
        Ok(InterruptOutcome::Interrupted {
            task_id: record.task_id,
            previous_status: TaskStatus::Running,
        })
    }

    pub fn cancel_task(
        &self,
        id_or_name: &str,
        reason: Option<&str>,
        options: CancelOptions,
    ) -> Result<CancelOutcome, SteeringError> {
        let Some(record) = self.resolve(id_or_name)? else {
            return Ok(CancelOutcome::NotFound {
                reason: format!("No task found for \"{id_or_name}\"."),
            });
        };
        if !self.begin_send(&record.task_id) {
            return Ok(CancelOutcome::Noop {
                task_id: record.task_id.clone(),
                status: record.status,
                reason: format!(
                    "Task {} has a steering operation in progress.",
                    record.task_id
                ),
            });
        }
        let _lease = SendLease {
            active: &self.active_sends,
            task_id: record.task_id.clone(),
        };
        if let Some(expected) = options.expected_run_epoch
            && record.notification.run_epoch != expected
        {
            return Ok(stale_cancel(&record));
        }
        let expected_run_epoch = options.expected_run_epoch;
        let skip_abort = options.abort == CancelAbort::Skip;
        let destruction_cause = if skip_abort {
            DestroyCause::CancelWithoutAbort
        } else {
            DestroyCause::Cancel
        };
        let cancelled_payload = |previous: &str| {
            let mut payload = json!({ "previous_status": previous });
            if let Some(reason) = reason {
                payload["reason"] = json!(reason);
            }
            payload
        };
        if record.status == TaskStatus::Pending {
            let result = self.port.store.transition_expected_epoch(
                &record.task_id,
                &TaskTransition::Cancel {
                    timestamp: self.now_iso(),
                    error_message: reason.map(str::to_string),
                    run_stats: None,
                },
                expected_run_epoch,
            )?;
            let Some(result) = result else {
                let fresh = self.port.store.load(&record.task_id)?.ok_or_else(|| {
                    SteeringError::Store(crate::store::StoreError::NotFound(record.task_id.clone()))
                })?;
                return Ok(stale_cancel(&fresh));
            };
            if !result.applied {
                return Ok(CancelOutcome::Noop {
                    reason: format!(
                        "Task {} could not be cancelled from pending.",
                        record.task_id
                    ),
                    task_id: record.task_id,
                    status: result.record.status,
                });
            }
            (self.port.dequeue_pending)(&record.task_id);
            self.clear_persisted_queue(&record.task_id, None)?;
            self.event(&record.task_id, "cancelled", cancelled_payload("pending"))?;
            self.port
                .destruction
                .destroy_resident_task(&record.task_id, destruction_cause)?;
            return Ok(CancelOutcome::Cancelled {
                task_id: record.task_id,
                previous_status: TaskStatus::Pending,
            });
        }
        if !matches!(record.status, TaskStatus::Running | TaskStatus::Paused) {
            let reason_text = if record.status == TaskStatus::Cancelled {
                format!("Task {} is already cancelled.", record.task_id)
            } else {
                format!(
                    "Task {} is {}, not running.",
                    record.task_id,
                    record.status.as_str()
                )
            };
            return Ok(CancelOutcome::Noop {
                task_id: record.task_id,
                status: record.status,
                reason: reason_text,
            });
        }
        let reachable = (self.port.live_handle)(&record.task_id);
        if reachable.is_none() && is_host_session_record(&record) {
            return self.cancel_unhandled_host_session(&record, reason, expected_run_epoch);
        }
        let recovering = reachable
            .as_ref()
            .is_some_and(|handle| handle.transport_recovering());
        // The stop already waiting on this child's connection is the cancel; a repeat joins it.
        if record.cancel_requested.is_some() && recovering {
            return Ok(cancel_pending(&record));
        }
        if !skip_abort
            && recovering
            && let Some(reachable) =
                reachable.filter(|handle| handle.supports_stop_when_reachable())
        {
            return self.stop_when_reachable(&record, reachable, reason, expected_run_epoch);
        }
        let run_stats = (self.port.run_stats_snapshot)(&record.task_id);
        let result = self.port.store.transition_expected_epoch(
            &record.task_id,
            &TaskTransition::Cancel {
                timestamp: self.now_iso(),
                error_message: reason.map(str::to_string),
                run_stats,
            },
            expected_run_epoch,
        )?;
        let Some(result) = result else {
            let fresh = self.port.store.load(&record.task_id)?.ok_or_else(|| {
                SteeringError::Store(crate::store::StoreError::NotFound(record.task_id.clone()))
            })?;
            return Ok(stale_cancel(&fresh));
        };
        if !result.applied {
            return Ok(CancelOutcome::Noop {
                reason: format!(
                    "Task {} could not be cancelled from running.",
                    record.task_id
                ),
                task_id: record.task_id,
                status: result.record.status,
            });
        }
        let handle = (self.port.live_handle)(&record.task_id);
        // From here no transport recovery may bring the child back: a host that crashes before the stop
        // lands is reached again only to end the session (omo#9403).
        if let Some(handle) = handle.as_ref() {
            handle.mark_stopping();
        }
        // abort() is best-effort: a rejection must NOT skip the destruction that moves the record
        // OUT of resident, or it would leak a residency slot forever.
        if let Some(handle) = handle.as_ref().filter(|_| !skip_abort)
            && let Err(error) = handle.abort()
        {
            utils::logger::log(
                "senpi-task steering cancel abort rejected",
                Some(&json!({ "taskId": record.task_id, "error": error.to_string() })),
            );
        }
        self.event(
            &record.task_id,
            "cancelled",
            cancelled_payload(record.status.as_str()),
        )?;
        match handle {
            Some(handle) if skip_abort && !handle.has_terminate() => {
                self.destroy_after_settlement(handle, record.task_id.clone());
            }
            _ => self
                .port
                .destruction
                .destroy_resident_task(&record.task_id, destruction_cause)?,
        }
        Ok(CancelOutcome::Cancelled {
            task_id: record.task_id,
            previous_status: record.status,
        })
    }

    /// omo#9403: a child whose connection is down cannot be told to stop, and calling it cancelled would
    /// be false - it may still be running on its host. The stop waits on the handle (applied on the host
    /// before anything else once reachable, or the child ends when its connection never comes back), and
    /// only then is the record cancelled and the child torn down, which releases its lane.
    fn stop_when_reachable(
        &self,
        record: &TaskRecord,
        handle: Arc<dyn ManagedChildHandle>,
        reason: Option<&str>,
        expected: Option<i64>,
    ) -> Result<CancelOutcome, SteeringError> {
        // Durable first: a parent that shuts down or crashes before the stop lands leaves the cancel on the
        // record, and every revival finishes it instead of running the child again.
        let requested_at = self.now_iso();
        let mut moved: Option<CancelOutcome> = None;
        self.port.store.mutate(&record.task_id, |fresh| {
            if let Some(expected) = expected
                && fresh.notification.run_epoch != expected
            {
                moved = Some(stale_cancel(fresh));
                return fresh.clone();
            }
            TaskRecord {
                cancel_requested: Some(CancelRequest {
                    requested_at: requested_at.clone(),
                    reason: reason.map(str::to_string),
                }),
                ..fresh.clone()
            }
        })?;
        if let Some(moved) = moved {
            return Ok(moved);
        }
        if let Some(stop_requested) = &self.port.stop_requested {
            stop_requested(&record.task_id);
        }
        let mut payload = json!({ "unreachable": true });
        if let Some(reason) = reason {
            payload["reason"] = json!(reason);
        }
        self.event(&record.task_id, "cancel_requested", payload)?;
        // The pending stop is settled on every path, a failed record write included: the outcome tracker
        // waits on that settlement and ends the run as cancelled itself when this write did not land.
        let port = self.port.clone();
        let task_id = record.task_id.clone();
        let error_message = reason.map(str::to_string);
        let reason = reason.map(str::to_string);
        std::thread::spawn(move || {
            if let Err(error) = handle.stop_when_reachable() {
                utils::logger::log(
                    "senpi-task deferred cancel of an unreachable child failed",
                    Some(&json!({ "taskId": task_id, "error": error.to_string() })),
                );
            }
            let engine = SteeringEngine::new(port);
            if let Err(error) = engine.finish_stop(&task_id, error_message, reason) {
                utils::logger::log(
                    "senpi-task deferred cancel of an unreachable child failed",
                    Some(&json!({ "taskId": task_id, "error": error.to_string() })),
                );
            }
            if let Some(stop_settled) = &engine.port.stop_settled {
                stop_settled(&task_id);
            }
        });
        Ok(cancel_pending(record))
    }

    /// A resident child refused the revival prompt, so the new epoch never started and nothing tracks
    /// it. Leaving it running strands the record forever: a later send steers the child as if it were
    /// live and its outcome is never settled. Put the finished run back, fenced on the epoch this
    /// revival wrote and on the same rollback rule the cold path keeps - a stop accepted meanwhile owns
    /// the run's ending. Messages queued while the prompt was in flight are still owed to the child,
    /// so the current queue is kept (#12077).
    fn restore_refused_warm_revival(&self, terminal: &TaskRecord, revived: &TaskRecord) {
        let mut restored_run = false;
        let result = self.port.store.mutate(&terminal.task_id, |fresh| {
            if fresh.status != TaskStatus::Running
                || fresh.notification.run_epoch != revived.notification.run_epoch
                || fresh.host_pid != revived.host_pid
                || fresh.residency_state != ResidencyState::Resident
                || fresh.killed == Some(true)
                || accepted_stop_owns_run(fresh)
            {
                return fresh.clone();
            }
            restored_run = true;
            let mut restored = terminal.clone();
            restored.pending_steering = fresh.pending_steering.clone();
            restored.updated_at = self.now_iso();
            // The undone epoch was issued (the revived event names it), so it is burnt exactly as the
            // cold rollback burns it.
            burn_undone_run(restored, fresh)
        });
        match result {
            // The event is written only once the finished run is really back, so the log never says
            // "refused" about a record that was not restored.
            Ok(_) if restored_run => {
                if let Err(error) = self.event(
                    &terminal.task_id,
                    "revived_refused",
                    json!({ "run_epoch": revived.notification.run_epoch }),
                ) {
                    utils::logger::log(
                        "senpi-task warm revival refused event failed",
                        Some(&json!({ "taskId": terminal.task_id, "error": error.to_string() })),
                    );
                }
            }
            Ok(_) => utils::logger::log(
                "senpi-task warm revival restore skipped: the record moved on",
                Some(&json!({ "taskId": terminal.task_id })),
            ),
            Err(error) => utils::logger::log(
                "senpi-task warm revival restore failed",
                Some(&json!({ "taskId": terminal.task_id, "error": error.to_string() })),
            ),
        }
    }

    /// Durable marker for a revival prompt whose delivery could not be confirmed: the child may be
    /// running it, so no later send replays it implicitly. Fenced on the epoch this revival wrote.
    /// The marker is re-read before the caller reports `Uncertain`: a marker that did not persist is
    /// an error, never a silent no-op a retry would replay.
    fn mark_uncertain_delivery(
        &self,
        task_id: &str,
        run_epoch: i64,
        message: &str,
    ) -> Result<(), SteeringError> {
        let sha = message_sha256(message);
        let mut run_moved_on = false;
        self.port.store.mutate(task_id, |fresh| {
            if fresh.status != TaskStatus::Running || fresh.notification.run_epoch != run_epoch {
                run_moved_on = true;
                return fresh.clone();
            }
            TaskRecord {
                revive_delivery_uncertain: Some(ReviveDeliveryUncertainty {
                    run_epoch: run_epoch as f64,
                    message_sha256: sha.clone(),
                }),
                ..fresh.clone()
            }
        })?;
        // A stop or cancel that ended this run while the prompt was in flight leaves nothing to
        // fence: the prompt may still have reached the child, so the delivery stays uncertain and
        // is reported as such, only without a marker.
        if run_moved_on {
            self.log_uncertain_event(task_id, run_epoch, &sha, false);
            return Ok(());
        }
        let durable = self
            .try_load(task_id)
            .and_then(|record| record.revive_delivery_uncertain)
            .is_some_and(|marker| {
                marker.run_epoch as i64 == run_epoch && marker.message_sha256 == sha
            });
        if !durable {
            return Err(SteeringError::Store(
                crate::store::StoreError::TransitionRefused(format!(
                    "uncertainty marker for {task_id} did not persist; the delivery is not reported"
                )),
            ));
        }
        self.log_uncertain_event(task_id, run_epoch, &sha, true);
        Ok(())
    }

    /// The marker is already durable when this runs, so a failed event write is logged, never
    /// promoted into an error that would mask the typed Uncertain outcome.
    fn log_uncertain_event(&self, task_id: &str, run_epoch: i64, sha: &str, marker: bool) {
        let mut payload = json!({ "run_epoch": run_epoch, "message_sha256": sha });
        if !marker {
            payload["marker"] = json!(false);
        }
        if let Err(error) = self.event(task_id, "revive_delivery_uncertain", payload) {
            utils::logger::log(
                "senpi-task revive_delivery_uncertain event failed",
                Some(&json!({ "taskId": task_id, "error": error.to_string() })),
            );
        }
    }

    /// Resolves the marker only when the acknowledged payload is the one it fences: same epoch and
    /// same sha256. An ack of a different message proves nothing about the owed prompt. A failed
    /// write is returned, never reported as a successful acknowledgement.
    fn clear_uncertainty_after_ack(
        &self,
        task_id: &str,
        run_epoch: i64,
        message: &str,
    ) -> Result<(), SteeringError> {
        let sha = message_sha256(message);
        self.port.store.mutate(task_id, |fresh| {
            if fresh.notification.run_epoch != run_epoch
                || fresh
                    .revive_delivery_uncertain
                    .as_ref()
                    .is_none_or(|marker| {
                        marker.run_epoch as i64 != run_epoch || marker.message_sha256 != sha
                    })
            {
                return fresh.clone();
            }
            TaskRecord {
                revive_delivery_uncertain: None,
                ..fresh.clone()
            }
        })?;
        Ok(())
    }

    /// The `finish` step of the deferred stop: cancel the record, then tear the child down.
    fn finish_stop(
        &self,
        task_id: &str,
        error_message: Option<String>,
        reason: Option<String>,
    ) -> Result<(), SteeringError> {
        let previous_status = self
            .port
            .store
            .load(task_id)?
            .map(|record| record.status)
            .unwrap_or(TaskStatus::Running);
        let run_stats = (self.port.run_stats_snapshot)(task_id);
        let result = self.port.store.transition(
            task_id,
            &TaskTransition::Cancel {
                timestamp: self.now_iso(),
                error_message,
                run_stats,
            },
        )?;
        if result.applied {
            self.clear_persisted_queue(task_id, None)?;
            let mut payload = json!({ "previous_status": previous_status.as_str() });
            if let Some(reason) = reason {
                payload["reason"] = json!(reason);
            }
            self.event(task_id, "cancelled", payload)?;
        }
        self.port
            .destruction
            .destroy_resident_task(task_id, DestroyCause::Cancel)?;
        Ok(())
    }

    /// Lets an in-process child reach its exact outcome boundary before lifecycle disposes it.
    fn destroy_after_settlement(&self, handle: Arc<dyn ManagedChildHandle>, task_id: String) {
        let destruction = Arc::clone(&self.port.destruction);
        #[cfg(test)]
        crate::manager::outcome::test_barrier::grant_spawned();
        std::thread::spawn(move || {
            #[cfg(test)]
            let _done = crate::manager::outcome::test_barrier::GrantDone;
            handle.wait_for_outcome();
            if let Err(error) =
                destruction.destroy_resident_task(&task_id, DestroyCause::CancelWithoutAbort)
            {
                utils::logger::log(
                    "senpi-task deferred cancel destruction rejected",
                    Some(&json!({ "taskId": task_id, "error": error.to_string() })),
                );
            }
        });
    }
}

fn cancel_pending(record: &TaskRecord) -> CancelOutcome {
    CancelOutcome::CancelPending {
        task_id: record.task_id.clone(),
        previous_status: record.status,
        reason: CANCEL_PENDING_REASON.to_string(),
    }
}

fn one_shot_policy_denial(record: &TaskRecord) -> Option<SendOutcome> {
    let agent_type = record.agent_type.as_deref()?;
    let policy = interaction_policy_for_agent(agent_type).filter(|policy| policy.one_shot)?;
    Some(SendOutcome::OneShotAgent {
        task_id: record.task_id.clone(),
        agent: agent_type.to_string(),
        message: policy.send_denial_reminder.to_string(),
    })
}

/// An isolated child's checkout is captured, merged and removed when its run ends. A child that worked on after that
/// would write where nobody looks, under a record that says its changes were applied (#17825).
pub(crate) fn closed_isolation_denial(record: &TaskRecord, settling: bool) -> Option<SendOutcome> {
    let isolation = record.isolation.as_ref()?;
    let open = matches!(
        record.status,
        TaskStatus::Pending | TaskStatus::Running | TaskStatus::Paused
    );
    if open && !settling && isolation.merge_result.is_none() {
        return None;
    }
    Some(SendOutcome::NotContinuable {
        task_id: record.task_id.clone(),
        reason: format!(
            "isolated_not_revivable: Task {} worked in a separate checkout that was closed when the task ended, so nothing was sent. Read its result with task_output and start a new task for further work.",
            record.task_id
        ),
        suggestion: TASK_OUTPUT_SUGGESTION.to_string(),
    })
}

fn scope_denied(record: &TaskRecord, input: &SendInput) -> Option<SendOutcome> {
    if input.all_scope {
        return None;
    }
    let caller = input.caller_session_id.as_deref()?;
    if caller == record.parent_session_id || caller == record.root_session_id {
        return None;
    }
    Some(SendOutcome::ScopeDenied {
        task_id: record.task_id.clone(),
        owning_session_id: record.parent_session_id.clone(),
        reason: format!(
            "Task {} belongs to session {}; pass all_scope to send across sessions.",
            record.task_id, record.parent_session_id
        ),
    })
}

fn not_continuable_reason(record: &TaskRecord) -> String {
    let id = &record.task_id;
    match record.residency_state {
        ResidencyState::PersistedOnly | ResidencyState::RpcDetached => {
            format!("Task {id} is suspended - resumes when its session is resumed.")
        }
        ResidencyState::Disposed => {
            format!("Task {id} was disposed and can no longer be continued.")
        }
        ResidencyState::Evicted => {
            format!("Task {id} was evicted from residency and can no longer be continued.")
        }
        ResidencyState::Resident => format!(
            "Task {id} is {} and can no longer be continued.",
            record.status.as_str()
        ),
    }
}

fn fold_prior_runs_cost(record: &TaskRecord) -> Option<f64> {
    let finished = record
        .run_stats
        .as_ref()
        .filter(|stats| {
            matches!(
                stats.cost_status,
                Some(
                    crate::state::CostReportStatus::Reported
                        | crate::state::CostReportStatus::Partial
                )
            )
        })
        .and_then(|stats| stats.cost_usd)
        .filter(|cost| cost.is_finite() && *cost > 0.0)
        .unwrap_or(0.0);
    let total = record.prior_runs_cost_usd.unwrap_or(0.0) + finished;
    (total > 0.0).then_some(total)
}

/// sha256 hex of a message, the durable identity an uncertain revival batch is fenced on.
pub(crate) fn message_sha256(message: &str) -> String {
    format!("{:x}", Sha256::digest(message.as_bytes()))
}

/// run_stats describes the FINISHED run, so it is dropped with the terminal fields.
pub(super) fn build_revived(record: &TaskRecord, timestamp: String) -> TaskRecord {
    let mut revived = record.clone();
    revived.final_response = None;
    revived.error_message = None;
    revived.prior_runs_cost_usd = fold_prior_runs_cost(record);
    revived.run_stats = None;
    revived.failure_kind = None;
    revived.failure_reason = None;
    revived.awaiting_input = None;
    revived.provisional_exit = None;
    // A new run replaces any marker an earlier epoch left: that prompt belonged to the ended run.
    revived.revive_delivery_uncertain = None;
    revived.status = TaskStatus::Running;
    revived.residency_state = ResidencyState::Resident;
    revived.updated_at = timestamp;
    revived.notification.run_epoch = next_run_epoch(record);
    revived.run_start_epoch = revived.notification.run_epoch;
    revived
}
