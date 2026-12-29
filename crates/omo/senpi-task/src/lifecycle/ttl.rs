//! TTL expiry sweep (`lifecycle/ttl.ts`): two-phase tombstone then expunge.

use std::collections::HashMap;
use std::path::Path;

use super::context::{LifecycleContext, is_terminal};
use super::destroy::destroy_resident_task;
use super::errors::LifecycleError;
use super::port::DestroyCause;
use super::types::CleanupResult;
use crate::isolation::owes_isolated_work;
use crate::state::{ResidencyState, TaskRecord, TaskStatus};
use crate::store::TombstoneResult;

pub fn cleanup_expired_records(
    context: &LifecycleContext,
) -> Result<CleanupResult, LifecycleError> {
    let mut result = CleanupResult::default();
    for task_id in context.store.list_expunging()? {
        // An unreadable tombstone cannot name a reservation; still complete its deletion.
        let record = match context.store.load_tombstone(&task_id) {
            Ok(record) => record,
            Err(error) => {
                utils::logger::log(
                    "senpi-task ignored an unreadable TTL tombstone during expunge recovery",
                    Some(&serde_json::json!({ "taskId": task_id, "error": error.to_string() })),
                );
                None
            }
        };
        if complete_expired_record(context, &task_id, record.as_ref())? {
            result.deleted.push(task_id);
        } else {
            result.retained.push(task_id);
        }
    }

    let cutoff = (context.now)() - context.config.ttl_ms;
    let mut owner_liveness: HashMap<i64, bool> = HashMap::new();
    for record in context.store.list()?.records {
        // Put back above.
        if has_id(&result.retained, &record.task_id) {
            continue;
        }
        if should_retain(context, &record, cutoff, &mut owner_liveness) {
            result.retained.push(record.task_id);
            continue;
        }
        let outcome = context
            .store
            .tombstone_if_expired(&record.task_id, &mut |fresh| {
                should_retain(context, fresh, cutoff, &mut HashMap::new())
            })?;
        let TombstoneResult::Tombstoned(tombstoned) = outcome else {
            result.retained.push(record.task_id);
            continue;
        };
        let orphan_pid = if tombstoned.execution_mode == "process" {
            tombstoned.pid
        } else {
            None
        };
        if let Some(pid) = orphan_pid
            && context.signaller.is_alive(pid)
        {
            destroy_resident_task(context, &record.task_id, DestroyCause::Ttl, Some(pid))?;
        }
        if complete_expired_record(context, &record.task_id, Some(&tombstoned))? {
            result.deleted.push(record.task_id);
        } else {
            result.retained.push(record.task_id);
        }
    }
    Ok(result)
}

fn has_id(ids: &[String], task_id: &str) -> bool {
    ids.iter().any(|id| id == task_id)
}

/// Deletes a tombstoned record and the clone of its finished child. The record is the only proof that its clone is
/// finished: once it is gone the startup sweep reads a daemon-hosted owner as unknown forever. So the clone goes first,
/// or the record is put back and `false` is returned.
fn complete_expired_record(
    context: &LifecycleContext,
    task_id: &str,
    record: Option<&TaskRecord>,
) -> Result<bool, LifecycleError> {
    if let Some(record) = record
        && let Some(isolation) = record.isolation.as_ref()
    {
        // A sweep that died, or an older version, may have begun to expire a record that must stay.
        if holds_only_copy(record) {
            context.store.restore_expunging(task_id)?;
            return Ok(false);
        }
        if let Some(runtime) = context.isolation.as_deref()
            && let Err(error) = runtime.reclaim(Path::new(&isolation.spec.base_dir), task_id)
        {
            utils::logger::log(
                "senpi-task TTL kept a record whose isolation clone could not be removed",
                Some(&serde_json::json!({ "taskId": task_id, "error": error.to_string() })),
            );
            context.store.restore_expunging(task_id)?;
            return Ok(false);
        }
    }
    context.store.complete_expunge(task_id)?;
    if let Some(record) = record {
        crate::manager::names::release_deleted_task_name(context.store.state_dir(), record);
    }
    Ok(true)
}

/// The clone of a finished task whose work was never captured is that work's only copy, and the record is what names
/// it. Removing the clone by hand lets the record expire.
fn holds_only_copy(record: &TaskRecord) -> bool {
    record.isolation.as_ref().is_some_and(|isolation| {
        let renamed_aside = isolation
            .merge_result
            .as_ref()
            .and_then(|merge| merge.retained_dir.as_deref());
        owes_isolated_work(record, &|candidate| is_terminal(candidate.status))
            && (Path::new(&isolation.spec.base_dir)
                .join(isolation_core::OWNER_FILE)
                .exists()
                || renamed_aside.is_some_and(|dir| Path::new(dir).exists()))
    })
}

fn should_retain(
    context: &LifecycleContext,
    record: &TaskRecord,
    cutoff: i64,
    owner_liveness: &mut HashMap<i64, bool>,
) -> bool {
    // Cheapest checks first: a live record is retained without a registry lookup or pid probe.
    if !is_terminal(record.status) || context.registry.get(&record.task_id).is_some() {
        return true;
    }
    if has_live_host_claim(context, record, owner_liveness) {
        return true;
    }
    // An unparsable timestamp compares like NaN in TS: never "newer than the cutoff".
    if parse_iso_ms(&record.updated_at).is_some_and(|updated| updated > cutoff) {
        return true;
    }
    if holds_only_copy(record) || has_undelivered_terminal_notification(record) {
        return true;
    }
    if record.status == TaskStatus::Lost && record.execution_mode == "process" {
        return record.pid.is_none_or(|pid| context.signaller.is_alive(pid));
    }
    false
}

fn has_live_host_claim(
    context: &LifecycleContext,
    record: &TaskRecord,
    owner_liveness: &mut HashMap<i64, bool>,
) -> bool {
    record.residency_state == ResidencyState::Resident
        && record.host_pid.is_some_and(|pid| {
            *owner_liveness
                .entry(pid)
                .or_insert_with(|| context.signaller.is_alive(pid))
                && !crate::lifecycle::owner_process::claimed_start_differs(
                    context.owner_processes.as_ref(),
                    record,
                )
        })
}

fn has_undelivered_terminal_notification(record: &TaskRecord) -> bool {
    let notification = &record.notification;
    if notification.notified_epoch >= notification.run_epoch {
        return false;
    }
    record.notify_on_terminal || notification.notification_failed_epoch.is_some()
}

pub(crate) fn parse_iso_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.timestamp_millis())
}
