//! Port of senpi `packages/agent/src/transport-silence.ts`.
//!
//! Transport-silence bound for one provider request (senpi#4608). Routes that keep a thinking
//! request alive do not go a minute without bytes, so a request that receives none for the
//! bound is dead and ends with a retryable stall. Every route reports a visible wait once
//! bytes have stopped for [`TRANSPORT_SILENCE_NOTICE_MS`], and clears it with the next byte
//! or the end of the request.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::time::Instant;

/// How long without bytes before the provider wait is shown (senpi#4608).
pub const TRANSPORT_SILENCE_NOTICE_MS: u64 = 15_000;

/// A provider request that received no bytes at all for the bound. The wording keeps
/// "timed out" so the retryable-error classifier treats it like the other stream bounds.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "Provider transport went silent and timed out after {timeout_ms}ms (raise transportSilenceTimeoutMs: retry.provider.transportSilenceTimeoutMs in senpi settings; 0 disables)"
)]
pub struct StreamTransportSilentError {
    pub timeout_ms: u64,
}

/// The `name` a `StreamTransportSilentError` carries as an abort-signal reason; the error itself
/// rides along as the reason's payload.
pub const STREAM_TRANSPORT_SILENT_ERROR_NAME: &str = "StreamTransportSilentError";

impl StreamTransportSilentError {
    pub fn new(timeout_ms: u64) -> Self {
        Self { timeout_ms }
    }

    pub fn message(&self) -> String {
        self.to_string()
    }

    /// The reason the loop aborts its provider request with.
    pub fn into_abort_reason(self) -> maho_ai::utils::abort::AbortReason {
        maho_ai::utils::abort::AbortReason::new(STREAM_TRANSPORT_SILENT_ERROR_NAME, self.message())
            .with_payload(self)
    }
}

/// `silent_since` is when the last byte arrived while the wait is shown, and `None` once it
/// clears (epoch milliseconds, matching the TS `Date.now()` value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportSilenceStatus {
    pub silent_since: Option<i64>,
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// The `onTransportSilence` listener type (senpi#4608).
pub type TransportSilenceListener = Arc<dyn Fn(TransportSilenceStatus) + Send + Sync>;
type ExpireListener = Arc<dyn Fn(StreamTransportSilentError) + Send + Sync>;

/// One provider request's silence watch. `activity` is called on every received byte (public
/// event or keep-alive); `dispose` (or drop) ends the watch and clears a shown wait.
pub struct TransportSilenceWatch {
    state: Arc<Mutex<SilenceState>>,
}

struct SilenceState {
    last_activity: Instant,
    last_activity_ms: i64,
    wait_shown: bool,
    disposed: bool,
    notice_handle: Option<tokio::task::AbortHandle>,
    expiry_handle: Option<tokio::task::AbortHandle>,
    on_expire: ExpireListener,
    on_status: Option<TransportSilenceListener>,
    /// senpi `Agent.onTransportActivity` (senpi#5018): called on every received byte, keep-alives included, so a
    /// caller bounding the request's wait reads them as liveness.
    activity_listeners: Vec<TransportActivityListener>,
    /// Test-only gate: the notice task waits on it before deciding to show, forcing the race.
    #[cfg(test)]
    notice_gate: Option<Arc<NoticeGate>>,
}

/// senpi `onTransportActivity` listener: one byte or frame of the active provider request arrived.
pub type TransportActivityListener = Arc<dyn Fn() + Send + Sync>;

/// Test-only gate that lets a test hold the notice task at its decision point.
#[cfg(test)]
struct NoticeGate {
    release: tokio::sync::Notify,
    entered: tokio::sync::Notify,
    armed: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl NoticeGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            release: tokio::sync::Notify::new(),
            entered: tokio::sync::Notify::new(),
            armed: std::sync::atomic::AtomicBool::new(true),
        })
    }
}

