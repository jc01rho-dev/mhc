//! Port of senpi `packages/coding-agent/src/core/startup-stall-notice.ts` (senpi#7556).
//!
//! A stdio RPC engine that stays silent during startup leaves a client that gave up after 0 bytes with no
//! trace of where startup stood. While startup is unfinished past the deadline, this writes one stderr line
//! per interval naming the last phase `timings::time()` closed, so the next silent launch names its blocking
//! step instead of guessing at it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::timings::{TimedPhase, last_timed_phase};

/// Below the 15 s a client such as an editor's status probe waits for its first answer, so the line lands first.
pub const RPC_STARTUP_STALL_DEADLINE: Duration = Duration::from_secs(10);

/// A scheduled callback; dropping (or [`StallTimer::cancel`]) stops it.
pub struct StallTimer {
    cancel: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl StallTimer {
    pub fn new(cancel: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            cancel: Some(Box::new(cancel)),
        }
    }

    /// A timer nothing can stop, for a clock that already ran the callback.
    pub fn inert() -> Self {
        Self { cancel: None }
    }

    pub fn cancel(mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

/// Time source and timer for the notice; the process clock reads the monotonic instant and schedules a
/// thread, so a notice never keeps a finished or exiting process alive.
pub trait StartupStallClock: Send + Sync {
    fn now(&self) -> Instant;
    /// Runs `callback` after `after`; the returned [`StallTimer`] cancels it.
    fn schedule(&self, callback: Arc<dyn Fn() + Send + Sync>, after: Duration) -> StallTimer;
}

/// The process clock: `Instant::now()` and one short-lived thread per tick.
pub struct ProcessClock;

impl StartupStallClock for ProcessClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn schedule(&self, callback: Arc<dyn Fn() + Send + Sync>, after: Duration) -> StallTimer {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let spawned = std::thread::Builder::new()
            .name("startup-stall-notice".to_owned())
            .spawn(move || match stopped.recv_timeout(after) {
                // The deadline passed with no cancel: this tick fires.
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => callback(),
                // Cancelled (`ready()`) or already sent: nothing to write.
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) | Ok(()) => {}
            });
        if spawned.is_err() {
            return StallTimer::inert();
        }
        // Dropping the sender is the cancel: the tick thread's `recv_timeout` returns `Disconnected`
        // at once, so a finished startup never waits out the deadline.
        StallTimer::new(move || drop(stop))
    }
}

pub struct StartupStallNoticeOptions {
    pub deadline: Duration,
    /// Line prefix, e.g. `maho rpc`.
    pub label: String,
    pub last_phase: Arc<dyn Fn() -> Option<TimedPhase> + Send + Sync>,
    /// Writes one line; `false` means stderr is gone, so the notice stops instead of retrying.
    pub write: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    pub clock: Arc<dyn StartupStallClock>,
}

struct Inner {
    armed_at: Instant,
    deadline: Duration,
    label: String,
    last_phase: Arc<dyn Fn() -> Option<TimedPhase> + Send + Sync>,
    write: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    clock: Arc<dyn StartupStallClock>,
    /// Set by `ready()`: a tick that already left the clock still writes nothing after startup ended.
    stopped: AtomicBool,
    /// The one timer that can still fire.
    pending: Mutex<Option<StallTimer>>,
}

/// An armed notice. Dropping it, or [`StartupStallNotice::ready`], stops the lines.
pub struct StartupStallNotice {
    inner: Arc<Inner>,
}

impl StartupStallNotice {
    /// senpi `armStartupStallNotice`: writes nothing until the first deadline passes.
    pub fn arm(options: StartupStallNoticeOptions) -> Self {
        let inner = Arc::new(Inner {
            armed_at: options.clock.now(),
            deadline: options.deadline,
            label: options.label,
            last_phase: options.last_phase,
            write: options.write,
            clock: options.clock,
            stopped: AtomicBool::new(false),
            pending: Mutex::new(None),
        });
        Self::schedule(&inner);
        Self { inner }
    }

