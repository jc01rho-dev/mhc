//! The sync engine: one cycle for both directions (sync-design §5). Triggers - startup, an
//! advertised head beyond the applied cursor, a 10 s poll while the event stream is down, a local
//! commit after a 300 ms debounce - only request a cycle; cycles run one at a time. A cycle resumes
//! any journaled work, receives outside the lock, captures and applies under it, then pushes
//! outside it; a stale base receives first and retries.
//!
//! The engine is single-threaded: `start` and the triggers spawn onto the current
//! `tokio::task::LocalSet`.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use super::apply::{advance, apply_verified, capture};
use super::engine_deps::EngineDeps;
use super::error::{EngineError, EngineResult};
use super::failure::{SyncFailure, describe_sync_failure, is_failure_shown};
use super::journal::{CycleStage, EngineState, SyncJournal};
use super::local_signal::{Generation, Signal};
use super::ports::{Cancel, FreezeOutcome, FreezeReason, RefusalCode, StreamHandlers, Unsubscribe};
use super::push::{PushOutcome, push, stale_backoff_ms, system_random};
use super::receive::receive;

pub use super::engine_deps::{CrashInjected, EngineFault, INBOUND_POINTS, OUTBOUND_POINTS};

pub const POLL_MS: u64 = 10_000;
pub const LOCAL_DEBOUNCE_MS: u64 = 300;
/// While the service's client floor refuses this build no trigger starts a cycle; one recheck runs
/// after this long (#14483), so a floor the service lifts without a client update resumes sync.
pub const CLIENT_UPDATE_RECHECK_MS: u64 = 15 * 60_000;
const PUSH_ATTEMPTS: u32 = 3;

/// The one line a stream state change logs: connected, or down with the reason and the poll that
/// stands in (#14476). A dropped stream with no reason says so rather than going quiet.
pub fn stream_line(up: bool, cause: Option<&str>) -> String {
    if up {
        return "connected".to_string();
    }
    format!(
        "down ({}), polling every {} s",
        cause.unwrap_or("dropped"),
        POLL_MS / 1000
    )
}

