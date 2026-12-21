use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::{DestroyCause, LifecycleContext, LifecycleError};
use crate::state::{TaskRecord, TaskStatus, TaskTransition};
use crate::store::PersistedTaskEvent;
use crate::tools::control::cancel::with_dropped_steering_notice;
use serde_json::json;

pub fn is_suspension_expiry(record: &TaskRecord) -> bool {
    record.killed == Some(true)
        && (record.failure_kind.as_deref() == Some("suspended_unresumable")
            || (record.failure_kind.as_deref() == Some("session_unavailable")
                && record
                    .error_message
                    .as_deref()
                    .is_some_and(|s| s.starts_with("suspended_unresumable:"))))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopRetry {
    pub token: String,
    pub epoch: i64,
    pub attempt: usize,
    pub retry_at: i64,
}

#[derive(Default)]
struct StopRetryState {
    retries: HashMap<String, StopRetry>,
    in_flight: HashSet<String>,
    disposed: bool,
}

#[derive(Default)]
pub struct StopRetryLedger {
    state: Mutex<StopRetryState>,
}

struct ExpiryGuard<'a> {
    ledger: &'a StopRetryLedger,
    task_id: &'a str,
}

impl Drop for ExpiryGuard<'_> {
    fn drop(&mut self) {
        self.ledger.lock().in_flight.remove(self.task_id);
    }
}

fn holds_stop_retry(
    context: &LifecycleContext,
    record: Option<&TaskRecord>,
    retry: &StopRetry,
) -> bool {
    record.is_some_and(|record| {
        record.residency_claim.as_deref() == Some(retry.token.as_str())
            && record.notification.run_epoch == retry.epoch
            && record.host_pid == Some(context.host_pid)
            && matches!(record.status, TaskStatus::Pending | TaskStatus::Running)
    })
}

pub fn stop_retry_ledger(context: &LifecycleContext) -> Arc<StopRetryLedger> {
    Arc::clone(&context.stop_retries)
}

pub fn dispose_stop_retries(context: &LifecycleContext) {
    let mut state = context.stop_retries.lock();
    state.disposed = true;
    state.retries.clear();
}

impl StopRetryLedger {
    fn lock(&self) -> MutexGuard<'_, StopRetryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn begin<'a>(&'a self, task_id: &'a str) -> Option<ExpiryGuard<'a>> {
        let mut state = self.lock();
        if state.disposed || !state.in_flight.insert(task_id.to_string()) {
            return None;
        }
        Some(ExpiryGuard {
            ledger: self,
            task_id,
        })
    }

    pub fn token(&self, task_id: &str) -> Option<String> {
        self.lock()
            .retries
            .get(task_id)
            .map(|retry| retry.token.clone())
    }

    pub fn get(&self, task_id: &str) -> Option<StopRetry> {
        self.lock().retries.get(task_id).cloned()
    }

    pub fn has(&self, task_id: &str) -> bool {
        self.lock().retries.contains_key(task_id)
    }

    pub fn is_empty(&self) -> bool {
        self.lock().retries.is_empty()
    }

    pub fn tracked(&self) -> HashMap<String, StopRetry> {
        self.lock().retries.clone()
    }

    pub fn insert(&self, task_id: String, retry: StopRetry) -> bool {
        let mut state = self.lock();
        if state.disposed {
            return false;
        }
        state.retries.insert(task_id, retry);
        true
    }

    pub fn remove(&self, task_id: &str) {
        self.lock().retries.remove(task_id);
    }

    fn remove_if_same(&self, task_id: &str, observed: &StopRetry) {
        let mut state = self.lock();
        if state.retries.get(task_id) == Some(observed) {
            state.retries.remove(task_id);
        }
    }

    pub fn release_obsolete_since(
        &self,
        context: &LifecycleContext,
        tracked: &HashMap<String, StopRetry>,
        records: &[TaskRecord],
    ) {
        if tracked.is_empty() {
            return;
        }
        let mut state = self.lock();
        let mut missing = tracked.clone();
        for record in records {
            let Some(old) = tracked.get(&record.task_id) else {
                continue;
            };
            missing.remove(&record.task_id);
            if state.retries.get(&record.task_id) == Some(old)
                && !holds_stop_retry(context, Some(record), old)
            {
                state.retries.remove(&record.task_id);
            }
        }
        for (id, old) in missing {
            if state.retries.get(&id) == Some(&old) {
                state.retries.remove(&id);
            }
        }
    }

    pub fn finish_attempt(&self, task_id: &str, now: i64, backoff: &[u64]) {
        let mut state = self.lock();
        if let Some(retry) = state.retries.get_mut(task_id) {
            let delay = backoff
                .get(retry.attempt.min(backoff.len().saturating_sub(1)))
                .copied()
                .unwrap_or(300_000);
            retry.retry_at = now.saturating_add(i64::try_from(delay).unwrap_or(i64::MAX));
            retry.attempt = retry.attempt.saturating_add(1);
        }
    }
}