    fn schedule(inner: &Arc<Inner>) {
        let weak: Weak<Inner> = Arc::downgrade(inner);
        let callback: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(inner) = weak.upgrade() {
                Self::fire(&inner);
            }
        });
        let timer = inner.clock.schedule(callback, inner.deadline);
        // `ready()` may have taken the previous timer while this one was being scheduled.
        let disarmed = {
            let mut pending = inner
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if inner.stopped.load(Ordering::SeqCst) {
                None
            } else {
                pending.replace(timer)
            }
        };
        if let Some(stale) = disarmed {
            stale.cancel();
        }
    }

    fn fire(inner: &Arc<Inner>) {
        if inner.stopped.load(Ordering::SeqCst) {
            return;
        }
        let now = inner.clock.now();
        let line = stall_line(
            &inner.label,
            now.saturating_duration_since(inner.armed_at),
            (inner.last_phase)().as_ref(),
            now,
        );
        if !(inner.write)(&line) {
            // stderr is gone (a hung-up terminal): there is nowhere left to report, so stop.
            inner.stopped.store(true, Ordering::SeqCst);
            return;
        }
        Self::schedule(inner);
    }

    /// Startup finished: no further notice is written.
    pub fn ready(&self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        let timer = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(timer) = timer {
            timer.cancel();
        }
    }
}

impl Drop for StartupStallNotice {
    fn drop(&mut self) {
        self.ready();
    }
}

/// One stderr line: how long startup has run, and the last phase it completed (`None`: no mark yet).
pub fn stall_line(
    label: &str,
    elapsed: Duration,
    phase: Option<&TimedPhase>,
    now: Instant,
) -> String {
    let where_ = match phase {
        None => "no startup phase has completed yet".to_owned(),
        Some(phase) => format!(
            "last completed phase: {} ({:.1}s ago)",
            phase.label,
            now.saturating_duration_since(phase.at).as_secs_f64(),
        ),
    };
    format!(
        "{label}: startup has not finished after {:.0}s; {where_}\n",
        elapsed.as_secs_f64()
    )
}

/// A single-session stdio RPC launch (`--mode rpc` / `--mode=rpc`); a `--multi-session` host serves
/// sockets instead.
pub fn is_stdio_rpc_launch(args: &[String]) -> bool {
    if args.iter().any(|arg| arg == "--multi-session") {
        return false;
    }
    args.iter().enumerate().any(|(index, arg)| {
        arg == "--mode=rpc"
            || (arg == "--mode" && args.get(index + 1).is_some_and(|next| next == "rpc"))
    })
}

/// The notice a stdio RPC launch arms in `main()`: one line per deadline on stderr, named for this
/// product, naming the last phase `timings::time()` closed.
pub fn arm_process_notice() -> StartupStallNotice {
    StartupStallNotice::arm(StartupStallNoticeOptions {
        deadline: RPC_STARTUP_STALL_DEADLINE,
        label: format!("{} rpc", crate::config::app_name()),
        last_phase: Arc::new(last_timed_phase),
        write: Arc::new(write_stderr_best_effort),
        clock: Arc::new(ProcessClock),
    })
}

/// Writes one notice line; a hung-up stderr reports `false` so the notice stops.
fn write_stderr_best_effort(line: &str) -> bool {
    use std::io::Write;
    std::io::stderr().lock().write_all(line.as_bytes()).is_ok()
}
#[cfg(test)]
mod tests {
    use super::*;

    /// A clock the test advances by hand, so every line is asserted at an exact instant. Its state is
    /// shared (`Arc`) so a scheduled timer keeps a handle of its own to drop its pending entry with.
    #[derive(Clone)]
    struct ManualClock {
        state: Arc<ManualClockState>,
    }

    struct ManualClockState {
        current: Mutex<Instant>,
        pending: Mutex<Vec<ScheduledTick>>,
        next_id: Mutex<u64>,
    }

