//! Rust port of `packages/telemetry-core/src/otlp-batch-sender.ts`.
//!
//! Sends sealed batches oldest first, one file per request, each under a renamed claim with a lease.
//! A file whose send must be retried later ends the pass and pauses the timers' passes, so an outage
//! never spins.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::otlp_http::AttemptGate;
use crate::otlp_http::OtlpFetch;
use crate::otlp_http::PostDeps;
use crate::otlp_http::PostOutcome;
use crate::otlp_http::RandomFn;
use crate::otlp_http::max_send_ms;
use crate::otlp_http::post_with_retry;
use crate::otlp_sleep::AbortSignal;
use crate::otlp_sleep::SleepFn;
use crate::otlp_spool_dir::DropReason;
use crate::otlp_spool_dir::SpoolContext;
use crate::otlp_spool_dir::claim_batch;
use crate::otlp_spool_dir::delete_file;
use crate::otlp_spool_dir::drop_file;
use crate::otlp_spool_dir::oldest_sealed_batches;
use crate::otlp_spool_dir::quarantine_file;
use crate::otlp_spool_dir::release_claim;
use crate::otlp_spool_dir::renew_claim;
use crate::otlp_spool_file::SpoolRequest;
use crate::otlp_spool_file::spool_request;
use crate::otlp_spool_names::SpoolEntry;
use crate::otlp_spool_not_before::create_spool_not_before;
use crate::types::TelemetryDiagnosticEvent;
use crate::types::TelemetryError;

pub type BatchReport = Arc<dyn Fn(TelemetryDiagnosticEvent, Option<TelemetryError>) + Send + Sync>;
pub type BatchConsent = Arc<dyn Fn() -> bool + Send + Sync>;

pub struct BatchSenderInput {
    pub ctx: SpoolContext,
    pub endpoint: String,
    pub ingest_key: String,
    pub fetch: OtlpFetch,
    pub request_timeout_ms: u64,
    pub lease_renew_interval_ms: u64,
    pub sleep: SleepFn,
    pub random: RandomFn,
    pub consent: BatchConsent,
    pub on_accepted: Arc<dyn Fn() + Send + Sync>,
    pub report: BatchReport,
}

/// How long the timers send nothing after a batch used up its attempts; each further failure
/// doubles it, up to the cap.
const OUTAGE_PAUSE_MS: u64 = 60_000;
const MAX_OUTAGE_PAUSE_MS: u64 = 15 * 60_000;

#[derive(Default)]
struct PauseState {
    /// Batches in a row that used up their attempts; any settled answer from the collector ends the run.
    outages: u32,
    paused_until: u64,
}

pub struct BatchSender {
    input: BatchSenderInput,
    abort: AbortSignal,
    deferred: Mutex<HashSet<String>>,
    pause: Mutex<PauseState>,
    pump_lock: tokio::sync::Mutex<()>,
    rerun: AtomicBool,
    in_flight: Mutex<Option<String>>,
    stopped: AtomicBool,
}

impl BatchSender {
    pub fn new(input: BatchSenderInput) -> Self {
        Self {
            input,
            abort: AbortSignal::new(),
            deferred: Mutex::new(HashSet::new()),
            pause: Mutex::new(PauseState::default()),
            pump_lock: tokio::sync::Mutex::new(()),
            rerun: AtomicBool::new(false),
            in_flight: Mutex::new(None),
            stopped: AtomicBool::new(false),
        }
    }

    /// A flush the caller asked for: every batch may be tried again now, an outage pause included.
    pub fn new_cycle(&self) {
        self.deferred
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.pause
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .paused_until = 0;
    }

    /// The flush timer's cycle. During an outage the batches not tried yet go first, so one the
    /// collector always fails cannot hold back the ones behind it.
    pub fn next_cycle(&self) {
        if self.is_paused() {
            return;
        }
        let outages = self
            .pause
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .outages;
        if outages == 0 || self.pending().is_empty() {
            self.deferred
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
        }
    }

    // A pause longer than the cap means the clock was set back; it must not hold the spool for that long.
    fn is_paused(&self) -> bool {
        let mut pause = self.pause.lock().unwrap_or_else(PoisonError::into_inner);
        if pause.paused_until == 0 {
            return false;
        }
        let now = (self.input.ctx.now_ms)();
        if pause.paused_until <= now || pause.paused_until - now > MAX_OUTAGE_PAUSE_MS {
            pause.paused_until = 0;
            return false;
        }
        true
    }