fn lock(state: &Mutex<SilenceState>) -> MutexGuard<'_, SilenceState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// How long the request has been silent, by the clock the timers sleep on.
fn silent_ms(state: &SilenceState) -> u64 {
    u64::try_from(state.last_activity.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Timers re-arm lazily when they fire, so a stream of bytes costs no timer churn.
fn spawn_notice(state: Arc<Mutex<SilenceState>>, delay_ms: u64) {
    let task_state = Arc::clone(&state);
    let deadline = Instant::now() + Duration::from_millis(delay_ms);
    let handle = tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        #[cfg(test)]
        {
            // The guard is a temporary of this statement: it is released before any await below.
            let gate = lock(&task_state).notice_gate.clone();
            let armed = gate.filter(|gate| gate.armed.load(std::sync::atomic::Ordering::SeqCst));
            if let Some(gate) = armed {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        // Decide and deliver under one lock taken after every await, so delivery keeps transition
        // order and no std guard is ever held across an await.
        let mut guard = lock(&task_state);
        if guard.disposed {
            return;
        }
        let silent = silent_ms(&guard);
        if silent < TRANSPORT_SILENCE_NOTICE_MS {
            drop(guard);
            spawn_notice(task_state, TRANSPORT_SILENCE_NOTICE_MS - silent);
            return;
        }
        guard.wait_shown = true;
        if let Some(listener) = guard.on_status.clone() {
            listener(TransportSilenceStatus {
                silent_since: Some(guard.last_activity_ms),
            });
        }
    });
    lock(&state).notice_handle = Some(handle.abort_handle());
}

fn spawn_expiry(state: Arc<Mutex<SilenceState>>, bound: u64, delay_ms: u64) {
    let task_state = Arc::clone(&state);
    let deadline = Instant::now() + Duration::from_millis(delay_ms);
    let handle = tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        let expire = {
            let guard = lock(&task_state);
            if guard.disposed {
                return;
            }
            let silent = silent_ms(&guard);
            if silent < bound {
                drop(guard);
                spawn_expiry(task_state, bound, bound - silent);
                return;
            }
            Arc::clone(&guard.on_expire)
        };
        expire(StreamTransportSilentError::new(bound));
    });
    lock(&state).expiry_handle = Some(handle.abort_handle());
}

/// Ends the watch: cancels both timers and, when a wait was shown, clears it under the lock in
/// transition order. A notice delivery already in progress runs first (it holds the lock), so this
/// waits for it and no late notice follows the clear.
fn finish(state: &Mutex<SilenceState>) {
    let mut guard = lock(state);
    if guard.disposed {
        return;
    }
    guard.disposed = true;
    if let Some(handle) = guard.notice_handle.take() {
        handle.abort();
    }
    if let Some(handle) = guard.expiry_handle.take() {
        handle.abort();
    }
    if !guard.wait_shown {
        return;
    }
    guard.wait_shown = false;
    if let Some(listener) = guard.on_status.clone() {
        listener(TransportSilenceStatus { silent_since: None });
    }
}

impl TransportSilenceWatch {
    pub fn new(
        timeout_ms: Option<u64>,
        on_expire: impl Fn(StreamTransportSilentError) + Send + Sync + 'static,
        on_status: Option<impl Fn(TransportSilenceStatus) + Send + Sync + 'static>,
    ) -> Self {
        let has_status = on_status.is_some();
        let state = Arc::new(Mutex::new(SilenceState {
            last_activity: Instant::now(),
            last_activity_ms: now_ms(),
            wait_shown: false,
            disposed: false,
            notice_handle: None,
            expiry_handle: None,
            on_expire: Arc::new(on_expire),
            on_status: on_status.map(|listener| Arc::new(listener) as TransportSilenceListener),
            activity_listeners: Vec::new(),
            #[cfg(test)]
            notice_gate: None,
        }));
        if has_status {
            spawn_notice(Arc::clone(&state), TRANSPORT_SILENCE_NOTICE_MS);
        }
        if let Some(bound) = timeout_ms {
            spawn_expiry(Arc::clone(&state), bound, bound);
        }
        Self { state }
    }