/// Whether a cycle pulls before it pushes (#14476): with the stream up, the store already loaded,
/// no journaled cycle to resume, and no announced head past the applied cursor there is nothing to
/// pull, and a batch that landed unannounced still comes in through the append's `stale_base`.
pub fn should_pull(
    stream_up: bool,
    was_loaded: bool,
    resumed: bool,
    event_head: u64,
    applied: u64,
) -> bool {
    !(stream_up && was_loaded && !resumed && event_head <= applied)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineStatus {
    Failing {
        failure: SyncFailure,
        since: i64,
        attempts: u64,
    },
    NeverSynced,
    Synced {
        at: i64,
        updated_while_offline: u64,
    },
    Paused {
        seq: u64,
        code: RefusalCode,
    },
    /// The service froze pushes for a key rotation this device could not finish (#12280): sync is
    /// blocked, not synced, until a rotation lands.
    Frozen {
        reason: FreezeReason,
        since: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleReport {
    pub applied: usize,
    pub refused: u64,
    pub pushed: bool,
    pub snapshot: Option<u64>,
    pub waiting: bool,
}

#[derive(Clone)]
struct Failing {
    failure: SyncFailure,
    since: i64,
    attempts: u64,
}

struct Inner {
    stopped: Cell<bool>,
    failing: RefCell<Option<Failing>>,
    shown: RefCell<Option<Failing>>,
    last_error: RefCell<Option<String>>,
    deps: EngineDeps,
    journal: SyncJournal,
    cycles_run: Cell<u64>,
    loaded: Cell<bool>,
    running: Cell<bool>,
    rerun: Cell<bool>,
    event_head: Cell<u64>,
    applied_mirror: Cell<u64>,
    /// The account event stream is up (#14476): while it is down the engine polls every
    /// `POLL_MS`, and with it up and nothing announced past the applied cursor a cycle skips the
    /// pull.
    stream_up: Cell<bool>,
    /// The stream line last logged, so each change of state or cause is logged once.
    stream_shown: RefCell<Option<String>>,
    /// The open service freeze and when this device first saw it.
    frozen: Cell<Option<(FreezeReason, i64)>>,
    /// Bumped whenever a cycle settles (successfully or not).
    settled: Generation,
    /// Bumped on every successful cycle, carrying its report.
    reports: Generation,
    last_report: RefCell<Option<CycleReport>>,
    unsubscribe: RefCell<Option<Unsubscribe>>,
    cancel_poll: RefCell<Option<Cancel>>,
    cancel_debounce: RefCell<Option<Cancel>>,
    /// The paced recheck armed while the client floor refuses this build (#14483).
    cancel_recheck: RefCell<Option<Cancel>>,
}

pub struct SyncEngine {
    inner: Rc<Inner>,
}

impl SyncEngine {
    pub fn new(deps: EngineDeps) -> Self {
        let journal = SyncJournal::new(deps.repo.git_dir());
        Self {
            inner: Rc::new(Inner {
                deps,
                stopped: Cell::new(false),
                failing: RefCell::new(None),
                shown: RefCell::new(None),
                last_error: RefCell::new(None),
                journal,
                cycles_run: Cell::new(0),
                loaded: Cell::new(false),
                running: Cell::new(false),
                rerun: Cell::new(false),
                event_head: Cell::new(0),
                applied_mirror: Cell::new(0),
                stream_up: Cell::new(false),
                stream_shown: RefCell::new(None),
                frozen: Cell::new(None),
                settled: Generation::default(),
                reports: Generation::default(),
                last_report: RefCell::new(None),
                unsubscribe: RefCell::new(None),
                cancel_poll: RefCell::new(None),
                cancel_debounce: RefCell::new(None),
                cancel_recheck: RefCell::new(None),
            }),
        }
    }

    pub fn journal(&self) -> &SyncJournal {
        &self.inner.journal
    }

    pub fn cycles_run(&self) -> u64 {
        self.inner.cycles_run.get()
    }

    pub fn state(&self) -> EngineResult<EngineState> {
        self.inner.journal.state()
    }

    /// What a UI shows: paused at a refused entry, else the last successful sync.
    pub fn status(&self) -> EngineResult<EngineStatus> {
        if let Some(failing) = self.inner.shown.borrow().as_ref() {
            return Ok(EngineStatus::Failing {
                failure: failing.failure.clone(),
                since: failing.since,
                attempts: failing.attempts,
            });
        }
        let s = self.inner.journal.state()?;
        if let Some(p) = s.paused {
            return Ok(EngineStatus::Paused {
                seq: p.seq,
                code: p.code,
            });
        }
        if let Some((reason, since)) = self.inner.frozen.get() {
            return Ok(EngineStatus::Frozen { reason, since });
        }
        Ok(match s.last_synced_at {
            None => EngineStatus::NeverSynced,
            Some(at) => EngineStatus::Synced {
                at,
                updated_while_offline: s.updated_while_offline,
            },
        })
    }

    pub fn start(&self) {
        self.inner.stopped.set(false);
        let advanced = Rc::downgrade(&self.inner);
        let connected = Rc::downgrade(&self.inner);
        let unsubscribe = self.inner.deps.transport.subscribe(StreamHandlers {
            on_advanced: Rc::new(move |head| {
                if let Some(inner) = advanced.upgrade() {
                    inner.event_head.set(inner.event_head.get().max(head));
                    if head > inner.applied_mirror.get() {
                        Inner::request(&inner);
                    }
                }
            }),
            on_connected: Rc::new(move |up: bool, cause: Option<&str>| {
                if let Some(inner) = connected.upgrade() {
                    Inner::stream_changed(&inner, up, cause);
                }
            }),
        });
        *self.inner.unsubscribe.borrow_mut() = Some(unsubscribe);
        // A (re)start always tries once, even on a device a previous run saw floored (#14483).
        Inner::request_recheck(&self.inner);
    }

    /// Stops the triggers and waits for a running cycle to settle.
    pub async fn stop(&self) {
        self.inner.stopped.set(true);
        self.inner.rerun.set(false);
        if let Some(unsubscribe) = self.inner.unsubscribe.borrow_mut().take() {
            unsubscribe();
        }
        self.inner.stop_polling();
        if let Some(cancel) = self.inner.cancel_debounce.borrow_mut().take() {
            cancel();
        }
        if let Some(cancel) = self.inner.cancel_recheck.borrow_mut().take() {
            cancel();
        }
        while self.inner.running.get() {
            let seen = self.inner.settled.current();
            self.inner.settled.changed(seen).await;
        }
    }

    pub fn notify_local_commit(&self) {
        if self.inner.stopped.get() {
            return;
        }
        if let Some(cancel) = self.inner.cancel_debounce.borrow_mut().take() {
            cancel();
        }
        let weak = Rc::downgrade(&self.inner);
        let cancel = self.inner.deps.clock.after(
            LOCAL_DEBOUNCE_MS,
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.cancel_debounce.borrow_mut().take();
                    Inner::request(&inner);
                }
            }),
        );
        *self.inner.cancel_debounce.borrow_mut() = Some(cancel);
    }

    /// The next successful cycle's report (the running cycle's when one is running).
    pub async fn next_cycle(&self) -> EngineResult<CycleReport> {
        let mut seen = self.inner.reports.current();
        loop {
            self.inner.reports.changed(seen).await;
            seen = self.inner.reports.current();
            if let Some(error) = self.inner.last_error.borrow().as_ref() {
                return Err(EngineError::Other(error.clone()));
            }
            if let Some(report) = self.inner.last_report.borrow().clone() {
                return Ok(report);
            }
        }
    }

    /// Runs one cycle after any running one has settled.
    pub async fn run_cycle(&self) -> EngineResult<CycleReport> {
        Inner::run_cycle(&self.inner).await
    }
}