pub fn expire_suspended_child(
    context: &LifecycleContext,
    observed: &TaskRecord,
    parent_live: &dyn Fn() -> bool,
) -> Result<(), LifecycleError> {
    let ledger = stop_retry_ledger(context);
    let Some(_guard) = ledger.begin(&observed.task_id) else {
        return Ok(());
    };
    let outcome = expire_once(context, observed, parent_live);
    if let Some(retry) = ledger.get(&observed.task_id) {
        match context.store.load(&observed.task_id) {
            Ok(fresh) if !holds_stop_retry(context, fresh.as_ref(), &retry) => {
                ledger.remove_if_same(&observed.task_id, &retry);
            }
            Ok(_) => {}
            Err(error) => utils::logger::log(
                "senpi-task stop retry ownership check failed",
                Some(&json!({"taskId": observed.task_id, "error": error.to_string()})),
            ),
        }
    }
    outcome
}

fn expire_once(
    context: &LifecycleContext,
    observed: &TaskRecord,
    parent_live: &dyn Fn() -> bool,
) -> Result<(), LifecycleError> {
    let retries = stop_retry_ledger(context);
    let previous = retries.get(&observed.task_id);
    let retry = previous.filter(|r| holds_stop_retry(context, Some(observed), r));
    if let Some(retry) = &retry {
        if (context.now)() < retry.retry_at {
            return Ok(());
        }
    }
    let token = retry
        .as_ref()
        .map(|r| r.token.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let cause = observed
        .revival_deferred_reason
        .clone()
        .or_else(|| {
            observed.suspension_reason.map(|r| {
                serde_json::to_value(r)
                    .expect("reason")
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
        })
        .unwrap_or_else(|| "parent session restarted".into());
    let reason = observed
        .error_message
        .as_deref()
        .filter(|message| message.starts_with("suspended_unresumable:"))
        .map_or_else(|| format!("suspended_unresumable:{cause}"), str::to_string);
    let mut claimed = false;
    let record = if retry.is_none() {
        context.store.mutate(&observed.task_id, &mut |fresh| {
            if !parent_live()
                || !matches!(fresh.status, TaskStatus::Pending | TaskStatus::Running)
                || fresh.notification.run_epoch != observed.notification.run_epoch
                || fresh.residency_claim != observed.residency_claim
                || fresh.cancel_requested.is_some()
                || (fresh.killed == Some(true) && !is_suspension_expiry(fresh))
                || (fresh.residency_state == crate::state::ResidencyState::Resident
                    && fresh.suspension_reason.is_none()
                    && fresh.recovery_deadline_at.is_none()
                    && !is_suspension_expiry(fresh))
            {
                return fresh.clone();
            }
            claimed = true;
            let mut next = fresh.clone();
            next.killed = Some(true);
            next.failure_kind = Some("suspended_unresumable".into());
            next.error_message = Some(reason.clone());
            next.host_pid = Some(context.host_pid);
            next.residency_claim = Some(token.clone());
            next
        })?
    } else {
        context.store.load(&observed.task_id)?
    };
    let record = record.filter(|r| {
        (claimed || retry.is_some())
            && parent_live()
            && r.residency_claim.as_deref() == Some(token.as_str())
            && r.host_pid == Some(context.host_pid)
            && r.notification.run_epoch == observed.notification.run_epoch
            && matches!(r.status, TaskStatus::Pending | TaskStatus::Running)
    });
    let Some(record) = record else {
        return Ok(());
    };
    if claimed {
        context.store.append_event(
            &record.task_id,
            &PersistedTaskEvent {
                event_type: "live_parent_expiry_claimed".into(),
                payload: json!({"cause": cause}),
            },
        )?;
    }
    let mut pending = retry.clone().unwrap_or(StopRetry {
        token: token.clone(),
        epoch: record.notification.run_epoch,
        attempt: 0,
        retry_at: 0,
    });
    pending.retry_at = i64::MAX;
    if !retries.insert(record.task_id.clone(), pending) {
        return Ok(());
    }
    let attempt_result = attempt_stop(context, &record);
    retries.finish_attempt(
        &record.task_id,
        (context.now)(),
        &context.host_retry.deferred_retry_backoff_ms,
    );
    let closed = attempt_result?;
    if !closed {
        return Ok(());
    }
    let mut undelivered = 0;
    let mut owned = false;
    context.store.mutate(&record.task_id, &mut |fresh| {
        if fresh.residency_claim.as_deref() != Some(&token)
            || fresh.notification.run_epoch != record.notification.run_epoch
            || !matches!(fresh.status, TaskStatus::Pending | TaskStatus::Running)
        {
            return fresh.clone();
        }
        owned = true;
        let mut next = fresh.clone();
        undelivered = next.pending_steering.take().map_or(0, |q| q.len());
        next
    })?;
    if !owned {
        return Ok(());
    }
    let message = with_dropped_steering_notice(&reason, undelivered);
    if undelivered > 0 {
        context.store.append_event(
            &record.task_id,
            &PersistedTaskEvent {
                event_type: "steer_dropped".into(),
                payload: json!({"count": undelivered, "reason": "target_gone"}),
            },
        )?;
    }
    (context.dequeue_pending)(&record.task_id);
    context.store.transition(
        &record.task_id,
        &TaskTransition::Dispose {
            timestamp: context.now_iso(),
        },
    )?;
    let result = context.store.transition(
        &record.task_id,
        &TaskTransition::Fail {
            timestamp: context.now_iso(),
            error_message: message,
            killed: true,
            run_stats: None,
        },
    )?;
    context.registry.forget(&record.task_id);
    retries.remove(&record.task_id);
    if result.applied {
        context.store.append_event(
            &record.task_id,
            &PersistedTaskEvent {
                event_type: "suspended_unresumable".into(),
                payload: json!({"cause": cause, "confirmed_stop": true, "undelivered_messages": undelivered}),
            },
        )?;
    }
    Ok(())
}

fn attempt_stop(context: &LifecycleContext, record: &TaskRecord) -> Result<bool, LifecycleError> {
    if record.execution_mode == "process"
        && !super::host_session::is_host_session_record(record)
        && let Some(pid) = record.pid
        && !super::destroy::term_then_kill(context, &record.task_id, pid)?
    {
        return Ok(false);
    }
    if let Some(host) = record.host_session.as_ref() {
        let cwd = super::destroy::spawn_spec_cwd(&record);
        if super::host_session_close::close_host_session(
            context,
            &record.task_id,
            host,
            cwd.as_deref(),
        ) != super::host_session_close::HostSessionCloseOutcome::Closed
        {
            return Ok(false);
        }
    }
    super::destroy::destroy_resident_task(
        context,
        &record.task_id,
        DestroyCause::CancelWithoutAbort,
        None,
    )?;
    Ok(true)
}
