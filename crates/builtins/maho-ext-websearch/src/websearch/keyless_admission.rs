//! Admission to the anonymous capacity of keyless search engines, keyed by provider entry label (senpi#4178).
//!
//! Every web_search tool in a process shares one instance, so parallel child sessions (each with its own resource
//! loader and tool) see one cooldown per engine and one in-flight bound instead of bursting at it independently.
use super::types::SearchBlockReason;
use maho_tools::definition::AbortSignal;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// First cooldown after a keyless engine blocks a search; each consecutive block doubles it up to the cap.
pub const ENGINE_COOLDOWN_BASE_MS: f64 = 60_000.;
pub const ENGINE_COOLDOWN_MAX_MS: f64 = 15. * 60_000.;
/// Requests one keyless engine may have in flight at once across every caller sharing the admission.
pub const KEYLESS_MAX_IN_FLIGHT: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EngineCooldown {
    pub failures: u32,
    pub until: f64,
    pub reason: SearchBlockReason,
}

/// How one keyless search ended, for cooldown accounting.
pub enum KeylessOutcome {
    Success,
    /// The engine refused the search; the retry-after hint is honored up to the cap.
    Blocked {
        reason: SearchBlockReason,
        retry_after_seconds: Option<f64>,
    },
    /// Any other failure: no cooldown change.
    Failed,
}

#[derive(Default)]
struct EngineAdmission {
    in_flight: usize,
    cooldown: Option<EngineCooldown>,
    waiters: VecDeque<Arc<Notify>>,
}

impl EngineAdmission {
    /// A recovering engine (one with a recorded block) gets a single probe before it takes parallel traffic.
    fn capacity(&self) -> usize {
        if self.cooldown.is_some() {
            1
        } else {
            KEYLESS_MAX_IN_FLIGHT
        }
    }
    /// Hands free capacity to waiters, one slot each: the slot is reserved here (`in_flight` rises) so the loop stops at
    /// capacity and a woken waiter does not count itself in again. Waking every waiter for one free slot would let them
    /// all through, past the process-wide bound and the single probe of a recovering engine.
    fn wake(&mut self) {
        while self.in_flight < self.capacity()
            && let Some(waiter) = self.waiters.pop_front()
        {
            self.in_flight += 1;
            waiter.notify_one();
        }
    }
}

/// One cooldown and in-flight bound per keyless engine, shared across every caller holding this admission.
pub struct KeylessAdmission {
    engines: Arc<Mutex<HashMap<String, EngineAdmission>>>,
}

