//! One observer registration, shared by the caller that asks for it and the AX thread that
//! makes it. Whichever side settles it first decides for both: the caller gives up at its
//! deadline (the registration is then abandoned and the thread keeps nothing it made for it),
//! or the thread answers first (the caller returns that answer). The caller's answer and the
//! thread's kept set therefore never disagree, and a process already kept answers `true` without a
//! second observer. A pid says nothing about the process: macOS gives it to another one later.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Pending,
    /// The caller stopped waiting before the thread answered.
    Abandoned,
    Answered(bool),
}

/// One registration request; clones share its state.
#[derive(Debug, Clone)]
pub struct Registration {
    shared: Arc<(Mutex<State>, Condvar)>,
    until: Instant,
}

impl Registration {
    /// A request the caller waits on until `until`.
    #[must_use]
    pub fn new(until: Instant) -> Self {
        Self {
            shared: Arc::new((Mutex::new(State::Pending), Condvar::new())),
            until,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The caller's answer: the thread's when it answers by `until`; otherwise the request is
    /// abandoned and the answer is `false`.
    #[must_use]
    pub fn wait(&self) -> bool {
        let mut state = self.state();
        loop {
            match *state {
                State::Answered(kept) => return kept,
                State::Abandoned => return false,
                State::Pending => {
                    let Some(left) = remaining(self.until) else {
                        *state = State::Abandoned;
                        return false;
                    };
                    state = self
                        .shared
                        .1
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            }
        }
    }

    /// The time the thread may still spend making this registration; `None` once the caller
    /// stopped waiting or its deadline passed.
    #[must_use]
    pub fn left(&self) -> Option<Duration> {
        if *self.state() == State::Pending {
            remaining(self.until)
        } else {
            None
        }
    }

    /// The caller giving up before the thread answered (what [`Self::wait`] does at `until`).
    #[cfg(test)]
    pub fn abandon(&self) {
        let mut state = self.state();
        if *state == State::Pending {
            *state = State::Abandoned;
        }
    }

    /// The thread's answer; `true` only when the caller still waits for it and `kept` is true.
    pub(crate) fn answer(&self, kept: bool) -> bool {
        let mut state = self.state();
        if *state != State::Pending {
            return false;
        }
        *state = State::Answered(kept);
        self.shared.1.notify_all();
        kept
    }
}

fn remaining(until: Instant) -> Option<Duration> {
    until
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
}

/// The observers the AX thread keeps, one per pid, each with the start of the process it observes.
#[derive(Debug)]
pub struct Kept<T> {
    by_pid: BTreeMap<u32, (u64, T)>,
}

impl<T> Default for Kept<T> {
    fn default() -> Self {
        Self {
            by_pid: BTreeMap::new(),
        }
    }
}

impl<T> Kept<T> {
    /// Settles `registration` for the process that has `pid` since `start`, and returns the observer it
    /// newly kept with the one of an earlier process it replaced. A process already kept answers
    /// `true` and makes nothing; an abandoned or overdue request makes nothing;
    /// otherwise `make` builds the observer (bounded by `registration.left()`), and it is kept
    /// only when the caller still waits for the answer, else it is dropped here.
    pub fn register(
        &mut self,
        (pid, start): (u32, u64),
        registration: &Registration,
        make: impl FnOnce(&Registration) -> Option<T>,
    ) -> Option<(&T, Option<T>)> {
        if self
            .by_pid
            .get(&pid)
            .is_some_and(|(kept, _)| *kept == start)
        {
            registration.answer(true);
            return None;
        }
        let made = registration.left().and_then(|_| make(registration));
        let Some(made) = made else {
            registration.answer(false);
            return None;
        };
        if !registration.answer(true) {
            return None;
        }
        let replaced = self.by_pid.insert(pid, (start, made));
        let (_, made) = self.by_pid.get(&pid)?;
        Some((made, replaced.map(|(_, old)| old)))
    }

    /// Drops the observer kept for `pid` when it watches a process other than `start`.
    pub fn remove_other_process(&mut self, pid: u32, start: u64) -> Option<T> {
        if self
            .by_pid
            .get(&pid)
            .is_some_and(|(kept, _)| *kept != start)
        {
            self.by_pid.remove(&pid).map(|(_, kept)| kept)
        } else {
            None
        }
    }

    /// Drops the observer kept for `pid`, if any.
    pub fn remove(&mut self, pid: u32) -> Option<T> {
        self.by_pid.remove(&pid).map(|(_, kept)| kept)
    }

    #[must_use]
    pub fn contains(&self, pid: u32) -> bool {
        self.by_pid.contains_key(&pid)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.by_pid.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_pid.is_empty()
    }
}

/// The run-loop source and observer calls of a registration, behind a seam so the source
/// replacement order on a reused pid is testable without a live AX observer.
pub trait AxSeam {
    type KeptObserver;
    fn process_start(&mut self, pid: u32) -> Option<u64>;
    fn make_observer(
        &mut self,
        pid: u32,
        registration: &Registration,
    ) -> Option<Self::KeptObserver>;
    fn remove_source(&mut self, observer: &Self::KeptObserver);
    fn add_source(&mut self, observer: &Self::KeptObserver);
}

/// Settles one registration: a process that is gone has no start and nothing to observe, so the
/// observer an earlier process under this pid left is dropped and the caller is answered at
/// once; a replaced process's old run-loop source is removed before the new one is added.
pub fn settle_registration<T, S: AxSeam<KeptObserver = T>>(
    kept: &mut Kept<T>,
    (pid, registration): (u32, Registration),
    seam: &mut S,
) {
    let Some(start) = seam.process_start(pid) else {
        if let Some(old) = kept.remove(pid) {
            seam.remove_source(&old);
        }
        let _ = registration.answer(false);
        return;
    };
    // A different process under this pid is gone even when the new observer cannot be made or
    // the caller stops waiting: its source goes before the new registration is attempted.
    if let Some(old) = kept.remove_other_process(pid, start) {
        seam.remove_source(&old);
    }
    let made = kept.register((pid, start), &registration, |r| seam.make_observer(pid, r));
    let Some((observer, replaced)) = made else {
        return;
    };
    if let Some(old) = &replaced {
        // The old source goes before its refcon does and before the new source is added.
        seam.remove_source(old);
    }
    seam.add_source(observer);
}
