//! Port of senpi packages/coding-agent/src/core/extensions/handler-budget.ts (senpi#3650).
//!
//! Host budget for extension event handlers. Past `warn_ms` the host reports a handler as stalled; at
//! `timeout_ms`, or when the turn deadline releases the turn it belongs to, the host stops waiting on it and
//! moves on. A value of 0 disables that limit.
//!
//! Native difference: a JavaScript handler the host stops waiting on keeps running detached and a late
//! rejection is reported as a `late_failure` stall. A native handler future borrows the emission's event and
//! context, so the host drops it instead: the handler is cancelled at its current await point and has no
//! late outcome to report.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// senpi `DEFAULT_EXTENSION_EVENT_HANDLER_WARN_MS`.
pub const DEFAULT_EXTENSION_EVENT_HANDLER_WARN_MS: u64 = 60_000;
/// senpi `DEFAULT_EXTENSION_EVENT_HANDLER_TIMEOUT_MS`.
pub const DEFAULT_EXTENSION_EVENT_HANDLER_TIMEOUT_MS: u64 = 1_200_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtensionHandlerBudget {
    pub warn_ms: u64,
    pub timeout_ms: u64,
}

impl ExtensionHandlerBudget {
    /// senpi `UNBOUNDED_HANDLER_BUDGET`, the runner's default until the host sets a budget.
    pub const UNBOUNDED: Self = Self {
        warn_ms: 0,
        timeout_ms: 0,
    };
    pub const DEFAULT: Self = Self {
        warn_ms: DEFAULT_EXTENSION_EVENT_HANDLER_WARN_MS,
        timeout_ms: DEFAULT_EXTENSION_EVENT_HANDLER_TIMEOUT_MS,
    };
    pub const fn is_unbounded(self) -> bool {
        self.warn_ms == 0 && self.timeout_ms == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionHandlerStallStage {
    Warn,
    Timeout,
    Released,
    LateFailure,
}

impl ExtensionHandlerStallStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Warn => "warn",
            Self::Timeout => "timeout",
            Self::Released => "released",
            Self::LateFailure => "late_failure",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionHandlerStall {
    pub extension_path: String,
    pub event: String,
    pub stage: ExtensionHandlerStallStage,
    pub elapsed_ms: u64,
    pub timeout_ms: u64,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandlerStopVerdict {
    TimedOut,
    Released,
    Yielded,
}

pub enum BudgetedHandlerOutcome<T> {
    Settled(T),
    Stopped(HandlerStopVerdict),
}

pub type HandlerStallListener = Arc<dyn Fn(&ExtensionHandlerStall) + Send + Sync>;
/// Resolves the budget for one emission. `Err` is an invalid setting: reported once, then the defaults apply.
pub type HandlerBudgetResolver =
    Arc<dyn Fn() -> Result<ExtensionHandlerBudget, String> + Send + Sync>;
pub type HandlerTurnScope = Arc<dyn Fn() -> u64 + Send + Sync>;

struct HeldWait {
    id: u64,
    scope: u64,
    event: String,
    window: Option<u64>,
    stalled: Arc<AtomicBool>,
    release: tokio::sync::oneshot::Sender<HandlerStopVerdict>,
}

/// Waits on running handlers, tagged with the turn that owns them so a deadline releases only its own turn's waits.
#[derive(Default)]
pub struct HeldHandlerWaits {
    next_id: Mutex<u64>,
    waits: Mutex<Vec<HeldWait>>,
}

/// Removes its wait when the handler settles first.
pub struct HeldWaitGuard<'a> {
    waits: &'a HeldHandlerWaits,
    id: u64,
}

impl Drop for HeldWaitGuard<'_> {
    fn drop(&mut self) {
        self.waits
            .waits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|wait| wait.id != self.id);
    }
}

impl HeldHandlerWaits {
    pub fn hold(
        &self,
        scope: u64,
        event: &str,
        window: Option<u64>,
    ) -> (
        HeldWaitGuard<'_>,
        tokio::sync::oneshot::Receiver<HandlerStopVerdict>,
    ) {
        let (guard, released, _stalled) = self.hold_tracked(scope, event, window);
        (guard, released)
    }

    /// Like [`Self::hold`], with the flag the host sets once the handler was reported as still running
    /// past its warning; [`Self::release_stalled`] moves on only from waits whose flag is set.
    pub fn hold_tracked(
        &self,
        scope: u64,
        event: &str,
        window: Option<u64>,
    ) -> (
        HeldWaitGuard<'_>,
        tokio::sync::oneshot::Receiver<HandlerStopVerdict>,
        Arc<AtomicBool>,
    ) {
        let (release, released) = tokio::sync::oneshot::channel();
        let stalled = Arc::new(AtomicBool::new(false));
        let id = {
            let mut next = self
                .next_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *next += 1;
            *next
        };
        self.waits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(HeldWait {
                id,
                scope,
                event: event.to_owned(),
                window,
                stalled: Arc::clone(&stalled),
                release,
            });
        (HeldWaitGuard { waits: self, id }, released, stalled)
    }