impl Default for KeylessAdmission {
    fn default() -> Self {
        Self {
            engines: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl KeylessAdmission {
    /// A new admission with no engine state.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, EngineAdmission>> {
        self.engines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn cooldown(&self, key: &str, now: f64) -> Option<EngineCooldown> {
        self.lock()
            .get(key)
            .and_then(|state| state.cooldown)
            .filter(|cooldown| cooldown.until > now)
    }

    /// Waits for an in-flight slot (one while the engine recovers from a block, else
    /// [KEYLESS_MAX_IN_FLIGHT]) and returns its release. `None` once the caller aborted while waiting.
    pub async fn acquire(&self, key: &str, signal: Option<&AbortSignal>) -> Option<SlotRelease> {
        if signal.is_some_and(|signal| signal.is_aborted()) {
            return None;
        }
        let waiter = Arc::new(Notify::new());
        {
            let mut engines = self.lock();
            let state = engines.entry(key.to_owned()).or_default();
            if state.in_flight < state.capacity() && state.waiters.is_empty() {
                state.in_flight += 1;
                return Some(SlotRelease {
                    engines: self.engines.clone(),
                    key: key.to_owned(),
                });
            }
            state.waiters.push_back(waiter.clone());
        }
        let waiting = WaitingSlot {
            engines: self.engines.clone(),
            key: key.to_owned(),
            waiter: waiter.clone(),
            holds_slot: false,
        };
        // The abort signal has no future form, so the wait itself polls it (bounded). An abort, or this future being
        // dropped, ends the wait through `waiting`'s drop.
        let mut notified = Box::pin(waiter.notified());
        loop {
            tokio::select! {
                () = &mut notified => break,
                () = tokio::time::sleep(std::time::Duration::from_millis(25)) => {
                    if signal.is_some_and(|signal| signal.is_aborted()) {
                        return None;
                    }
                }
            }
        }
        // The slot was reserved for this waiter when it was woken.
        Some(waiting.into_release())
    }

    /// A block starts or doubles the cooldown (honoring Retry-After up to the cap); a success clears it.
    pub fn record(&self, key: &str, outcome: KeylessOutcome, now: f64) {
        let mut engines = self.lock();
        let state = engines.entry(key.to_owned()).or_default();
        match outcome {
            KeylessOutcome::Success => {
                state.cooldown = None;
                state.wake();
            }
            KeylessOutcome::Failed => {}
            KeylessOutcome::Blocked {
                reason,
                retry_after_seconds,
            } => {
                let failures = state.cooldown.map_or(0, |cooldown| cooldown.failures) + 1;
                let backoff = ENGINE_COOLDOWN_MAX_MS.min(
                    ENGINE_COOLDOWN_BASE_MS
                        * 2f64.powi(i32::try_from(failures - 1).unwrap_or(i32::MAX)),
                );
                let requested =
                    ENGINE_COOLDOWN_MAX_MS.min(retry_after_seconds.unwrap_or(0.) * 1000.);
                state.cooldown = Some(EngineCooldown {
                    failures,
                    until: now + backoff.max(requested),
                    reason,
                });
            }
        }
    }
}

/// A caller waiting for a slot, from joining the queue until it holds the slot. However the wait ends before that
/// (an abort, or the caller's future being dropped), dropping it leaves the queue, or gives back the slot that was
/// already reserved for it when it was woken, so a cancelled waiter never holds capacity (or the recovering
/// engine's single probe) for good.
struct WaitingSlot {
    engines: Arc<Mutex<HashMap<String, EngineAdmission>>>,
    key: String,
    waiter: Arc<Notify>,
    holds_slot: bool,
}
impl WaitingSlot {
    /// The caller now holds the slot reserved for it: hand it over as a `SlotRelease`.
    fn into_release(mut self) -> SlotRelease {
        self.holds_slot = true;
        SlotRelease {
            engines: self.engines.clone(),
            key: self.key.clone(),
        }
    }
}
impl Drop for WaitingSlot {
    fn drop(&mut self) {
        if self.holds_slot {
            return;
        }
        let mut engines = self
            .engines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = engines.get_mut(&self.key) {
            let queued = state.waiters.len();
            state
                .waiters
                .retain(|queued| !Arc::ptr_eq(queued, &self.waiter));
            if state.waiters.len() == queued {
                // Not in the queue any more: it was woken with a slot already reserved for it.
                state.in_flight = state.in_flight.saturating_sub(1);
                state.wake();
            }
        }
    }
}

/// One in-flight keyless slot; dropping it hands the freed capacity to the next waiter.
pub struct SlotRelease {
    engines: Arc<Mutex<HashMap<String, EngineAdmission>>>,
    key: String,
}
impl Drop for SlotRelease {
    fn drop(&mut self) {
        let mut engines = self
            .engines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = engines.get_mut(&self.key) {
            state.in_flight = state.in_flight.saturating_sub(1);
            state.wake();
        }
    }
}

/// The one admission every web_search tool in this process shares (senpi#4178).
pub fn shared_keyless_admission() -> Arc<KeylessAdmission> {
    static SHARED: std::sync::OnceLock<Arc<KeylessAdmission>> = std::sync::OnceLock::new();
    SHARED
        .get_or_init(|| Arc::new(KeylessAdmission::new()))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiters(admission: &KeylessAdmission, key: &str) -> usize {
        admission
            .lock()
            .get(key)
            .map_or(0, |state| state.waiters.len())
    }

    /// senpi#4178: the in-flight bound is shared across callers holding one admission.
    #[tokio::test]
    async fn the_in_flight_bound_is_shared_across_callers() {
        let admission = Arc::new(KeylessAdmission::new());
        let first = admission
            .acquire("duckduckgo-html", None)
            .await
            .expect("slot");
        let second = admission
            .acquire("duckduckgo-html", None)
            .await
            .expect("slot");
        let waiting = tokio::spawn({
            let admission = admission.clone();
            async move { admission.acquire("duckduckgo-html", None).await.is_some() }
        });
        while waiters(&admission, "duckduckgo-html") == 0 {
            tokio::task::yield_now().await;
        }
        assert!(!waiting.is_finished(), "the third caller waits for a slot");
        drop(first);
        assert!(waiting.await.expect("join"));
        drop(second);
    }

    fn in_flight(admission: &KeylessAdmission, key: &str) -> usize {
        admission.lock().get(key).map_or(0, |state| state.in_flight)
    }

    /// One freed slot wakes one waiter, with the slot reserved for it: the rest stay queued, so the in-flight bound
    /// holds. Waking every waiter for one slot would let them all through at once.
    #[tokio::test]
    async fn a_freed_slot_is_reserved_for_one_waiter_and_the_others_stay_queued() {
        let admission = Arc::new(KeylessAdmission::new());
        let first = admission.acquire("startpage", None).await.expect("slot");
        let _second = admission.acquire("startpage", None).await.expect("slot");
        let waiting: Vec<_> = (0..3)
            .map(|_| {
                let admission = admission.clone();
                tokio::spawn(async move { admission.acquire("startpage", None).await })
            })
            .collect();
        while waiters(&admission, "startpage") < 3 {
            tokio::task::yield_now().await;
        }
        assert_eq!(in_flight(&admission, "startpage"), KEYLESS_MAX_IN_FLIGHT);
        // Dropping the slot frees one place and wakes exactly one waiter, reserving that place for it.
        drop(first);
        assert_eq!(in_flight(&admission, "startpage"), KEYLESS_MAX_IN_FLIGHT);
        assert_eq!(waiters(&admission, "startpage"), 2);
        for task in waiting {
            task.abort();
        }
    }
    /// A waiter whose future is dropped (not just aborted through the signal) leaves the queue, or gives back the
    /// slot it was woken with: whichever way the race with the wake goes, no capacity stays held for it.
    #[tokio::test]
    async fn a_dropped_waiter_never_keeps_a_slot_or_a_queue_place() {
        let admission = Arc::new(KeylessAdmission::new());
        let first = admission.acquire("brave", None).await.expect("slot");
        let _second = admission.acquire("brave", None).await.expect("slot");
        let waiting = tokio::spawn({
            let admission = admission.clone();
            async move { admission.acquire("brave", None).await.is_some() }
        });
        while waiters(&admission, "brave") == 0 {
            tokio::task::yield_now().await;
        }
        // Freeing a slot wakes the waiter with that slot reserved for it; cancelling it right away must return it.
        drop(first);
        waiting.abort();
        let _ = waiting.await;
        assert_eq!(waiters(&admission, "brave"), 0);
        assert_eq!(in_flight(&admission, "brave"), KEYLESS_MAX_IN_FLIGHT - 1);
        // A waiter dropped while still queued leaves the queue without touching the count.
        let _third = admission.acquire("brave", None).await.expect("slot");
        let queued = tokio::spawn({
            let admission = admission.clone();
            async move { admission.acquire("brave", None).await.is_some() }
        });
        while waiters(&admission, "brave") == 0 {
            tokio::task::yield_now().await;
        }
        queued.abort();
        let _ = queued.await;
        assert_eq!(waiters(&admission, "brave"), 0);
        assert_eq!(in_flight(&admission, "brave"), KEYLESS_MAX_IN_FLIGHT);
    }
    /// senpi#4178: a blocked engine recovers through a single probe; a success clears the cooldown.
    #[test]
    fn a_block_doubles_the_cooldown_and_a_success_clears_it() {
        let admission = KeylessAdmission::new();
        admission.record(
            "duckduckgo-html",
            KeylessOutcome::Blocked {
                reason: SearchBlockReason::Challenge,
                retry_after_seconds: None,
            },
            1_000.,
        );
        let cooldown = admission
            .cooldown("duckduckgo-html", 1_000.)
            .expect("cooling");
        assert_eq!(cooldown.failures, 1);
        assert_eq!(cooldown.until, 1_000. + ENGINE_COOLDOWN_BASE_MS);
        admission.record(
            "duckduckgo-html",
            KeylessOutcome::Blocked {
                reason: SearchBlockReason::RateLimited,
                retry_after_seconds: Some(120.),
            },
            1_000.,
        );
        let cooldown = admission
            .cooldown("duckduckgo-html", 1_000.)
            .expect("cooling");
        assert_eq!(cooldown.failures, 2);
        assert_eq!(
            cooldown.until,
            1_000. + 120_000.,
            "Retry-After past the doubled backoff wins"
        );
        admission.record("duckduckgo-html", KeylessOutcome::Success, 1_000.);
        assert_eq!(admission.cooldown("duckduckgo-html", 1_000.), None);
    }

    /// An aborted caller leaves the waiter queue instead of taking the slot it waited for.
    #[tokio::test]
    async fn an_aborted_waiter_leaves_the_queue() {
        let admission = Arc::new(KeylessAdmission::new());
        let _held = admission.acquire("mojeek", None).await.expect("slot");
        let _second = admission.acquire("mojeek", None).await.expect("slot");
        admission.record(
            "mojeek",
            KeylessOutcome::Blocked {
                reason: SearchBlockReason::RateLimited,
                retry_after_seconds: None,
            },
            0.,
        );
        let controller = AbortSignal::default();
        let waiting = tokio::spawn({
            let admission = admission.clone();
            let signal = controller.clone();
            async move { admission.acquire("mojeek", Some(&signal)).await.is_none() }
        });
        while waiters(&admission, "mojeek") == 0 {
            tokio::task::yield_now().await;
        }
        controller.abort();
        assert!(waiting.await.expect("join"));
        assert_eq!(waiters(&admission, "mojeek"), 0);
    }
}