    /// Test entry: the same watch with a gate the notice task waits on at its decision point. The
    /// notice timer sleeps the full notice interval first, so installing the gate right after
    /// construction is always before the task reads it.
    #[cfg(test)]
    fn with_notice_gate(
        timeout_ms: Option<u64>,
        on_expire: impl Fn(StreamTransportSilentError) + Send + Sync + 'static,
        on_status: Option<impl Fn(TransportSilenceStatus) + Send + Sync + 'static>,
        notice_gate: Arc<NoticeGate>,
    ) -> Self {
        let watch = Self::new(timeout_ms, on_expire, on_status);
        lock(&watch.state).notice_gate = Some(notice_gate);
        watch
    }

    /// Add a listener called on every received byte, keep-alives included (senpi#5018).
    pub fn add_activity_listener(&self, listener: TransportActivityListener) {
        lock(&self.state).activity_listeners.push(listener);
    }

    /// Record a received byte: re-arms both timers (lazily) and clears a shown wait. The clear is
    /// delivered under the lock, so notices and clears arrive in transition order.
    pub fn activity(&self) {
        let (cleared, listeners) = {
            let mut guard = lock(&self.state);
            if guard.disposed {
                return;
            }
            guard.last_activity = Instant::now();
            guard.last_activity_ms = now_ms();
            let listeners = if guard.activity_listeners.is_empty() {
                Vec::new()
            } else {
                guard.activity_listeners.clone()
            };
            if guard.wait_shown {
                guard.wait_shown = false;
                let listener = guard.on_status.clone();
                if let Some(listener) = &listener {
                    listener(TransportSilenceStatus { silent_since: None });
                }
                (listener, listeners)
            } else {
                (None, listeners)
            }
        };
        // Outside the lock: a listener may itself subscribe or read the wait's state.
        for listener in &listeners {
            listener();
        }
        if cleared.is_some() {
            spawn_notice(Arc::clone(&self.state), TRANSPORT_SILENCE_NOTICE_MS);
        }
    }

    /// End the watch: cancels timers and clears a shown wait.
    pub fn dispose(&self) {
        finish(&self.state);
    }
}