    /// One scheduled callback: its id, the instant it is due, and what it runs.
    type ScheduledTick = (u64, Instant, Arc<dyn Fn() + Send + Sync>);

    impl ManualClock {
        fn start(start: Instant) -> Self {
            Self {
                state: Arc::new(ManualClockState {
                    current: Mutex::new(start),
                    pending: Mutex::new(Vec::new()),
                    next_id: Mutex::new(0),
                }),
            }
        }

        fn advance(&self, delta: Duration) {
            let target = *self.state.current.lock().expect("clock") + delta;
            loop {
                let due = {
                    let mut pending = self.state.pending.lock().expect("pending");
                    let next = pending
                        .iter()
                        .enumerate()
                        .filter(|(_, (_, at, _))| *at <= target)
                        .min_by_key(|(_, (_, at, _))| *at)
                        .map(|(index, _)| index);
                    next.map(|index| pending.remove(index))
                };
                let Some((_, at, callback)) = due else { break };
                *self.state.current.lock().expect("clock") = at;
                callback();
            }
            *self.state.current.lock().expect("clock") = target;
        }

        fn cancel(&self, id: u64) {
            self.state
                .pending
                .lock()
                .expect("pending")
                .retain(|(entry, _, _)| *entry != id);
        }
    }

    impl StartupStallClock for ManualClock {
        fn now(&self) -> Instant {
            *self.state.current.lock().expect("clock")
        }

        fn schedule(&self, callback: Arc<dyn Fn() + Send + Sync>, after: Duration) -> StallTimer {
            let at = self.now() + after;
            let id = {
                let mut next = self.state.next_id.lock().expect("id");
                *next += 1;
                *next
            };
            self.state
                .pending
                .lock()
                .expect("pending")
                .push((id, at, callback));
            let clock = self.clone();
            StallTimer::new(move || clock.cancel(id))
        }
    }

    /// The notice takes a `dyn` clock; a test's manual clock is one.
    fn startup_clock(clock: &ManualClock) -> Arc<dyn StartupStallClock> {
        Arc::new(clock.clone())
    }

    fn manual_clock(start: Instant) -> ManualClock {
        ManualClock::start(start)
    }

    fn arm(
        clock: &ManualClock,
        phase: Option<TimedPhase>,
    ) -> (StartupStallNotice, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let phase = Arc::new(Mutex::new(phase));
        let notice = StartupStallNotice::arm(StartupStallNoticeOptions {
            deadline: RPC_STARTUP_STALL_DEADLINE,
            label: "maho rpc".to_owned(),
            last_phase: Arc::new(move || phase.lock().expect("phase").clone()),
            write: Arc::new(move |line| {
                sink.lock().expect("lines").push(line.to_owned());
                true
            }),
            clock: startup_clock(clock),
        });
        (notice, lines)
    }

    #[test]
    fn a_stdio_rpc_launch_is_recognised() {
        let args = |argv: &[&str]| argv.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert!(is_stdio_rpc_launch(&args(&["--mode", "rpc"])));
        assert!(is_stdio_rpc_launch(&args(&["--mode=rpc", "--no-session"])));
        assert!(is_stdio_rpc_launch(&args(&[
            "--offline",
            "--mode",
            "rpc",
            "--extension",
            "x.ts"
        ])));
        assert!(!is_stdio_rpc_launch(&args(&[
            "--mode",
            "rpc",
            "--multi-session",
            "--listen",
            "unix:///tmp/h.sock"
        ])));
        assert!(!is_stdio_rpc_launch(&args(&["--mode", "json"])));
        assert!(!is_stdio_rpc_launch(&args(&["-p", "hello"])));
        assert!(!is_stdio_rpc_launch(&args(&[])));
    }

