use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::scheduler::DeferredTask;

/// Quiet wait for a session in which nobody submitted anything (upstream `FIRST_PAINT_BACKSTOP_MS`).
const BACKSTOP: Duration = Duration::from_millis(750);
/// Hard ceiling from the first queued work (upstream `FIRST_REQUEST_MAX_WAIT_MS`): an `input` edge
/// only restarts the quiet wait, so a stream of submitted inputs must still open the gate within
/// this bound.
const MAX_WAIT: Duration = Duration::from_millis(5_000);

/// What `schedule` does after queueing its work, decided under the same lock.
enum Arm {
    /// The gate is open: run the work on the next tick.
    Now,
    /// The first queued work: arm the quiet wait and the hard ceiling.
    First,
    /// Already queued work holds both timers.
    Waiting,
}

#[derive(Default)]
struct State {
    /// Test override of [`BACKSTOP`].
    backstop: Option<Duration>,
    /// Test override of [`MAX_WAIT`].
    max_wait: Option<Duration>,
    opened: bool,
    retired: bool,
    next: u64,
    /// Generation of the armed quiet wait: a timer from an earlier generation does nothing.
    quiet_generation: u64,
    /// The hard ceiling is armed once, from the first queued work, and never restarted by input.
    hard_armed: bool,
    /// A `before_provider_request` hand-off already waits for the next macrotask.
    request_pending: bool,
    pending: BTreeMap<u64, DeferredTask>,
}

/// Runs deferred startup work after the first provider request has left (or on a quiet backstop, or
/// the hard ceiling). Upstream `createFirstRequestScheduler`: `before_provider_request` opens the
/// gate one macrotask later so the request is not held behind the deferred work, and `input` only
/// restarts the quiet wait.
#[derive(Clone, Default)]
pub struct StartupDeferral(Arc<Mutex<State>>);

impl StartupDeferral {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn schedule(&self, work: DeferredTask) {
        let (id, arm) = {
            let mut state = self.lock();
            if state.retired {
                return;
            }
            let id = state.next;
            state.next += 1;
            state.pending.insert(id, work);
            let arm = if state.opened {
                Arm::Now
            } else if state.pending.len() == 1 {
                Arm::First
            } else {
                Arm::Waiting
            };
            (id, arm)
        };
        match arm {
            Arm::Now => self.spawn_after(Duration::ZERO, move |gate| gate.run_one(id)),
            Arm::First => {
                self.arm_quiet_wait();
                self.arm_hard_limit();
            }
            Arm::Waiting => {}
        }
    }

    /// A submitted input restarts the quiet wait instead of opening the gate; the hard ceiling stays
    /// where it was armed, so repeated inputs cannot hold the gate shut past [`MAX_WAIT`].
    pub fn arm_quiet_wait(&self) {
        let (generation, delay) = {
            let mut state = self.lock();
            if state.opened || state.retired || state.pending.is_empty() {
                return;
            }
            state.quiet_generation = state.quiet_generation.wrapping_add(1);
            (state.quiet_generation, state.backstop.unwrap_or(BACKSTOP))
        };
        self.spawn_after(delay, move |gate| gate.open_if_quiet(generation));
    }

    fn arm_hard_limit(&self) {
        let delay = {
            let mut state = self.lock();
            if state.opened || state.retired || state.pending.is_empty() || state.hard_armed {
                return;
            }
            state.hard_armed = true;
            state.max_wait.unwrap_or(MAX_WAIT)
        };
        self.spawn_after(delay, |gate| {
            let due = {
                let state = gate.lock();
                !state.opened && !state.retired && !state.pending.is_empty()
            };
            if due {
                gate.open();
            }
        });
    }

    fn open_if_quiet(&self, generation: u64) {
        let open = {
            let state = self.lock();
            !state.opened
                && !state.retired
                && state.quiet_generation == generation
                && !state.pending.is_empty()
        };
        if open {
            self.open();
        }
    }

    /// `before_provider_request` runs before the HTTP request is created, so the gate opens on the
    /// next macrotask: the engine's await continuation creates the request first.
    pub fn request_left(&self) {
        {
            let mut state = self.lock();
            if state.opened || state.retired || state.request_pending {
                return;
            }
            state.request_pending = true;
        }
        self.spawn_after(Duration::ZERO, |gate| {
            gate.lock().request_pending = false;
            gate.open();
        });
    }

    fn run_one(&self, id: u64) {
        let work = self.lock().pending.remove(&id);
        if let Some(work) = work {
            work();
        }
    }

    pub fn open(&self) {
        let ids = {
            let mut state = self.lock();
            if state.retired || state.opened {
                return;
            }
            state.opened = true;
            state.pending.keys().copied().collect::<Vec<_>>()
        };
        for id in ids {
            self.run_one(id);
        }
    }

    pub fn retire(&self) {
        let pending = {
            let mut state = self.lock();
            state.retired = true;
            std::mem::take(&mut state.pending)
        };
        drop(pending);
    }