    /// Releases every wait held by `scope`, in hold order; returns how many were released.
    pub fn release(&self, scope: u64) -> usize {
        self.release_with(Some(scope), None, HandlerStopVerdict::Released)
    }

    pub fn yield_settled(&self, window: u64) -> usize {
        self.release_with(None, Some(window), HandlerStopVerdict::Yielded)
    }

    /// Moves on from the handlers already reported as stalled; one that is only slow keeps its wait
    /// (senpi#9470).
    pub fn release_stalled(&self, reason: HandlerStopVerdict) -> usize {
        let owned = {
            let mut waits = self
                .waits
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (owned, kept): (Vec<_>, Vec<_>) = waits
                .drain(..)
                .partition(|wait| wait.stalled.load(Ordering::SeqCst));
            *waits = kept;
            owned
        };
        let count = owned.len();
        for wait in owned {
            let _receiver_gone = wait.release.send(reason);
        }
        count
    }

    fn release_with(
        &self,
        scope: Option<u64>,
        settled_window: Option<u64>,
        reason: HandlerStopVerdict,
    ) -> usize {
        let owned = {
            let mut waits = self
                .waits
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (owned, kept): (Vec<_>, Vec<_>) = waits.drain(..).partition(|wait| {
                scope.is_none_or(|scope| wait.scope == scope)
                    && settled_window.is_none_or(|window| {
                        wait.event == "agent_settled" && wait.window == Some(window)
                    })
            });
            *waits = kept;
            owned
        };
        let count = owned.len();
        for wait in owned {
            let _receiver_gone = wait.release.send(reason);
        }
        count
    }
}

/// Runs one handler future under the budget. A future that settles in time is returned exactly as a direct
/// `.await` would; one past its cap or released by the turn deadline is dropped (see the module note).
pub async fn run_budgeted_handler<T>(
    extension_path: &str,
    event: &str,
    budget: ExtensionHandlerBudget,
    held: Option<(&HeldHandlerWaits, u64, Option<u64>)>,
    on_stall: Option<&HandlerStallListener>,
    handler: impl Future<Output = T>,
) -> BudgetedHandlerOutcome<T> {
    if budget.is_unbounded() && held.is_none() {
        return BudgetedHandlerOutcome::Settled(handler.await);
    }
    let started_at = Instant::now();
    let stall = |stage: ExtensionHandlerStallStage| {
        if let Some(listener) = on_stall {
            listener(&ExtensionHandlerStall {
                extension_path: extension_path.to_owned(),
                event: event.to_owned(),
                stage,
                elapsed_ms: u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
                timeout_ms: budget.timeout_ms,
                error: None,
            });
        }
    };
    let (_guard, released, stalled) = match held {
        Some((waits, scope, window)) => {
            let (guard, released, stalled) = waits.hold_tracked(scope, event, window);
            (Some(guard), Some(released), Some(stalled))
        }
        None => (None, None, None),
    };
    let released = async move {
        match released {
            // A dropped sender (the waits were cleared) is not a release.
            Some(released) => match released.await {
                Ok(reason) => reason,
                Err(_) => std::future::pending::<HandlerStopVerdict>().await,
            },
            None => std::future::pending::<HandlerStopVerdict>().await,
        }
    };
    tokio::pin!(handler);
    tokio::pin!(released);
    let warn = tokio::time::sleep(Duration::from_millis(budget.warn_ms));
    tokio::pin!(warn);
    let cap = tokio::time::sleep(Duration::from_millis(budget.timeout_ms));
    tokio::pin!(cap);
    let mut warned = false;
    loop {
        tokio::select! {
            biased;
            value = &mut handler => return BudgetedHandlerOutcome::Settled(value),
            reason = &mut released => {
                // A yielded handler was handed to the person on purpose; the runner keeps its own
                // report, so it is not a turn-deadline release.
                if reason != HandlerStopVerdict::Yielded {
                    stall(ExtensionHandlerStallStage::Released);
                }
                return BudgetedHandlerOutcome::Stopped(reason);
            }
            () = &mut cap, if budget.timeout_ms > 0 => {
                stall(ExtensionHandlerStallStage::Timeout);
                return BudgetedHandlerOutcome::Stopped(HandlerStopVerdict::TimedOut);
            }
            () = &mut warn, if budget.warn_ms > 0 && !warned => {
                warned = true;
                if let Some(stalled) = &stalled {
                    stalled.store(true, Ordering::SeqCst);
                }
                stall(ExtensionHandlerStallStage::Warn);
            }
        }
    }
}

