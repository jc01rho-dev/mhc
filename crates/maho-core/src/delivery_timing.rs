//! Port of senpi packages/coding-agent/src/core/delivery-timing.ts (senpi#8704): under
//! `<PREFIX>_DELIVERY_TIMING=1`, one stderr line when a wait on an external delivery's path starts and one with its
//! duration when it ends. A line names the wait only, never a session, delivery, request or provider.

use std::future::Future;
use std::io::Write;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Instant;

use maho_agent::types::AgentEvent;
use maho_ai::utils::retry::RetryCallbacks;
use maho_ext_api::AgentSessionEvent;

use crate::retry_wait::is_rate_limited;

/// Records held for a stalled reader, the one being written included; later ones are dropped.
const PENDING_RECORDS: usize = 64;

/// An admission step of the turn an external delivery starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryGate {
    PrePrompt,
    BeforeAgentStart,
    Final,
}

impl DeliveryGate {
    fn name(self) -> &'static str {
        match self {
            Self::PrePrompt => "pre_prompt",
            Self::BeforeAgentStart => "before_agent_start",
            Self::Final => "final",
        }
    }
}

/// Work timed only while a gate runs it, and named after that gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOperation {
    Compact,
    SummaryHistory,
    SummaryPrefix,
    SummaryExtension,
    SummaryRemote,
    WarmWait,
    RetryWait,
    RateLimitWait,
}

impl DeliveryOperation {
    fn name(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::SummaryHistory => "summary_history",
            Self::SummaryPrefix => "summary_prefix",
            Self::SummaryExtension => "summary_extension",
            Self::SummaryRemote => "summary_remote",
            Self::WarmWait => "warm_wait",
            Self::RetryWait => "retry_wait",
            Self::RateLimitWait => "rate_limit_wait",
        }
    }
}

/// A wait of the delivery path outside every gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryPhase {
    ExistingWork,
    Persist,
    ReconcileWait,
    ReconcilePass,
}

impl DeliveryPhase {
    fn name(self) -> &'static str {
        match self {
            Self::ExistingWork => "existing_work",
            Self::Persist => "persist",
            Self::ReconcileWait => "reconcile_wait",
            Self::ReconcilePass => "reconcile_pass",
        }
    }
}

tokio::task_local! {
    /// The gate this task is in: two compactions of one turn report the same public reason. Detached work leaves
    /// the task, and so the gate, when it is spawned.
    static CURRENT_GATE: DeliveryGate;
}

/// A started wait. Dropping it writes the finish line, so a cancelled or failed wait is closed too.
#[derive(Debug)]
#[must_use = "dropping the timer ends the wait"]
pub struct DeliveryTimer {
    wait: String,
    started: Instant,
}

impl DeliveryTimer {
    fn start(wait: String) -> Self {
        let started = Instant::now();
        write_record(format!("senpi delivery-timing {wait} start\n"));
        Self { wait, started }
    }
}

impl Drop for DeliveryTimer {
    fn drop(&mut self) {
        let elapsed_ms = self.started.elapsed().as_secs_f64() * 1000.0;
        write_record(format!(
            "senpi delivery-timing {} finish {elapsed_ms:.3}ms\n",
            self.wait
        ));
    }
}

/// The records' own writer thread: a stalled stderr reader blocks it, never the session. It writes the process
/// stderr itself, not the supervised stream that prefixes every line with the time and the process identity.
static RECORDS: LazyLock<Option<SyncSender<String>>> = LazyLock::new(|| {
    let (records, pending) = sync_channel::<String>(PENDING_RECORDS - 1);
    std::thread::Builder::new()
        .name("delivery-timing".to_owned())
        .spawn(move || {
            while let Ok(record) = pending.recv() {
                if std::io::stderr().write_all(record.as_bytes()).is_err() {
                    // A broken pipe loses what waited for it; it never reaches the delivery.
                    while pending.try_recv().is_ok() {}
                }
            }
        })
        .is_ok()
        .then_some(records)
});