    fn pending(&self) -> Vec<SpoolEntry> {
        match oldest_sealed_batches(&self.input.ctx.dir) {
            Ok(entries) => entries
                .into_iter()
                .filter(|entry| !self.is_deferred(entry.name()))
                .collect(),
            Err(error) => {
                (self.input.report)(
                    TelemetryDiagnosticEvent::TelemetrySpoolSweepFailed,
                    Some(TelemetryError::new(error.to_string())),
                );
                Vec::new()
            }
        }
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn in_flight(&self) -> Option<String> {
        self.in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_in_flight(&self, value: Option<String>) {
        *self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = value;
    }

    fn is_deferred(&self, name: &str) -> bool {
        self.deferred
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(name)
    }

    fn defer(&self, name: &str) {
        self.deferred
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_string());
    }

    pub async fn pump(self: &Arc<Self>) {
        let _guard = self.pump_lock.lock().await;
        loop {
            self.rerun.store(false, Ordering::SeqCst);
            self.pass().await;
            if !self.rerun.load(Ordering::SeqCst) || self.stopped() {
                break;
            }
        }
    }

    /// Releases the in-flight claim, and waits (no longer than `grace`) for a claim rename still in
    /// progress so the pass can release that one too instead of leaving it claimed until its lease ends.
    pub async fn stop(self: &Arc<Self>, grace: Duration) {
        self.stopped.store(true, Ordering::SeqCst);
        self.abort.abort();
        if let Some(in_flight) = self.in_flight() {
            self.release(&in_flight);
        }
        let _ = tokio::time::timeout(grace, self.pump_lock.lock()).await;
    }

    fn release(&self, claimed: &str) {
        let _released = release_claim(&self.input.ctx, claimed);
    }

    async fn pass(self: &Arc<Self>) {
        let mut pending: Vec<SpoolEntry> = Vec::new();
        while !self.stopped() && (self.input.consent)() && !self.is_paused() {
            if pending.is_empty() {
                // One directory listing serves a whole run of sends; the spool is re-listed only once
                // that run is used up, so a pass over n files costs O(n) directory reads.
                pending = self.pending();
            }
            let Some(next) = pending.first().cloned() else {
                return;
            };
            pending.remove(0);
            self.defer(next.name());
            let SpoolEntry::Batch {
                signal, batch_id, ..
            } = next
            else {
                return;
            };
            let claimed = match claim_batch(&self.input.ctx, signal, &batch_id).await {
                Ok(claimed) => claimed,
                Err(error) => {
                    // The batch keeps its name (or its lease runs out) and a later pass retries it; the
                    // pump never rejects.
                    (self.input.report)(
                        TelemetryDiagnosticEvent::TelemetryOtlpSendFailed,
                        Some(TelemetryError::new(error.to_string())),
                    );
                    None
                }
            };
            if let Some(claimed) = claimed {
                // A claim that completes after stop() is released instead of left claimed.
                if self.stopped() {
                    self.release(&claimed);
                    return;
                }
                self.send(&claimed).await;
            }
        }
    }

    /// Re-asserts the claim by renaming it to a fresh lease right before each attempt. Rename is the
    /// mutual exclusion: if another process took the batch, the rename fails and nothing is sent.
    fn gate(&self) -> AttemptGate {
        if !(self.input.consent)() {
            return AttemptGate::Withdrawn;
        }
        let Some(current) = self.in_flight() else {
            return AttemptGate::Lost;
        };
        match renew_claim(&self.input.ctx, &current) {
            Ok(Some(renewed)) => {
                self.set_in_flight(Some(renewed));
                AttemptGate::Send
            }
            Ok(None) => AttemptGate::Lost,
            Err(_) => AttemptGate::Lost,
        }
    }

    fn spawn_lease_renewal(
        self: &Arc<Self>,
        deadline_ms: u64,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let sender = Arc::clone(self);
        let interval = self.input.lease_renew_interval_ms.max(1);
        Some(handle.spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(interval));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                // Past the longest possible send, the lease is left to expire so another process can
                // take over.
                if (sender.input.ctx.now_ms)() > deadline_ms {
                    continue;
                }
                let Some(current) = sender.in_flight() else {
                    continue;
                };
                match renew_claim(&sender.input.ctx, &current) {
                    Ok(Some(renewed)) => sender.set_in_flight(Some(renewed)),
                    Ok(None) => {}
                    Err(error) => (sender.input.report)(
                        TelemetryDiagnosticEvent::TelemetrySpoolWriteFailed,
                        Some(TelemetryError::new(error.to_string())),
                    ),
                }
            }
        }))
    }

    async fn send(self: &Arc<Self>, claimed: &str) {
        self.set_in_flight(Some(claimed.to_string()));
        match self.send_claimed(claimed).await {
            Ok(()) => {}
            Err(error) => {
                // After stop() the claim has already been released, so a read that lost the file is
                // expected.
                if !self.stopped() {
                    (self.input.report)(
                        TelemetryDiagnosticEvent::TelemetryOtlpSendFailed,
                        Some(error),
                    );
                    if let Some(current) = self.in_flight() {
                        self.release(&current);
                    }
                }
            }
        }
        self.set_in_flight(None);
    }

    async fn send_claimed(self: &Arc<Self>, claimed: &str) -> Result<(), TelemetryError> {
        let ctx = self.input.ctx.clone();
        let deadline_ms = (ctx.now_ms)() + max_send_ms(self.input.request_timeout_ms);
        let renewal = self.spawn_lease_renewal(deadline_ms);
        let result = self.post(claimed, &ctx).await;
        if let Some(renewal) = renewal {
            renewal.abort();
        }
        result
    }

    async fn post(
        self: &Arc<Self>,
        claimed: &str,
        ctx: &SpoolContext,
    ) -> Result<(), TelemetryError> {
        let bytes = std::fs::read(ctx.dir.join(claimed))
            .map_err(|error| TelemetryError::new(error.to_string()))?;
        let request = spool_request(&bytes);
        let (signal, body) = match request {
            SpoolRequest::Corrupt { .. } => {
                let _quarantined = quarantine_file(ctx, claimed);
                return Ok(());
            }
            SpoolRequest::Ok { signal, body, .. } => (signal, body),
        };
        let sender = Arc::clone(self);
        let deps = PostDeps {
            fetch: Arc::clone(&self.input.fetch),
            sleep: Arc::clone(&self.input.sleep),
            random: Arc::clone(&self.input.random),
            endpoint: self.input.endpoint.clone(),
            ingest_key: self.input.ingest_key.clone(),
            abort: self.abort.clone(),
            request_timeout_ms: self.input.request_timeout_ms,
            before_attempt: Some(Arc::new(move || sender.gate())),
            not_before: Some(create_spool_not_before(&ctx.dir)),
        };
        let outcome = post_with_retry(&deps, signal, &body).await;
        match &outcome {
            PostOutcome::RetryLater => {
                let mut pause = self.pause.lock().unwrap_or_else(PoisonError::into_inner);
                let backoff = 1u64
                    .checked_shl(pause.outages)
                    .unwrap_or(u64::MAX)
                    .saturating_mul(OUTAGE_PAUSE_MS)
                    .min(MAX_OUTAGE_PAUSE_MS);
                pause.paused_until = (ctx.now_ms)().saturating_add(backoff);
                pause.outages = pause.outages.saturating_add(1);
            }
            PostOutcome::Accepted { .. } | PostOutcome::Rejected { .. } => {
                let mut pause = self.pause.lock().unwrap_or_else(PoisonError::into_inner);
                pause.outages = 0;
                pause.paused_until = 0;
            }
            _ => {}
        }
        let current = self.in_flight().unwrap_or_else(|| claimed.to_string());
        match outcome {
            PostOutcome::Accepted { partial } => {
                let _deleted = delete_file(&ctx.dir, &current);
                (self.input.on_accepted)();
                if let Some(partial) = partial
                    && partial.rejected > 0
                {
                    (self.input.report)(
                        TelemetryDiagnosticEvent::TelemetryOtlpPartialSuccess,
                        Some(TelemetryError::new(partial.message)),
                    );
                }
            }
            PostOutcome::Rejected { .. } => {
                let _dropped = drop_file(ctx, &current, DropReason::Rejected);
            }
            PostOutcome::Withdrawn => {
                let _deleted = delete_file(&ctx.dir, &current);
            }
            PostOutcome::Lost => return Ok(()),
            PostOutcome::RetryLater => {
                if !self.stopped() {
                    let _released = release_claim(ctx, &current);
                    (self.input.report)(TelemetryDiagnosticEvent::TelemetryOtlpSendFailed, None);
                }
            }
            PostOutcome::Aborted => {
                if !self.stopped() {
                    let _released = release_claim(ctx, &current);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::otlp_http::OtlpRequest;
    use crate::otlp_http::OtlpResponse;
    use crate::otlp_spool_dir::create_batch_id;
    use crate::otlp_spool_file::Signal;
    use crate::otlp_spool_file::encode_header;
    use crate::otlp_wal::SpoolWriter;
    use crate::otlp_wal::SpoolWriterInput;
    use futures::FutureExt;
    use std::path::Path;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    fn sealed_batch(dir: &Path, id: &str, pid: u32, boot_id: &str) {
        let mut writer = SpoolWriter::new(SpoolWriterInput {
            dir: dir.to_path_buf(),
            signal: Signal::Logs,
            pid,
            boot_id: boot_id.to_string(),
            header: encode_header(Signal::Logs, &[], &[]),
            consent: Arc::new(|| true),
            on_error: Arc::new(|_, _| {}),
            write: None,
            truncate: None,
        });
        assert!(writer.append(&[0x08, 0x01]));
        assert!(writer.seal(id).expect("seal").is_some());
    }

    fn spool_names(dir: &Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn sender(
        dir: &Path,
        now: Arc<AtomicU64>,
        fetch: OtlpFetch,
        accepted: Arc<AtomicU64>,
    ) -> Arc<BatchSender> {
        let context = SpoolContext {
            dir: dir.to_path_buf(),
            boot_id: "b".repeat(32),
            pid: 4_242,
            now_ms: Arc::new(move || now.load(Ordering::SeqCst)),
            is_pid_alive: Arc::new(|_| true),
            cap_bytes: 5 * 1024 * 1024,
            max_age_ms: 14 * 24 * 60 * 60 * 1000,
            on_drop: Arc::new(|_, _| {}),
            on_lock_left: None,
        };
        Arc::new(BatchSender::new(BatchSenderInput {
            ctx: context,
            endpoint: "https://collector.test".into(),
            ingest_key: "test-ingest-key".into(),
            fetch,
            request_timeout_ms: 1_000,
            lease_renew_interval_ms: 60_000,
            sleep: Arc::new(|_, _| futures::future::ready(()).boxed()),
            random: Arc::new(|| 0.0),
            consent: Arc::new(|| true),
            on_accepted: Arc::new(move || {
                accepted.fetch_add(1, Ordering::SeqCst);
            }),
            report: Arc::new(|_, _| {}),
        }))
    }

    /// 500 is neither retried (429/502/503/504) nor rejected (400/401/413), so `post_with_retry`
    /// settles one send with `PostOutcome::RetryLater` after a single fetch call.
    fn status_fetch(
        calls: Arc<AtomicU64>,
        status: impl Fn(u64) -> u16 + Send + Sync + 'static,
    ) -> OtlpFetch {
        Arc::new(move |_url: String, _request: OtlpRequest| {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            let status = status(call);
            async move {
                Ok(OtlpResponse {
                    status,
                    retry_after: None,
                    body: Vec::new(),
                })
            }
            .boxed()
        })
    }

    #[tokio::test]
    async fn a_failed_send_pauses_timer_cycles_with_doubling_backoff_and_an_explicit_flush_clears_it()
     {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("spool");
        let id = create_batch_id(1_000_000);
        sealed_batch(&dir, &id, 4_242, &"a".repeat(32));
        let now = Arc::new(AtomicU64::new(1_000_000));
        let calls = Arc::new(AtomicU64::new(0));
        let accepted = Arc::new(AtomicU64::new(0));
        let sender = sender(
            &dir,
            Arc::clone(&now),
            status_fetch(Arc::clone(&calls), |_| 500),
            Arc::clone(&accepted),
        );

        sender.pump().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(sender.is_paused());
        now.store(1_060_000 - 1, Ordering::SeqCst);
        assert!(sender.is_paused());
        now.store(1_060_000, Ordering::SeqCst);
        assert!(!sender.is_paused());

        sender.next_cycle();
        sender.pump().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        now.store(1_180_000 - 1, Ordering::SeqCst);
        assert!(sender.is_paused());
        now.store(1_180_000, Ordering::SeqCst);
        assert!(!sender.is_paused());

        sender.new_cycle();
        sender.pump().await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        now.store(1_420_000 - 1, Ordering::SeqCst);
        assert!(sender.is_paused());
        now.store(1_420_000, Ordering::SeqCst);
        assert!(!sender.is_paused());

        sender.next_cycle();
        sender.pump().await;
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        now.store(1_420_000 + 1_000, Ordering::SeqCst);
        assert!(sender.is_paused());
        sender.new_cycle();
        assert!(!sender.is_paused());
        assert_eq!(accepted.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_stuck_batch_does_not_hold_back_healthy_batches_behind_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("spool");
        let stuck = create_batch_id(1_000_000);
        let healthy = create_batch_id(1_001_000);
        sealed_batch(&dir, &stuck, 4_242, &"a".repeat(32));
        sealed_batch(&dir, &healthy, 4_243, &"b".repeat(32));
        let now = Arc::new(AtomicU64::new(1_002_000));
        let calls = Arc::new(AtomicU64::new(0));
        let accepted = Arc::new(AtomicU64::new(0));
        let sender = sender(
            &dir,
            Arc::clone(&now),
            status_fetch(Arc::clone(&calls), |call| if call == 0 { 500 } else { 200 }),
            Arc::clone(&accepted),
        );

        sender.pump().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(sender.is_paused());

        now.store(1_062_000, Ordering::SeqCst);
        sender.next_cycle();
        sender.pump().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        let names = spool_names(&dir);
        assert_eq!(names, vec![format!("batch-logs-{stuck}.otlp")]);
    }

    #[tokio::test]
    async fn a_paused_timer_cycle_sends_nothing_and_a_clock_rollback_clears_the_pause() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("spool");
        let id = create_batch_id(1_000_000);
        sealed_batch(&dir, &id, 4_242, &"a".repeat(32));
        let now = Arc::new(AtomicU64::new(1_000_000));
        let calls = Arc::new(AtomicU64::new(0));
        let accepted = Arc::new(AtomicU64::new(0));
        let sender = sender(
            &dir,
            Arc::clone(&now),
            status_fetch(Arc::clone(&calls), |_| 500),
            Arc::clone(&accepted),
        );

        sender.pump().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(sender.is_paused());

        now.store(1_030_000, Ordering::SeqCst);
        sender.next_cycle();
        sender.pump().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        now.store(0, Ordering::SeqCst);
        assert!(
            !sender.is_paused(),
            "a clock set back past the cap ends the pause"
        );
        now.store(1_050_000, Ordering::SeqCst);
        assert!(
            !sender.is_paused(),
            "the rolled-back pause stays cleared inside its old window"
        );
        sender.next_cycle();
        sender.pump().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn the_pause_caps_at_fifteen_minutes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("spool");
        let id = create_batch_id(1_000_000);
        sealed_batch(&dir, &id, 4_242, &"a".repeat(32));
        let now = Arc::new(AtomicU64::new(1_000_000));
        let calls = Arc::new(AtomicU64::new(0));
        let accepted = Arc::new(AtomicU64::new(0));
        let sender = sender(
            &dir,
            Arc::clone(&now),
            status_fetch(Arc::clone(&calls), |_| 500),
            Arc::clone(&accepted),
        );

        let mut now_ms = 1_000_000u64;
        sender.pump().await;
        for (index, pause) in [60_000u64, 120_000, 240_000, 480_000, 900_000]
            .into_iter()
            .enumerate()
        {
            if index > 0 {
                now.store(now_ms, Ordering::SeqCst);
                sender.next_cycle();
                sender.pump().await;
            }
            assert_eq!(calls.load(Ordering::SeqCst), index as u64 + 1);
            let paused_until = now_ms + pause;
            now.store(paused_until - 1, Ordering::SeqCst);
            assert!(sender.is_paused(), "failure {} keeps the pause", index + 1);
            now.store(paused_until, Ordering::SeqCst);
            assert!(
                !sender.is_paused(),
                "failure {} ends at {pause}ms",
                index + 1
            );
            now_ms = paused_until;
        }
    }

    #[tokio::test]
    async fn a_rejected_batch_resets_the_outage_run_and_pause() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("spool");
        let stuck = create_batch_id(1_000_000);
        let rejected = create_batch_id(1_001_000);
        sealed_batch(&dir, &stuck, 4_242, &"a".repeat(32));
        sealed_batch(&dir, &rejected, 4_243, &"b".repeat(32));
        let now = Arc::new(AtomicU64::new(1_000_000));
        let calls = Arc::new(AtomicU64::new(0));
        let accepted = Arc::new(AtomicU64::new(0));
        let sender = sender(
            &dir,
            Arc::clone(&now),
            status_fetch(Arc::clone(&calls), |call| match call {
                0 => 500,
                1 => 400,
                _ => 500,
            }),
            Arc::clone(&accepted),
        );

        sender.pump().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(sender.is_paused());

        now.store(1_060_000, Ordering::SeqCst);
        sender.next_cycle();
        sender.pump().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        {
            let pause = sender.pause.lock().unwrap_or_else(PoisonError::into_inner);
            assert_eq!(pause.outages, 0);
            assert_eq!(pause.paused_until, 0);
        }
        assert!(!sender.is_paused());

        now.store(1_100_000, Ordering::SeqCst);
        sender.next_cycle();
        sender.pump().await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        now.store(1_159_999, Ordering::SeqCst);
        assert!(sender.is_paused());
        now.store(1_160_000, Ordering::SeqCst);
        assert!(!sender.is_paused());
    }
}