/// senpi `reportStoppedHandler`'s error text.
pub fn stopped_handler_error(
    verdict: HandlerStopVerdict,
    budget: ExtensionHandlerBudget,
) -> String {
    match verdict {
        HandlerStopVerdict::TimedOut => format!("handler timed out after {}ms", budget.timeout_ms),
        HandlerStopVerdict::Released => "handler released by the turn deadline".into(),
        HandlerStopVerdict::Yielded => "handler yielded to a person's input".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_only_the_waits_of_the_given_turn() {
        let waits = HeldHandlerWaits::default();
        let (_a, mut turn_1_a) = waits.hold(1, "turn_end", None);
        let (_b, mut turn_2) = waits.hold(2, "turn_end", None);
        let (_c, mut turn_1_b) = waits.hold(1, "turn_end", None);

        assert_eq!(waits.release(1), 2);
        assert!(turn_1_a.try_recv().is_ok());
        assert!(turn_1_b.try_recv().is_ok());
        assert!(turn_2.try_recv().is_err());
        assert_eq!(waits.release(2), 1);
        assert!(turn_2.try_recv().is_ok());
    }

    #[test]
    fn a_settled_wait_is_no_longer_held() {
        let waits = HeldHandlerWaits::default();
        let (guard, _released) = waits.hold(1, "turn_end", None);
        drop(guard);
        assert_eq!(waits.release(1), 0);
    }

    #[test]
    fn yielding_releases_only_settled_observers_in_the_matching_scope() {
        let waits = HeldHandlerWaits::default();
        let (_settled, mut settled) = waits.hold(7, "agent_settled", Some(1));
        let (_turn, mut turn) = waits.hold(7, "turn_end", None);
        let (_other, mut other) = waits.hold(7, "agent_settled", Some(2));
        assert_eq!(waits.yield_settled(1), 1);
        assert_eq!(settled.try_recv(), Ok(HandlerStopVerdict::Yielded));
        assert!(turn.try_recv().is_err());
        assert!(other.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn times_out_a_handler_that_never_settles_and_reports_the_stall() {
        let stalls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&stalls);
        let listener: HandlerStallListener =
            Arc::new(move |stall: &ExtensionHandlerStall| seen.lock().unwrap().push(stall.stage));
        let budget = ExtensionHandlerBudget {
            warn_ms: 0,
            timeout_ms: 100,
        };
        let outcome = run_budgeted_handler(
            "ext",
            "agent_start",
            budget,
            None,
            Some(&listener),
            std::future::pending::<()>(),
        )
        .await;
        assert!(matches!(
            outcome,
            BudgetedHandlerOutcome::Stopped(HandlerStopVerdict::TimedOut)
        ));
        assert_eq!(
            *stalls.lock().unwrap(),
            [ExtensionHandlerStallStage::Timeout]
        );
        assert_eq!(
            stopped_handler_error(HandlerStopVerdict::TimedOut, budget),
            "handler timed out after 100ms"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_turn_deadline_releases_a_held_handler_without_a_budget() {
        let waits = HeldHandlerWaits::default();
        let run = run_budgeted_handler(
            "ext",
            "turn_end",
            ExtensionHandlerBudget::UNBOUNDED,
            Some((&waits, 7, None)),
            None,
            std::future::pending::<()>(),
        );
        tokio::pin!(run);
        // The handler is held: poll once so the wait is registered, then release turn 7.
        assert!(futures_poll_once(run.as_mut()).await.is_none());
        assert_eq!(waits.release(7), 1);
        assert!(matches!(
            run.await,
            BudgetedHandlerOutcome::Stopped(HandlerStopVerdict::Released)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn the_turn_deadline_release_reports_one_stall() {
        let waits = HeldHandlerWaits::default();
        let stalls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&stalls);
        let listener: HandlerStallListener =
            Arc::new(move |stall: &ExtensionHandlerStall| seen.lock().unwrap().push(stall.stage));
        let run = run_budgeted_handler(
            "ext",
            "turn_end",
            ExtensionHandlerBudget::UNBOUNDED,
            Some((&waits, 7, None)),
            Some(&listener),
            std::future::pending::<()>(),
        );
        tokio::pin!(run);
        // The handler is held: poll once so the wait is registered, then release turn 7.
        assert!(futures_poll_once(run.as_mut()).await.is_none());
        assert_eq!(waits.release(7), 1);
        assert!(matches!(
            run.await,
            BudgetedHandlerOutcome::Stopped(HandlerStopVerdict::Released)
        ));
        assert_eq!(
            *stalls.lock().unwrap(),
            [ExtensionHandlerStallStage::Released]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn yielding_a_settled_observer_stops_it_without_reporting_a_stall() {
        let waits = HeldHandlerWaits::default();
        let stalls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&stalls);
        let listener: HandlerStallListener =
            Arc::new(move |stall: &ExtensionHandlerStall| seen.lock().unwrap().push(stall.stage));
        // The observer is held under its settled window, the way the runner tags an agent_settled
        // emission with `set_settled_window` and `yield_settled_handlers` releases it.
        let run = run_budgeted_handler(
            "ext",
            "agent_settled",
            ExtensionHandlerBudget::UNBOUNDED,
            Some((&waits, 7, Some(1))),
            Some(&listener),
            std::future::pending::<()>(),
        );
        tokio::pin!(run);
        // Poll once so the wait is registered, then yield settled window 1.
        assert!(futures_poll_once(run.as_mut()).await.is_none());
        assert_eq!(waits.yield_settled(1), 1);
        let outcome = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("bounded yield");
        assert!(matches!(
            outcome,
            BudgetedHandlerOutcome::Stopped(HandlerStopVerdict::Yielded)
        ));
        assert!(stalls.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_timely_handler_settles_with_its_value_and_reports_no_stall() {
        let stalls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&stalls);
        let listener: HandlerStallListener =
            Arc::new(move |stall: &ExtensionHandlerStall| seen.lock().unwrap().push(stall.stage));
        let outcome = run_budgeted_handler(
            "ext",
            "message_end",
            ExtensionHandlerBudget {
                warn_ms: 50,
                timeout_ms: 100,
            },
            None,
            Some(&listener),
            async { 42 },
        )
        .await;
        assert!(matches!(outcome, BudgetedHandlerOutcome::Settled(42)));
        assert!(stalls.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn release_stalled_moves_on_only_from_warned_handlers_under_a_preflight_hold() {
        let waits = HeldHandlerWaits::default();
        let stalled_run = run_budgeted_handler(
            "ext",
            "input",
            ExtensionHandlerBudget {
                warn_ms: 60_000,
                timeout_ms: 0,
            },
            Some((&waits, 0, None)),
            None,
            std::future::pending::<()>(),
        );
        let timely_run = run_budgeted_handler(
            "ext",
            "before_agent_start",
            ExtensionHandlerBudget {
                warn_ms: 120_000,
                timeout_ms: 0,
            },
            Some((&waits, 0, None)),
            None,
            std::future::pending::<()>(),
        );
        tokio::pin!(stalled_run);
        tokio::pin!(timely_run);
        assert!(futures_poll_once(stalled_run.as_mut()).await.is_none());
        assert!(futures_poll_once(timely_run.as_mut()).await.is_none());
        tokio::time::advance(Duration::from_millis(30_000)).await;
        assert!(futures_poll_once(stalled_run.as_mut()).await.is_none());
        assert_eq!(
            waits.release_stalled(HandlerStopVerdict::Yielded),
            0,
            "a slow handler that has not been warned keeps its wait"
        );
        tokio::time::advance(Duration::from_millis(30_000)).await;
        assert!(futures_poll_once(stalled_run.as_mut()).await.is_none());
        assert!(futures_poll_once(timely_run.as_mut()).await.is_none());
        assert_eq!(waits.release_stalled(HandlerStopVerdict::Yielded), 1);
        assert!(matches!(
            stalled_run.await,
            BudgetedHandlerOutcome::Stopped(HandlerStopVerdict::Yielded)
        ));
        assert!(
            futures_poll_once(timely_run.as_mut()).await.is_none(),
            "the unwarned handler stays awaited"
        );
        assert_eq!(waits.release(0), 1);
        assert!(matches!(
            timely_run.await,
            BudgetedHandlerOutcome::Stopped(HandlerStopVerdict::Released)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_wait_that_settled_first_is_no_longer_released() {
        let waits = HeldHandlerWaits::default();
        let (guard, _released, stalled) = waits.hold_tracked(0, "input", None);
        drop(guard);
        stalled.store(true, Ordering::SeqCst);
        assert_eq!(waits.release_stalled(HandlerStopVerdict::Yielded), 0);
    }

    async fn futures_poll_once<F: Future + Unpin>(future: F) -> Option<F::Output> {
        let mut future = future;
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(match std::pin::Pin::new(&mut future).poll(cx) {
                std::task::Poll::Ready(value) => Some(value),
                std::task::Poll::Pending => None,
            })
        })
        .await
    }
}