fn write_record(record: String) {
    if let Some(records) = RECORDS.as_ref() {
        // Full means a stalled reader: the record is diagnostic and is dropped.
        let _dropped = records.try_send(record);
    }
}

fn enabled() -> bool {
    crate::brand::env_value("DELIVERY_TIMING", &crate::config::current_env()).as_deref()
        == Some("1")
}

pub fn begin_delivery_phase(phase: DeliveryPhase) -> Option<DeliveryTimer> {
    enabled().then(|| DeliveryTimer::start(phase.name().to_owned()))
}

/// Runs `run` as `gate` of a delivery's turn; any other turn runs it untimed.
pub async fn delivery_gate<F: Future>(delivery: bool, gate: DeliveryGate, run: F) -> F::Output {
    if !delivery || !enabled() {
        return run.await;
    }
    let _timer = DeliveryTimer::start(gate.name().to_owned());
    CURRENT_GATE.scope(gate, run).await
}

pub fn begin_delivery_operation(operation: DeliveryOperation) -> Option<DeliveryTimer> {
    CURRENT_GATE
        .try_with(|gate| DeliveryTimer::start(format!("{}.{}", gate.name(), operation.name())))
        .ok()
}

fn set_wait(wait: &Mutex<Option<DeliveryTimer>>, timer: Option<DeliveryTimer>) {
    *wait.lock().unwrap_or_else(PoisonError::into_inner) = timer;
}

/// `callbacks` with each summary backoff timed, an abort during it included; `None` outside a gate, where the
/// caller keeps its own callbacks.
pub fn observe_summary_retries<'a>(
    callbacks: Option<&'a RetryCallbacks<'a>>,
) -> Option<RetryCallbacks<'a>> {
    CURRENT_GATE.try_with(|_| ()).ok()?;
    let wait = Arc::new(Mutex::new(None::<DeliveryTimer>));
    let scheduled = wait.clone();
    let attempted = wait.clone();
    Some(RetryCallbacks {
        on_retry_scheduled: Some(Box::new(move |attempt, max_attempts, delay_ms, error| {
            let operation = if is_rate_limited(error) {
                DeliveryOperation::RateLimitWait
            } else {
                DeliveryOperation::RetryWait
            };
            set_wait(&scheduled, begin_delivery_operation(operation));
            if let Some(callback) = callbacks.and_then(|own| own.on_retry_scheduled.as_ref()) {
                callback(attempt, max_attempts, delay_ms, error);
            }
        })),
        on_retry_attempt_start: Some(Box::new(move || {
            set_wait(&attempted, None);
            if let Some(callback) = callbacks.and_then(|own| own.on_retry_attempt_start.as_ref()) {
                callback();
            }
        })),
        on_retry_finished: Some(Box::new(move |success, attempt, error| {
            set_wait(&wait, None);
            if let Some(callback) = callbacks.and_then(|own| own.on_retry_finished.as_ref()) {
                callback(success, attempt, error);
            }
        })),
    })
}

/// senpi `providerWait`: a session's auto-retry backoff between a failed provider request and its retry, a
/// rate-limit wait named apart from any other. Fed every session event.
#[derive(Debug, Default)]
pub(crate) struct ProviderWait(Option<DeliveryTimer>);

impl ProviderWait {
    pub(crate) fn observe(&mut self, event: &AgentSessionEvent) {
        match event {
            AgentSessionEvent::AutoRetryStart { error_message, .. } => {
                self.0 = None;
                self.0 = enabled().then(|| {
                    DeliveryTimer::start(
                        if is_rate_limited(error_message) {
                            "provider.rate_limit_wait"
                        } else {
                            "provider.retry_wait"
                        }
                        .to_owned(),
                    )
                });
            }
            AgentSessionEvent::Agent(AgentEvent::AgentStart)
            | AgentSessionEvent::AutoRetryEnd { .. } => self.0 = None,
            _ => {}
        }
    }
}

#[cfg(test)]
#[path = "delivery_timing_tests.rs"]
pub(crate) mod tests;
