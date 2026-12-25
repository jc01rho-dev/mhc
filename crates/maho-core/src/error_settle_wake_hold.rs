//! Bounded hold for background engine wakes right after a turn settles with `StopReason::Error`.
//!
//! When an external controller (such as a gateway) reacts to `agent_settled` by switching the
//! session model, a background wake (`omo-senpi:wake`, monitor, goal, etc.) firing immediately
//! after error settlement would otherwise start another turn on the failing model before
//! `set_model` lands. Normal (non-error) settlements never arm this hold, so they incur zero
//! delay. Any model switch, new turn start, abort, reload, dispose, or bounded deadline releases
//! waiting wakes immediately.

use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

/// Maximum time an engine wake waits after an unretried error settlement when no model switch or
/// new turn arrives to release it early.
pub const DEFAULT_ERROR_SETTLE_WAKE_HOLD: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeHoldOutcome {
    Released,
    TimedOut,
}

#[derive(Debug)]
pub struct WakeHoldWaiter {
    id: u64,
    deadline: Instant,
    receiver: watch::Receiver<bool>,
}

impl WakeHoldWaiter {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub async fn wait(mut self) -> WakeHoldOutcome {
        if *self.receiver.borrow() {
            return WakeHoldOutcome::Released;
        }
        tokio::select! {
            biased;
            changed = self.receiver.wait_for(|released| *released) => {
                let _ = changed;
                WakeHoldOutcome::Released
            }
            () = tokio::time::sleep_until(self.deadline) => WakeHoldOutcome::TimedOut,
        }
    }
}

struct ActiveHold {
    id: u64,
    deadline: Instant,
    release: watch::Sender<bool>,
}

pub struct ErrorSettleWakeHold {
    duration: Duration,
    next_id: u64,
    active: Option<ActiveHold>,
}

impl Default for ErrorSettleWakeHold {
    fn default() -> Self {
        Self::new(DEFAULT_ERROR_SETTLE_WAKE_HOLD)
    }
}

impl ErrorSettleWakeHold {
    pub fn new(duration: Duration) -> Self {
        Self {
            duration,
            next_id: 0,
            active: None,
        }
    }

    pub fn disabled() -> Self {
        Self::new(Duration::ZERO)
    }

    pub fn duration(&self) -> Duration {
        self.duration
    }

    pub fn set_duration(&mut self, duration: Duration) {
        self.duration = duration;
        if duration.is_zero() {
            self.release();
        }
    }

    pub fn arm(&mut self) {
        if let Some(prior) = self.active.take() {
            prior.release.send_replace(true);
        }
        if self.duration.is_zero() {
            return;
        }
        self.next_id = self.next_id.wrapping_add(1);
        let (release, _) = watch::channel(false);
        self.active = Some(ActiveHold {
            id: self.next_id,
            deadline: Instant::now() + self.duration,
            release,
        });
    }

    pub fn release(&mut self) {
        if let Some(active) = self.active.take() {
            active.release.send_replace(true);
        }
    }

    /// Clears the active hold only when it still matches `id`, preventing a timed-out waiter
    /// from clearing a newer hold armed after it.
    pub fn clear_if_id(&mut self, id: u64) {
        if self.active.as_ref().is_some_and(|active| active.id == id) {
            self.release();
        }
    }

    pub fn waiter(&mut self) -> Option<WakeHoldWaiter> {
        let active = self.active.as_ref()?;
        if Instant::now() >= active.deadline {
            self.active = None;
            return None;
        }
        Some(WakeHoldWaiter {
            id: active.id,
            deadline: active.deadline,
            receiver: active.release.subscribe(),
        })
    }

    pub fn is_active(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| Instant::now() < active.deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn unarmed_hold_returns_no_waiter() {
        let mut hold = ErrorSettleWakeHold::default();
        assert!(!hold.is_active());
        assert!(hold.waiter().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn release_wakes_waiter_immediately_before_deadline() {
        let mut hold = ErrorSettleWakeHold::new(Duration::from_secs(5));
        hold.arm();
        assert!(hold.is_active());
        let waiter = hold.waiter().expect("armed hold yields waiter");
        let task = tokio::spawn(waiter.wait());
        tokio::task::yield_now().await;
        assert!(!task.is_finished());

        hold.release();
        assert!(!hold.is_active());
        let outcome = tokio::time::timeout(Duration::from_millis(50), task)
            .await
            .expect("released without waiting for deadline")
            .expect("waiter task completed");
        assert_eq!(outcome, WakeHoldOutcome::Released);
    }

    #[tokio::test(start_paused = true)]
    async fn waiter_times_out_at_bounded_deadline_when_unreleased() {
        let mut hold = ErrorSettleWakeHold::new(Duration::from_secs(5));
        hold.arm();
        let waiter = hold.waiter().expect("armed hold yields waiter");
        let task = tokio::spawn(waiter.wait());

        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert!(!task.is_finished());

        tokio::time::advance(Duration::from_secs(1)).await;
        let outcome = task.await.expect("waiter task completed");
        assert_eq!(outcome, WakeHoldOutcome::TimedOut);
        assert!(hold.waiter().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn zero_duration_disables_hold_and_rearm_releases_prior_waiter() {
        let mut hold = ErrorSettleWakeHold::new(Duration::from_secs(5));
        hold.arm();
        let first = hold.waiter().expect("first waiter");
        hold.arm();
        assert_eq!(first.wait().await, WakeHoldOutcome::Released);

        hold.set_duration(Duration::ZERO);
        assert!(!hold.is_active());
        hold.arm();
        assert!(hold.waiter().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn clear_if_id_clears_matching_hold_without_clearing_rearmed_hold() {
        let mut hold = ErrorSettleWakeHold::new(Duration::from_secs(5));
        hold.arm();
        let first = hold.waiter().expect("first waiter");
        let first_id = first.id();
        hold.arm();
        let second = hold.waiter().expect("second waiter");
        let second_id = second.id();
        assert_ne!(first_id, second_id);

        hold.clear_if_id(first_id);
        assert!(hold.is_active());

        hold.clear_if_id(second_id);
        assert!(!hold.is_active());
        assert_eq!(second.wait().await, WakeHoldOutcome::Released);
    }
}