impl Inner {
    async fn run_cycle(this: &Rc<Self>) -> EngineResult<CycleReport> {
        while this.running.get() {
            let seen = this.settled.current();
            this.settled.changed(seen).await;
        }
        if this.stopped.get() {
            return Ok(CycleReport {
                applied: 0,
                refused: 0,
                pushed: false,
                snapshot: None,
                waiting: true,
            });
        }
        this.running.set(true);
        let outcome = this.cycle().await;
        this.running.set(false);
        let before = this.shown_key();
        match &outcome {
            Ok(report) => {
                *this.failing.borrow_mut() = None;
                *this.shown.borrow_mut() = None;
                *this.last_error.borrow_mut() = None;
                *this.last_report.borrow_mut() = Some(report.clone());
            }
            Err(error) => {
                let failure = describe_sync_failure(error);
                let previous = this.failing.borrow().clone();
                let (since, attempts) = previous
                    .filter(|p| p.failure.kind == failure.kind)
                    .map_or((this.deps.clock.now(), 1), |p| (p.since, p.attempts + 1));
                let failing = Failing {
                    failure,
                    since,
                    attempts,
                };
                if is_failure_shown(failing.failure.kind, attempts) {
                    *this.shown.borrow_mut() = Some(failing.clone());
                }
                *this.failing.borrow_mut() = Some(failing);
                *this.last_error.borrow_mut() = Some(error.to_string());
            }
        }
        if before != this.shown_key()
            && let Some(notify) = &this.deps.on_status_change
        {
            notify();
        }
        this.reports.bump();
        this.settled.bump();
        if this.update_required() {
            // A floored device waits for the paced recheck instead of rerunning (#14483).
            this.rerun.set(false);
            Self::recheck_later(this);
        } else if this.rerun.get()
            && (outcome.is_err() || this.event_head.get() > this.applied_mirror.get())
        {
            this.rerun.set(false);
            Self::request(this);
        }
        outcome
    }

    fn shown_key(&self) -> Option<(super::failure::SyncFailureKind, String)> {
        self.shown
            .borrow()
            .as_ref()
            .map(|f| (f.failure.kind, f.failure.action.clone()))
    }

    fn request(this: &Rc<Self>) {
        Self::request_with(this, false);
    }

    /// The paced recheck: the one trigger that runs while the client floor refuses this build.
    fn request_recheck(this: &Rc<Self>) {
        Self::request_with(this, true);
    }