    /// Runs `run` after `delay` through the current Tokio runtime when one exists, else on a thread
    /// (mirrors `scheduler.rs`: `register()` runs synchronously and may have no runtime).
    fn spawn_after(&self, delay: Duration, run: impl FnOnce(StartupDeferral) + Send + 'static) {
        let gate = self.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    tokio::time::sleep(delay).await;
                    run(gate);
                });
            }
            Err(_) => {
                std::thread::spawn(move || {
                    std::thread::sleep(delay);
                    run(gate);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counting() -> (Arc<AtomicUsize>, impl FnOnce() + Send + 'static) {
        let count = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&count);
        (count, move || {
            observed.fetch_add(1, Ordering::SeqCst);
        })
    }

    /// Moves the paused clock forward by `duration` and lets the tasks the timers woke run.
    async fn tick(duration: Duration) {
        tokio::time::sleep(duration).await;
        tokio::task::yield_now().await;
    }

    #[test]
    fn without_a_runtime_unopened_work_waits_for_the_backstop_or_the_open() {
        // An hour-long backstop the test never reaches: only open() can deliver the work.
        let gate = StartupDeferral::default();
        {
            let mut state = gate.lock();
            state.backstop = Some(Duration::from_secs(3_600));
            state.max_wait = Some(Duration::from_secs(3_600));
        }
        let (count, work) = counting();
        gate.schedule(Box::new(work));
        assert_eq!(count.load(Ordering::SeqCst), 0, "the fallback thread waits");
        gate.open();
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn without_a_runtime_work_scheduled_after_open_runs_on_the_fallback_thread() {
        let gate = StartupDeferral::default();
        gate.open();
        let (ran, runs) = std::sync::mpsc::channel();
        gate.schedule(Box::new(move || {
            ran.send(()).expect("test receiver");
        }));
        runs.recv_timeout(Duration::from_secs(5))
            .expect("opened work runs at once");
    }

    #[tokio::test]
    async fn opening_delivers_once_and_retirement_drops_waiting_work() {
        let gate = StartupDeferral::default();
        let count = Arc::new(AtomicUsize::new(0));
        let observed = count.clone();
        gate.schedule(Box::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(count.load(Ordering::SeqCst), 0);
        gate.open();
        gate.open();
        gate.run_one(0);
        assert_eq!(count.load(Ordering::SeqCst), 1);

        let retired = StartupDeferral::default();
        let observed = count.clone();
        retired.schedule(Box::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
        }));
        retired.retire();
        retired.open();
        retired.run_one(0);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn queued_work_waits_for_the_first_request_to_leave() {
        let gate = StartupDeferral::default();
        let (count, work) = counting();
        gate.schedule(Box::new(work));

        // The quiet backstop has not elapsed, so the gate is still shut.
        tick(Duration::from_millis(700)).await;
        assert_eq!(count.load(Ordering::SeqCst), 0);

        // A submitted prompt restarts the quiet wait: the work still waits for that turn's request.
        gate.arm_quiet_wait();
        tick(Duration::from_millis(700)).await;
        assert_eq!(count.load(Ordering::SeqCst), 0);

        // When the provider request has left, the gate opens one macrotask later.
        gate.request_left();
        assert_eq!(count.load(Ordering::SeqCst), 0);
        tick(Duration::from_millis(1)).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);

        // Later work takes the open path.
        let (later, more) = counting();
        gate.schedule(Box::new(more));
        assert_eq!(later.load(Ordering::SeqCst), 0);
        tick(Duration::from_millis(1)).await;
        assert_eq!(later.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_in_which_nobody_submitted_anything_opens_on_the_quiet_backstop() {
        let gate = StartupDeferral::default();
        let (count, work) = counting();
        gate.schedule(Box::new(work));

        tick(BACKSTOP + Duration::from_millis(1)).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);

        // A late edge after the gate opened adds nothing.
        gate.request_left();
        gate.arm_quiet_wait();
        tick(Duration::from_millis(1)).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_inputs_that_keep_restarting_the_quiet_wait_still_open_on_the_hard_ceiling() {
        let gate = StartupDeferral::default();
        let (count, work) = counting();
        gate.schedule(Box::new(work));

        // An input every 400 ms keeps the 750 ms quiet wait from elapsing.
        for _ in 0..12 {
            gate.arm_quiet_wait();
            tick(Duration::from_millis(400)).await;
            assert_eq!(count.load(Ordering::SeqCst), 0);
        }
        // Re-arm the quiet wait so its deadline moves to 5550 ms: only the 5000 ms hard ceiling
        // armed from the first queued work can open the gate during the next tick.
        gate.arm_quiet_wait();
        tick(Duration::from_millis(400)).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        gate.open();
        gate.arm_quiet_wait();
        tick(MAX_WAIT).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_edge_opens_the_gate_even_when_the_quiet_wait_was_restarted() {
        let gate = StartupDeferral::default();
        let (count, work) = counting();
        gate.schedule(Box::new(work));
        gate.arm_quiet_wait();
        gate.request_left();
        gate.request_left();
        tick(Duration::from_millis(1)).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}