impl Drop for TransportSilenceWatch {
    fn drop(&mut self) {
        finish(&self.state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    type Statuses = Arc<Mutex<Vec<Option<i64>>>>;

    fn recorder() -> (
        Statuses,
        impl Fn(TransportSilenceStatus) + Send + Sync + 'static,
    ) {
        let statuses: Statuses = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&statuses);
        (statuses, move |status: TransportSilenceStatus| {
            sink.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(status.silent_since);
        })
    }

    fn seen(statuses: &Statuses) -> Vec<bool> {
        statuses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(Option::is_some)
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_notice_decided_before_a_byte_does_not_land_after_its_clear() {
        let (statuses, on_status) = recorder();
        let gate = NoticeGate::new();
        let watch = TransportSilenceWatch::with_notice_gate(
            None,
            |_error: StreamTransportSilentError| {},
            Some(on_status),
            Arc::clone(&gate),
        );
        tokio::time::advance(Duration::from_millis(TRANSPORT_SILENCE_NOTICE_MS)).await;
        settle_tasks().await;
        gate.entered.notified().await;
        // A byte arrives while the notice task is held at its decision point.
        watch.activity();
        gate.release.notify_one();
        settle_tasks().await;
        // The notice re-decides under the lock and sees the fresh byte: nothing is shown at all.
        assert_eq!(seen(&statuses), Vec::<bool>::new());
        drop(watch);
        assert_eq!(seen(&statuses), Vec::<bool>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn a_clear_never_overtakes_a_notice_already_being_delivered() {
        let (statuses, on_status) = recorder();
        let watch = TransportSilenceWatch::new(
            None,
            |_error: StreamTransportSilentError| {},
            Some(on_status),
        );
        tokio::time::advance(Duration::from_millis(TRANSPORT_SILENCE_NOTICE_MS)).await;
        settle_tasks().await;
        assert_eq!(seen(&statuses), vec![true]);
        watch.activity();
        assert_eq!(seen(&statuses), vec![true, false]);
        drop(watch);
        assert_eq!(seen(&statuses), vec![true, false]);
    }

    /// Lets the timer tasks the paused clock just woke run to their next await.
    async fn settle_tasks() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_request_expires_before_the_wait_is_shown() {
        let (expired_tx, expired_rx) =
            tokio::sync::oneshot::channel::<StreamTransportSilentError>();
        let expired_tx = Mutex::new(Some(expired_tx));
        let (statuses, on_status) = recorder();
        let watch = TransportSilenceWatch::new(
            Some(30),
            move |error| {
                if let Some(tx) = expired_tx
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                {
                    let _ = tx.send(error);
                }
            },
            Some(on_status),
        );
        let error = tokio::time::timeout(Duration::from_secs(5), expired_rx)
            .await
            .expect("the bound fires")
            .expect("expiry delivered");
        assert_eq!(error.timeout_ms, 30);
        // The bound (30ms) ends the request long before the 15s notice.
        assert_eq!(seen(&statuses), Vec::<bool>::new());
        watch.dispose();
        assert_eq!(seen(&statuses), Vec::<bool>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn activity_rearms_the_bound_until_the_bytes_stop() {
        let expired = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&expired);
        let watch = TransportSilenceWatch::new(
            Some(40),
            move |_error: StreamTransportSilentError| flag.store(true, Ordering::SeqCst),
            None::<fn(TransportSilenceStatus)>,
        );
        for _ in 0..20 {
            tokio::time::advance(Duration::from_millis(10)).await;
            settle_tasks().await;
            watch.activity();
        }
        assert!(
            !expired.load(Ordering::SeqCst),
            "bytes kept the request alive"
        );
        tokio::time::advance(Duration::from_millis(41)).await;
        settle_tasks().await;
        assert!(
            expired.load(Ordering::SeqCst),
            "silence past the bound ends it"
        );
        watch.dispose();
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_shows_after_the_notice_and_clears_on_the_next_byte_or_drop() {
        let (statuses, on_status) = recorder();
        let watch = TransportSilenceWatch::new(
            None,
            |_error: StreamTransportSilentError| {},
            Some(on_status),
        );
        tokio::time::advance(Duration::from_millis(TRANSPORT_SILENCE_NOTICE_MS - 1)).await;
        settle_tasks().await;
        assert_eq!(seen(&statuses), Vec::<bool>::new());
        tokio::time::advance(Duration::from_millis(1)).await;
        settle_tasks().await;
        assert_eq!(seen(&statuses), vec![true]);
        watch.activity();
        assert_eq!(seen(&statuses), vec![true, false]);
        tokio::time::advance(Duration::from_millis(TRANSPORT_SILENCE_NOTICE_MS)).await;
        settle_tasks().await;
        assert_eq!(seen(&statuses), vec![true, false, true]);
        drop(watch);
        assert_eq!(seen(&statuses), vec![true, false, true, false]);
    }

    /// senpi#5018: every received byte, keep-alives included, reaches the activity listeners, so a caller bounding
    /// the request's wait reads them as liveness.
    #[tokio::test(start_paused = true)]
    async fn every_received_byte_reaches_the_activity_listeners() {
        let watch = TransportSilenceWatch::new(
            None,
            |_error: StreamTransportSilentError| {},
            None::<fn(TransportSilenceStatus)>,
        );
        let ticks = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = Arc::clone(&ticks);
        watch.add_activity_listener(Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }));
        watch.activity();
        watch.activity();
        assert_eq!(ticks.load(Ordering::SeqCst), 2);
        // A disposed watch records nothing: the request it bounded is over.
        watch.dispose();
        watch.activity();
        assert_eq!(ticks.load(Ordering::SeqCst), 2);
    }
}