    fn request_with(this: &Rc<Self>, recheck: bool) {
        // A floored device starts no cycle but the recheck (#14483): retrying on every edit or
        // stream event only burns requests against a floor that clears on an update.
        if this.stopped.get() || (!recheck && this.update_required()) {
            return;
        }
        if this.running.get() {
            this.rerun.set(true);
            return;
        }
        let inner = this.clone();
        tokio::task::spawn_local(async move {
            if let Err(error) = Self::run_cycle(&inner).await {
                inner.deps.log_line(&format!("sync cycle failed: {error}"));
            }
        });
    }

    /// Whether the last failed cycle was the service's client floor (#14483): only an update
    /// lifts it, so triggers are ignored until the paced recheck.
    fn update_required(&self) -> bool {
        self.failing.borrow().as_ref().is_some_and(|f| {
            f.failure.kind == super::failure::SyncFailureKind::ClientUpdateRequired
        })
    }

    /// Arms the one recheck a floored device waits for, replacing any pending one.
    fn recheck_later(this: &Rc<Self>) {
        if let Some(cancel) = this.cancel_recheck.borrow_mut().take() {
            cancel();
        }
        if this.stopped.get() {
            return;
        }
        let weak: Weak<Self> = Rc::downgrade(this);
        let cancel = this.deps.clock.after(
            CLIENT_UPDATE_RECHECK_MS,
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.cancel_recheck.borrow_mut().take();
                    Self::request_recheck(&inner);
                }
            }),
        );
        *this.cancel_recheck.borrow_mut() = Some(cancel);
    }

    /// A journal names the device peer it was created under. One from another peer arrived with a
    /// copied repo: its pending ops are that device's to push, so it is retired, never resumed.
    fn claim_journal(&self) -> EngineResult<()> {
        let peer = self.deps.store.peer()?;
        let owner = self.journal.state()?.peer;
        if let Some(owner) = &owner
            && *owner != peer
        {
            self.deps.log_line(&format!(
                "sync: journal belongs to peer {owner}, this device is {peer}; retiring it"
            ));
            self.journal.retire()?;
        }
        if owner.as_deref() != Some(peer.as_str()) {
            self.journal.update_state(|s| s.peer = Some(peer.clone()))?;
        }
        Ok(())
    }

    async fn sleep(&self, ms: u64) {
        let signal = Signal::default();
        let fire = signal.clone();
        // The cancel handle is dropped: a backoff sleep always runs to its end.
        let _cancel = self.deps.clock.after(ms, Box::new(move || fire.fire()));
        signal.wait().await;
    }

    /// The poll that stands in while the event stream is down. A stream that keeps failing its
    /// retries never pushes it back: one poll is armed at a time, and each one re-arms the next.
    fn poll(this: &Rc<Self>) {
        if this.stopped.get() || this.cancel_poll.borrow().is_some() {
            return;
        }
        let weak: Weak<Self> = Rc::downgrade(this);
        let cancel = this.deps.clock.after(
            POLL_MS,
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.cancel_poll.borrow_mut().take();
                    Self::request(&inner);
                    Self::poll(&inner);
                }
            }),
        );
        *this.cancel_poll.borrow_mut() = Some(cancel);
    }

    /// Where the stream stands (#14476): `up` connected (true) or down (false), `cause` naming why
    /// it is down when the transport knows (the HTTP status and code, or the failure). Each change
    /// of state or cause is logged once, so a slow delivery is told apart from a stream that never
    /// connects; connected cancels the poll, down arms it once.
    fn stream_changed(this: &Rc<Self>, up: bool, cause: Option<&str>) {
        this.stream_up.set(up);
        let shown = stream_line(up, cause);
        let changed = this.stream_shown.borrow().as_deref() != Some(shown.as_str());
        if changed {
            this.deps.log_line(&format!("sync event stream {shown}"));
            *this.stream_shown.borrow_mut() = Some(shown);
        }
        if up {
            this.stop_polling();
        } else {
            Self::poll(this);
        }
    }

    fn stop_polling(&self) {
        if let Some(cancel) = self.cancel_poll.borrow_mut().take() {
            cancel();
        }
    }

    async fn inbound(
        &self,
        pull: bool,
        refused: &mut u64,
        snapshot: &mut Option<u64>,
        applied: &mut usize,
        memories: &mut usize,
    ) -> EngineResult<()> {
        let deps = &self.deps;
        let journal = &self.journal;
        if pull {
            let got = receive(deps, journal).await?;
            *refused += got.refused;
            *snapshot = got.snapshot.or(*snapshot);
        }
        let mut done = None;
        deps.lock.with_lock(&mut || {
            capture(deps, journal, None)?;
            done = Some(apply_verified(deps, journal)?);
            Ok(())
        })?;
        if let Some(done) = done {
            *applied += done.batches;
            *memories += done.memories;
        }
        Ok(())
    }

    /// Records what a settle found: a freeze keeps the moment it was first seen, anything else ends it.
    fn note_freeze(&self, outcome: FreezeOutcome) {
        let next = match outcome {
            FreezeOutcome::Frozen(reason) => Some((
                reason,
                self.frozen
                    .get()
                    .map_or_else(|| self.deps.clock.now(), |(_, since)| since),
            )),
            _ => None,
        };
        if next != self.frozen.get() {
            self.frozen.set(next);
            if let Some(notify) = &self.deps.on_status_change {
                notify();
            }
        }
    }

    async fn cycle(&self) -> EngineResult<CycleReport> {
        let deps = &self.deps;
        let journal = &self.journal;
        let was_loaded = self.loaded.get();
        if !was_loaded {
            deps.store.load()?;
            self.claim_journal()?;
            self.loaded.set(true);
        }
        let head = self.event_head.get().max(journal.state()?.event_head);
        let before = journal.update_state(|s| s.event_head = head)?;
        let resumed_cycle = before.cycle.is_some();
        if let Some(resumed) = before.cycle {
            deps.lock.with_lock(&mut || {
                // A cycle resumed at merged re-renders its keys over the working files: capture any
                // edit made since the crash first, so it merges into the doc instead of being
                // overwritten.
                if resumed.stage == CycleStage::Merged {
                    capture(deps, journal, Some(&resumed))?;
                }
                advance(deps, journal, resumed.clone())
            })?;
        }
        let (mut applied, mut memories, mut refused, mut snapshot) = (0usize, 0usize, 0u64, None);
        // With the stream up and no head announced past the applied cursor there is nothing to
        // pull: the push goes out at once, and a batch that landed unannounced still comes in
        // through the append's stale_base (#14476).
        let pull = should_pull(
            self.stream_up.get(),
            was_loaded,
            resumed_cycle,
            self.event_head.get(),
            self.applied_mirror.get(),
        );
        self.inbound(
            pull,
            &mut refused,
            &mut snapshot,
            &mut applied,
            &mut memories,
        )
        .await?;
        let mut pushed = false;
        let random: Rc<dyn Fn() -> f64> = deps
            .random
            .clone()
            .unwrap_or_else(|| Rc::new(system_random));
        for attempt in 0..PUSH_ATTEMPTS {
            let outcome = push(deps, journal).await?;
            if outcome != PushOutcome::Stale {
                pushed = outcome == PushOutcome::Pushed;
                if pushed {
                    self.frozen.set(None);
                }
                break;
            }
            // A push refused `stale_base` asks the session's settler first: while a rotation is
            // pending the device rotates or waits instead of retrying (#12280).
            let settled = match &deps.freeze {
                Some(freeze) => Some(freeze.settle().await),
                None => None,
            };
            if let Some(outcome) = settled {
                self.note_freeze(outcome);
                if matches!(outcome, FreezeOutcome::Frozen(_)) {
                    break;
                }
            }
            if !settled.is_some_and(FreezeOutcome::ended) {
                self.sleep(stale_backoff_ms(attempt, random.as_ref())).await;
            }
            self.inbound(
                true,
                &mut refused,
                &mut snapshot,
                &mut applied,
                &mut memories,
            )
            .await?;
        }
        if refused == 0 {
            let now = deps.clock.now();
            let offline = memories as u64;
            journal.update_state(|s| {
                s.last_synced_at = Some(now);
                s.updated_while_offline = offline;
            })?;
        }
        self.applied_mirror.set(journal.state()?.applied);
        self.cycles_run.set(self.cycles_run.get() + 1);
        Ok(CycleReport {
            applied,
            refused,
            pushed,
            snapshot,
            waiting: false,
        })
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
