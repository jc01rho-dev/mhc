//! A run whose designated answerer left settles its raised prompts after a grace, so no prompt waits forever
//! (senpi `answerer-presence.ts`, senpi#7572). While none is attached, a new ask is refused at once by the
//! permission system reading `capabilities.answerer`.
use std::sync::Mutex;
use std::time::Duration;

/// How long a raised prompt waits for its run's answerer to come back before it is settled as unanswerable.
pub const ANSWERER_GRACE_MS: u64 = 30_000;

struct State {
    absent: bool,
    cancel: Option<tokio::task::AbortHandle>,
}

/// senpi `AnswererPresence`.
pub struct AnswererPresence {
    settle_raised: std::sync::Arc<dyn Fn() + Send + Sync>,
    grace: Duration,
    state: Mutex<State>,
}

impl AnswererPresence {
    pub fn new(settle_raised: std::sync::Arc<dyn Fn() + Send + Sync>) -> Self {
        Self::with_grace(settle_raised, Duration::from_millis(ANSWERER_GRACE_MS))
    }
    pub fn with_grace(
        settle_raised: std::sync::Arc<dyn Fn() + Send + Sync>,
        grace: Duration,
    ) -> Self {
        Self {
            settle_raised,
            grace,
            state: Mutex::new(State {
                absent: false,
                cancel: None,
            }),
        }
    }

    /// The value `ExtensionUIContext.capabilities.answerer` reports; `None` for a run without the rule.
    pub fn answerer(&self) -> Option<&'static str> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .absent
            .then_some("absent")
    }

    /// The router's view changed: `present` is whether one of the run's answerers is attached now.
    pub fn set(&self, present: bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if present {
            state.absent = false;
            if let Some(cancel) = state.cancel.take() {
                cancel.abort();
            }
            return;
        }
        if state.absent {
            return;
        }
        state.absent = true;
        state.cancel = Some(self.arm());
    }

    /// A prompt was just raised. While no answerer is attached and no grace is running - the last one already
    /// settled the prompts raised before it - the new prompt gets a grace of its own, so it never waits forever.
    pub fn raised(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.absent
            || state
                .cancel
                .as_ref()
                .is_some_and(|cancel| !cancel.is_finished())
        {
            return;
        }
        state.cancel = Some(self.arm());
    }

    /// Starts one grace; at its end every raised prompt is settled as unanswerable.
    fn arm(&self) -> tokio::task::AbortHandle {
        let settle = self.settle_raised.clone();
        let deadline = tokio::time::Instant::now() + self.grace;
        tokio::task::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            settle();
        })
        .abort_handle()
    }

    pub fn dispose(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cancel) = state.cancel.take() {
            cancel.abort();
        }
    }
}

impl Drop for AnswererPresence {
    fn drop(&mut self) {
        self.dispose();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test(start_paused = true)]
    async fn a_prompt_settles_after_the_grace_and_an_answerer_back_cancels_it() {
        let settled = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = settled.clone();
        let settled_event = std::sync::Arc::new(tokio::sync::Notify::new());
        let notify = settled_event.clone();
        let presence = AnswererPresence::with_grace(
            std::sync::Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                notify.notify_one();
            }),
            Duration::from_millis(30_000),
        );
        assert_eq!(presence.answerer(), None);
        presence.set(false);
        assert_eq!(presence.answerer(), Some("absent"));
        presence.set(false);
        tokio::time::advance(Duration::from_millis(29_999)).await;
        assert_eq!(settled.load(Ordering::SeqCst), 0);
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::time::timeout(Duration::from_secs(1), settled_event.notified())
            .await
            .expect("first settlement");
        assert_eq!(settled.load(Ordering::SeqCst), 1);
        presence.set(false);
        tokio::time::advance(Duration::from_millis(30_000)).await;
        assert_eq!(settled.load(Ordering::SeqCst), 1);
        presence.set(true);
        presence.set(false);
        tokio::time::advance(Duration::from_millis(30_000)).await;
        tokio::time::timeout(Duration::from_secs(1), settled_event.notified())
            .await
            .expect("second settlement");
        assert_eq!(settled.load(Ordering::SeqCst), 2);
        presence.set(true);
        presence.set(false);
        presence.set(true);
        assert_eq!(presence.answerer(), None);
        tokio::time::advance(Duration::from_millis(60_000)).await;
        assert_eq!(settled.load(Ordering::SeqCst), 2);
    }

    /// senpi#7572 review: a prompt raised after the grace already ran out (still no answerer) gets a grace of its
    /// own instead of waiting forever; one raised while a grace runs shares it, and none is armed while an answerer
    /// is attached. The clock is tokio's paused clock, advanced by hand.
    #[tokio::test(start_paused = true)]
    async fn a_prompt_raised_after_the_grace_ran_out_gets_its_own_grace() {
        let settled = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = settled.clone();
        let settled_event = std::sync::Arc::new(tokio::sync::Notify::new());
        let notify = settled_event.clone();
        let presence = AnswererPresence::with_grace(
            std::sync::Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                notify.notify_one();
            }),
            Duration::from_millis(30_000),
        );
        presence.raised();
        tokio::time::advance(Duration::from_millis(60_000)).await;
        assert_eq!(settled.load(Ordering::SeqCst), 0, "an answerer is attached");
        presence.set(false);
        tokio::time::advance(Duration::from_millis(30_000)).await;
        settled_event.notified().await;
        assert_eq!(settled.load(Ordering::SeqCst), 1);
        presence.raised();
        presence.raised();
        tokio::time::advance(Duration::from_millis(29_999)).await;
        assert_eq!(settled.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(1)).await;
        settled_event.notified().await;
        assert_eq!(
            settled.load(Ordering::SeqCst),
            2,
            "one grace for both prompts"
        );
        tokio::time::advance(Duration::from_millis(60_000)).await;
        assert_eq!(settled.load(Ordering::SeqCst), 2);
    }
}