    /// senpi test `7556-rpc-startup-stall-notice.test.ts`: the first line lands at the deadline, and it
    /// names the last completed phase and how long ago that was.
    #[test]
    fn the_first_line_names_the_last_completed_phase_at_the_deadline() {
        let start = Instant::now();
        let clock = manual_clock(start);
        let (_notice, lines) = arm(
            &clock,
            Some(TimedPhase {
                label: "createSessionManager".to_owned(),
                at: start + Duration::from_millis(1_500),
            }),
        );
        clock.advance(Duration::from_millis(9_999));
        assert!(lines.lock().expect("lines").is_empty());
        clock.advance(Duration::from_millis(1));
        assert_eq!(
            *lines.lock().expect("lines"),
            [
                "maho rpc: startup has not finished after 10s; last completed phase: createSessionManager (8.5s ago)\n"
            ]
        );
    }

    /// senpi test: the notice repeats every interval, with the phase reached by then.
    #[test]
    fn the_notice_repeats_every_interval_with_the_phase_reached_by_then() {
        let start = Instant::now();
        let clock = manual_clock(start);
        let phase = Arc::new(Mutex::new(Some(TimedPhase {
            label: "runMigrations".to_owned(),
            at: start + Duration::from_millis(500),
        })));
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let current = phase.clone();
        let _notice = StartupStallNotice::arm(StartupStallNoticeOptions {
            deadline: RPC_STARTUP_STALL_DEADLINE,
            label: "maho rpc".to_owned(),
            last_phase: Arc::new(move || current.lock().expect("phase").clone()),
            write: Arc::new(move |line| {
                sink.lock().expect("lines").push(line.to_owned());
                true
            }),
            clock: startup_clock(&clock),
        });
        clock.advance(Duration::from_millis(10_000));
        *phase.lock().expect("phase") = Some(TimedPhase {
            label: "createRuntime".to_owned(),
            at: start + Duration::from_millis(12_000),
        });
        clock.advance(Duration::from_millis(10_000));
        assert_eq!(
            *lines.lock().expect("lines"),
            [
                "maho rpc: startup has not finished after 10s; last completed phase: runMigrations (9.5s ago)\n",
                "maho rpc: startup has not finished after 20s; last completed phase: createRuntime (8.0s ago)\n",
            ]
        );
    }

    /// senpi test: a stall before the first mark says no phase has completed.
    #[test]
    fn a_stall_before_the_first_mark_says_so() {
        let clock = Arc::new(ManualClock::start(Instant::now()));
        let (_notice, lines) = arm(&clock, None);
        clock.advance(Duration::from_millis(10_000));
        assert_eq!(
            *lines.lock().expect("lines"),
            ["maho rpc: startup has not finished after 10s; no startup phase has completed yet\n"]
        );
    }

    /// senpi test: nothing is written once startup is ready, before or after a notice.
    #[test]
    fn a_ready_startup_stops_the_notice() {
        let start = Instant::now();
        let early = manual_clock(start);
        let (quiet, quiet_lines) = arm(
            &early,
            Some(TimedPhase {
                label: "parseArgs".to_owned(),
                at: start,
            }),
        );
        early.advance(Duration::from_millis(3_000));
        quiet.ready();
        early.advance(Duration::from_millis(60_000));
        assert!(quiet_lines.lock().expect("lines").is_empty());

        let late = manual_clock(start);
        let (once, once_lines) = arm(
            &late,
            Some(TimedPhase {
                label: "parseArgs".to_owned(),
                at: start,
            }),
        );
        late.advance(Duration::from_millis(10_000));
        once.ready();
        late.advance(Duration::from_millis(60_000));
        assert_eq!(once_lines.lock().expect("lines").len(), 1);
    }

    #[test]
    fn the_line_names_the_phase_and_the_elapsed_time() {
        let now = Instant::now();
        let phase = TimedPhase {
            label: "createSessionManager".to_owned(),
            at: now,
        };
        assert_eq!(
            stall_line(
                "maho rpc",
                Duration::from_millis(10_000),
                Some(&phase),
                now + Duration::from_millis(8_500)
            ),
            "maho rpc: startup has not finished after 10s; last completed phase: createSessionManager (8.5s ago)\n"
        );
    }
}
