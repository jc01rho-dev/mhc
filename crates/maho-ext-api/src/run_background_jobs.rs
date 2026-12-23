//! Port of senpi packages/coding-agent/src/core/run-background-jobs.ts (senpi#6675).
//!
//! The background jobs each turn started (a bash command run with `run_in_background`, or one that
//! auto-detached), keyed by the turn id (`turn_epoch`) that was running when the job became background.
//! `interrupt { background: "stop" }` stops the jobs of the turn it interrupted, so nothing that turn left
//! running wakes the session later. A job leaves the registry when it ends on its own (`release`) or once it is
//! stopped.
//!
//! The module lives in this crate rather than in `maho-core` because the extension context contract
//! (`ExtensionContext::register_run_background_job`) names `RunBackgroundJob`, and the core depends on this crate.

use crate::{ExtensionContext, ExtensionFailure, ExtensionFuture};
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The kind of background work a job is (senpi `RunBackgroundJob["kind"]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunBackgroundJobKind {
    #[serde(rename = "bash")]
    Bash,
    /// A detached eval cell (senpi#7984); `senpi-codemode` records one when the cell outlives its turn.
    EvalCell,
    /// A delegated background task; `maho-task` exposes it through [`crate::stop_background_jobs`].
    Task,
}

impl RunBackgroundJobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::EvalCell => "eval_cell",
            Self::Task => "task",
        }
    }
}

/// Ends one job without waking the session and fails with the reason it could not. It takes the id of the
/// interrupted turn, or none when the whole set is stopped (senpi#7862).
pub type RunBackgroundJobStop =
    Arc<dyn Fn(Option<String>) -> ExtensionFuture<'static, ()> + Send + Sync>;

/// Drops a recorded job once it ended on its own.
pub type RunBackgroundJobRelease = Box<dyn FnOnce() + Send>;

/// A job the turn started (senpi `RunBackgroundJob`).
#[derive(Clone)]
pub struct RunBackgroundJob {
    pub kind: RunBackgroundJobKind,
    pub id: String,
    pub description: Option<String>,
    pub stop: RunBackgroundJobStop,
}

/// A job as `interrupt { background: "stop" }` names it (senpi `StoppedRunBackgroundJob`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StoppedRunBackgroundJob {
    pub kind: RunBackgroundJobKind,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A job that could not be stopped, with the reason its own stop failed with (senpi `FailedRunBackgroundJob`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FailedRunBackgroundJob {
    #[serde(flatten)]
    pub job: StoppedRunBackgroundJob,
    pub reason: String,
}

/// What `interrupt { background: "stop" }` stopped, and each job it could not stop (senpi `RunBackgroundStopOutcome`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RunBackgroundStopOutcome {
    pub stopped: Vec<StoppedRunBackgroundJob>,
    pub failed: Vec<FailedRunBackgroundJob>,
}

#[derive(Default)]
struct Registered {
    next_id: u64,
    by_turn: BTreeMap<String, Vec<(u64, RunBackgroundJob, bool)>>,
    in_flight: BTreeMap<String, StopSlot>,
}

impl Registered {
    fn receiver_for(
        &self,
        turn_id: &str,
    ) -> Option<tokio::sync::watch::Receiver<Option<RunBackgroundStopOutcome>>> {
        self.in_flight
            .get(turn_id)
            .map(|slot| slot.sender.subscribe())
    }
}

#[derive(Clone)]
struct StopSlot {
    sender: tokio::sync::watch::Sender<Option<RunBackgroundStopOutcome>>,
}

impl StopSlot {
    fn new() -> (
        Self,
        tokio::sync::watch::Receiver<Option<RunBackgroundStopOutcome>>,
    ) {
        let (sender, receiver) = tokio::sync::watch::channel(None);
        (Self { sender }, receiver)
    }

    fn publish(&self, outcome: RunBackgroundStopOutcome) {
        // send_replace stores the value even with no subscriber, so a follower that subscribes after
        // publication still receives it; plain send would drop it.
        self.sender.send_replace(Some(outcome));
    }

    /// What this stop published already, else a receiver that wakes on it. `None` once the slot is gone.
    fn receiver(&self) -> tokio::sync::watch::Receiver<Option<RunBackgroundStopOutcome>> {
        self.sender.subscribe()
    }
}

async fn wait_for_outcome(
    mut receiver: tokio::sync::watch::Receiver<Option<RunBackgroundStopOutcome>>,
) -> RunBackgroundStopOutcome {
    loop {
        if let Some(outcome) = receiver.borrow().clone() {
            return outcome;
        }
        if receiver.changed().await.is_err() {
            return RunBackgroundStopOutcome::default();
        }
    }
}

/// Leaders remove their in-flight slot on drop, including a cancelled stop future, so a later stop can lead again.
/// Dropping also publishes the empty outcome, waking followers that hold only the receiver. A leader that
/// finished normally has already published its real outcome, which drop must not overwrite.
struct InFlightGuard {
    registered: Arc<Mutex<Registered>>,
    turn_id: String,
    slot: StopSlot,
    published: std::sync::atomic::AtomicBool,
}

impl InFlightGuard {
    fn mark_published(&self) {
        self.published
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.published.load(std::sync::atomic::Ordering::SeqCst) {
            self.slot.publish(RunBackgroundStopOutcome::default());
        }
        let mut registered = lock(&self.registered);
        registered.in_flight.remove(&self.turn_id);
    }
}

fn lock(registered: &Mutex<Registered>) -> MutexGuard<'_, Registered> {
    registered.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The in-flight stop key of the whole set. A turn id is always numeric (`turn_epoch`), so it never collides.
const WHOLE_SET: &str = "*";

fn drop_job(registered: &Mutex<Registered>, turn_id: &str, id: u64) {
    let mut registered = lock(registered);
    let Some(jobs) = registered.by_turn.get_mut(turn_id) else {
        return;
    };
    jobs.retain(|(job_id, _, _)| *job_id != id);
    if jobs.is_empty() {
        registered.by_turn.remove(turn_id);
    }
}

/// Clears a job's `stopping` mark when a stop attempt ends without success, including a dropped or
/// panicking stop future, so a later stop retries it instead of skipping it forever.
struct StoppingGuard {
    registered: Arc<Mutex<Registered>>,
    turn_id: String,
    entry_id: u64,
}

impl StoppingGuard {
    fn settled(registered: Arc<Mutex<Registered>>) -> Self {
        Self {
            registered,
            turn_id: String::new(),
            entry_id: 0,
        }
    }

    fn disarm(mut self) {
        self.entry_id = 0;
    }
}

impl Drop for StoppingGuard {
    fn drop(&mut self) {
        if self.entry_id == 0 {
            return;
        }
        let mut registered = lock(&self.registered);
        if let Some(entries) = registered.by_turn.get_mut(&self.turn_id) {
            for (id, _, stopping) in entries.iter_mut() {
                if *id == self.entry_id {
                    *stopping = false;
                }
            }
        }
    }
}

/// The background jobs each turn started (senpi `RunBackgroundJobs`).
#[derive(Clone, Default)]
pub struct RunBackgroundJobs {
    registered: Arc<Mutex<Registered>>,
}

impl RunBackgroundJobs {
    /// Records `job` under `turn_id`; the returned release drops it once it ended on its own.
    pub fn register(&self, turn_id: &str, job: RunBackgroundJob) -> RunBackgroundJobRelease {
        let id = {
            let mut registered = lock(&self.registered);
            registered.next_id += 1;
            let id = registered.next_id;
            registered
                .by_turn
                .entry(turn_id.to_owned())
                .or_default()
                .push((id, job, false));
            id
        };
        let registered = Arc::clone(&self.registered);
        let turn_id = turn_id.to_owned();
        Box::new(move || drop_job(&registered, &turn_id, id))
    }

    /// Stops the jobs `turn_id` started, in start order, and forgets the ones that stopped. A job whose stop
    /// fails stays registered (not stopping) so a later stop retries only it. A concurrent stop for the same
    /// turn waits for the in-flight one and returns its outcome instead of an empty one, so the caller can
    /// tell "nothing was running" from "still settling".
    pub async fn stop(&self, turn_id: &str) -> RunBackgroundStopOutcome {
        enum Decision {
            Wait(tokio::sync::watch::Receiver<Option<RunBackgroundStopOutcome>>),
            Lead(Vec<(u64, RunBackgroundJob)>, StopSlot),
            Empty,
        }
        let decision = {
            let mut registered = lock(&self.registered);
            if let Some(receiver) = registered.receiver_for(turn_id) {
                Decision::Wait(receiver)
            } else {
                let (slot, _) = StopSlot::new();
                registered
                    .in_flight
                    .insert(turn_id.to_owned(), slot.clone());
                match registered.by_turn.get_mut(turn_id) {
                    None => {
                        registered.in_flight.remove(turn_id);
                        Decision::Empty
                    }
                    Some(entries) => {
                        let mut picked = Vec::new();
                        for (id, job, stopping) in entries.iter_mut() {
                            if !*stopping {
                                *stopping = true;
                                picked.push((*id, job.clone()));
                            }
                        }
                        Decision::Lead(picked, slot)
                    }
                }
            }
        };
        let (jobs, slot) = match decision {
            Decision::Wait(receiver) => {
                return wait_for_outcome(receiver).await;
            }
            Decision::Empty => return RunBackgroundStopOutcome::default(),
            Decision::Lead(jobs, slot) => (jobs, slot),
        };
        let in_flight = InFlightGuard {
            registered: Arc::clone(&self.registered),
            turn_id: turn_id.to_owned(),
            slot: slot.clone(),
            published: std::sync::atomic::AtomicBool::new(false),
        };
        let mut outcome = RunBackgroundStopOutcome::default();
        let mut pending: Vec<StoppingGuard> = jobs
            .iter()
            .map(|(entry_id, _)| StoppingGuard {
                registered: Arc::clone(&self.registered),
                turn_id: turn_id.to_owned(),
                entry_id: *entry_id,
            })
            .collect();
        for (index, (entry_id, job)) in jobs.into_iter().enumerate() {
            let named = StoppedRunBackgroundJob {
                kind: job.kind,
                id: job.id.clone(),
                description: job.description.clone(),
            };
            let result = (job.stop)(Some(turn_id.to_owned())).await;
            let guard = std::mem::replace(
                &mut pending[index],
                StoppingGuard::settled(Arc::clone(&self.registered)),
            );
            match result {
                Ok(()) => {
                    guard.disarm();
                    drop_job(&self.registered, turn_id, entry_id);
                    outcome.stopped.push(named);
                }
                Err(failure) => {
                    drop(guard);
                    outcome.failed.push(FailedRunBackgroundJob {
                        job: named,
                        reason: failure.message,
                    });
                }
            }
        }
        slot.publish(outcome.clone());
        in_flight.mark_published();
        outcome
    }

    /// Stops every recorded job, whichever turn (or none) started it: the session's whole background set
    /// (senpi#7862). A job's stop is told no turn, so its exit belongs to no interrupt. Lists keep start order.
    ///
    /// It re-reads the set until nothing live is left, because a job can be registered while this call runs and a
    /// job another stop already has in flight is that stop's to finish, not a gap to answer around. A stop that
    /// waits on an in-flight one finishes it first, then takes whatever is left.
    pub async fn stop_all(&self) -> RunBackgroundStopOutcome {
        /// How many times the set is re-read before the call answers what it has: a job registered on every pass
        /// cannot keep the caller here forever.
        const MAX_SNAPSHOTS: usize = 8;
        let mut outcome = RunBackgroundStopOutcome::default();
        for _ in 0..MAX_SNAPSHOTS {
            enum Decision {
                Wait(tokio::sync::watch::Receiver<Option<RunBackgroundStopOutcome>>),
                Lead(Vec<(String, u64, RunBackgroundJob)>, StopSlot),
                Empty,
            }
            let decision = {
                let mut registered = lock(&self.registered);
                if let Some(receiver) = registered.receiver_for(WHOLE_SET) {
                    Decision::Wait(receiver)
                } else {
                    let (slot, _) = StopSlot::new();
                    let mut picked: Vec<(String, u64, RunBackgroundJob)> = Vec::new();
                    // The turns whose jobs another stop already has in flight: that stop is the one to wait for,
                    // never an unrelated turn's.
                    let mut held_by: Vec<String> = Vec::new();
                    // Ids this call already answered: a job that failed to stop stays registered, and reporting it
                    // again on every later snapshot would name it twice.
                    let settled = |id: &str| {
                        outcome.stopped.iter().any(|job| job.id == id)
                            || outcome.failed.iter().any(|failed| failed.job.id == id)
                    };
                    for (turn_id, entries) in registered.by_turn.iter_mut() {
                        for (id, job, stopping) in entries.iter_mut() {
                            if *stopping {
                                if !held_by.iter().any(|held| held == turn_id) {
                                    held_by.push(turn_id.clone());
                                }
                                continue;
                            }
                            if settled(&job.id) {
                                continue;
                            }
                            *stopping = true;
                            picked.push((turn_id.clone(), *id, job.clone()));
                        }
                    }
                    if picked.is_empty() {
                        // Nothing live to take: either the set is empty, or every job is one another stop already
                        // has in flight. That stop's outcome finishes them, so wait for it and read the set again
                        // rather than answering "nothing stopped" while jobs are still being stopped.
                        held_by
                            .iter()
                            .find_map(|turn_id| {
                                registered.in_flight.get(turn_id).map(StopSlot::receiver)
                            })
                            .map_or(Decision::Empty, Decision::Wait)
                    } else {
                        // senpi#7862 keeps start order: registration serial, never the turn id's spelling ("10"
                        // sorts before "2").
                        picked.sort_by_key(|(_, entry_id, _)| *entry_id);
                        registered
                            .in_flight
                            .insert(WHOLE_SET.to_owned(), slot.clone());
                        Decision::Lead(picked, slot)
                    }
                }
            };
            let (jobs, slot) = match decision {
                // Another whole-set stop is running: its outcome is this call's too, then the set is re-read.
                Decision::Wait(receiver) => {
                    let waited = wait_for_outcome(receiver).await;
                    outcome = merge_stop_outcomes(outcome, waited);
                    continue;
                }
                Decision::Empty => return outcome,
                Decision::Lead(jobs, slot) => (jobs, slot),
            };
            let in_flight = InFlightGuard {
                registered: Arc::clone(&self.registered),
                turn_id: WHOLE_SET.to_owned(),
                slot: slot.clone(),
                published: std::sync::atomic::AtomicBool::new(false),
            };
            let mut round = RunBackgroundStopOutcome::default();
            let mut pending: Vec<StoppingGuard> = jobs
                .iter()
                .map(|(turn_id, entry_id, _)| StoppingGuard {
                    registered: Arc::clone(&self.registered),
                    turn_id: turn_id.clone(),
                    entry_id: *entry_id,
                })
                .collect();
            for (index, (turn_id, entry_id, job)) in jobs.into_iter().enumerate() {
                let named = StoppedRunBackgroundJob {
                    kind: job.kind,
                    id: job.id.clone(),
                    description: job.description.clone(),
                };
                // A whole-set stop names no turn (senpi `job.stop(undefined)`).
                let result = (job.stop)(None).await;
                let guard = std::mem::replace(
                    &mut pending[index],
                    StoppingGuard::settled(Arc::clone(&self.registered)),
                );
                match result {
                    Ok(()) => {
                        guard.disarm();
                        drop_job(&self.registered, &turn_id, entry_id);
                        round.stopped.push(named);
                    }
                    Err(failure) => {
                        drop(guard);
                        round.failed.push(FailedRunBackgroundJob {
                            job: named,
                            reason: failure.message,
                        });
                    }
                }
            }
            slot.publish(round.clone());
            in_flight.mark_published();
            outcome = merge_stop_outcomes(outcome, round);
        }
        outcome
    }
}

/// Both outcomes, in the order they were taken: the caller reads one list of what stopped and what did not.
fn merge_stop_outcomes(
    first: RunBackgroundStopOutcome,
    second: RunBackgroundStopOutcome,
) -> RunBackgroundStopOutcome {
    RunBackgroundStopOutcome {
        stopped: first.stopped.into_iter().chain(second.stopped).collect(),
        failed: first.failed.into_iter().chain(second.failed).collect(),
    }
}

impl ExtensionContext {
    /// senpi `ctx.registerRunBackgroundJob`: records a background job under the turn running at that moment, so
    /// `interrupt { background: "stop" }` on that turn stops it. Outside a turn, and on a context no session backs,
    /// nothing is recorded. The returned release drops the job once it ended on its own.
    pub fn register_run_background_job(
        &self,
        job: RunBackgroundJob,
    ) -> Result<RunBackgroundJobRelease, ExtensionFailure> {
        match self.session_manager.extension_context_actions() {
            Some(actions) => {
                actions.assert_active()?;
                Ok(actions.register_run_background_job(job))
            }
            None => Ok(Box::new(|| {})),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(future)
    }

    fn boxed(
        future: impl std::future::Future<Output = Result<(), ExtensionFailure>> + Send + 'static,
    ) -> ExtensionFuture<'static, ()> {
        Box::pin(future)
    }

    fn job(
        id: &str,
        log: &Arc<Mutex<Vec<String>>>,
        outcome: Result<(), &'static str>,
    ) -> RunBackgroundJob {
        let log = Arc::clone(log);
        let job_id = id.to_owned();
        RunBackgroundJob {
            kind: RunBackgroundJobKind::Bash,
            id: id.to_owned(),
            description: Some(format!("{id} description")),
            stop: Arc::new(move |turn_id: Option<String>| {
                let log = Arc::clone(&log);
                let job_id = job_id.clone();
                boxed(async move {
                    log.lock()
                        .unwrap()
                        .push(format!("{job_id}@{}", turn_id.unwrap_or_default()));
                    outcome.map_err(ExtensionFailure::new)
                })
            }),
        }
    }

    #[test]
    fn stops_only_the_named_turns_jobs_in_start_order() {
        let jobs = RunBackgroundJobs::default();
        let log = Arc::default();
        let _first = jobs.register("1", job("a", &log, Ok(())));
        let _other = jobs.register("2", job("other", &log, Ok(())));
        let _second = jobs.register("1", job("b", &log, Ok(())));

        let outcome = block_on(jobs.stop("1"));

        assert_eq!(*log.lock().unwrap(), ["a@1", "b@1"]);
        assert_eq!(
            outcome
                .stopped
                .iter()
                .map(|job| job.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(
            outcome.stopped[0].description.as_deref(),
            Some("a description")
        );
        assert!(outcome.failed.is_empty());
        assert_eq!(
            block_on(jobs.stop("1")),
            RunBackgroundStopOutcome::default()
        );
        assert_eq!(block_on(jobs.stop("2")).stopped.len(), 1);
    }

    #[test]
    fn a_job_that_cannot_stop_is_named_with_its_reason_and_the_rest_still_stop() {
        let jobs = RunBackgroundJobs::default();
        let log = Arc::default();
        let _stuck = jobs.register("7", job("a", &log, Err("still running after the stop")));
        let _fine = jobs.register("7", job("b", &log, Ok(())));

        let outcome = block_on(jobs.stop("7"));

        assert_eq!(*log.lock().unwrap(), ["a@7", "b@7"]);
        assert_eq!(
            serde_json::to_value(&outcome).unwrap(),
            json!({
                "stopped": [{"kind": "bash", "id": "b", "description": "b description"}],
                "failed": [{
                    "kind": "bash",
                    "id": "a",
                    "description": "a description",
                    "reason": "still running after the stop"
                }]
            })
        );
    }

    #[test]
    fn a_failed_stop_is_retained_and_retried_without_double_stopping() {
        let jobs = RunBackgroundJobs::default();
        let gate = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(tokio::sync::Notify::new());
        let attempts = Arc::new(Mutex::new(0u32));
        let make = |id: &str, fail_first: bool| {
            let gate = Arc::clone(&gate);
            let entered = Arc::clone(&entered);
            let attempts = Arc::clone(&attempts);
            let job_id = id.to_owned();
            RunBackgroundJob {
                kind: RunBackgroundJobKind::Bash,
                id: id.to_owned(),
                description: Some(format!("{id} description")),
                stop: Arc::new(move |_turn_id: Option<String>| {
                    let gate = Arc::clone(&gate);
                    let entered = Arc::clone(&entered);
                    let attempts = Arc::clone(&attempts);
                    let job_id = job_id.clone();
                    boxed(async move {
                        let first_try = {
                            let mut n = attempts.lock().unwrap();
                            *n += 1;
                            *n == 1
                        };
                        if fail_first && first_try {
                            let (tx, rx) = tokio::sync::oneshot::channel();
                            gate.lock().unwrap().push(tx);
                            entered.notify_one();
                            let _ = job_id;
                            rx.await
                                .unwrap_or_else(|_| Err(ExtensionFailure::new("dropped")))
                        } else {
                            Ok(())
                        }
                    })
                }),
            }
        };
        let _retry = jobs.register("7", make("retry", true));
        let _done = jobs.register("7", make("done", false));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let leader = jobs.clone();
        let entered_signal = Arc::clone(&entered);
        runtime.block_on(async move {
            let pending = tokio::spawn(async move { leader.stop("7").await });
            entered_signal.notified().await;
            let follower = jobs.clone();
            let mut concurrent = Box::pin(async move { follower.stop("7").await });
            assert!(futures_poll_once(concurrent.as_mut()).is_none());
            let concurrent = tokio::spawn(concurrent);
            let sender = gate.lock().unwrap().pop().expect("pending stop");
            sender
                .send(Err(ExtensionFailure::new("still running")))
                .expect("release");
            let first = pending.await.expect("leader");
            let shared = concurrent.await.expect("concurrent");
            assert_eq!(shared, first);
            assert_eq!(
                first
                    .stopped
                    .iter()
                    .map(|job| job.id.as_str())
                    .collect::<Vec<_>>(),
                ["done"]
            );
            assert_eq!(first.failed.len(), 1);
            assert_eq!(first.failed[0].reason, "still running");
            let retry = jobs.stop("7").await;
            assert_eq!(
                retry
                    .stopped
                    .iter()
                    .map(|job| job.id.as_str())
                    .collect::<Vec<_>>(),
                ["retry"]
            );
            assert!(retry.failed.is_empty());
            assert_eq!(jobs.stop("7").await, RunBackgroundStopOutcome::default());
        });
    }

    #[test]
    fn a_follower_wakes_when_the_leader_stop_future_is_dropped() {
        let jobs = RunBackgroundJobs::default();
        let entered = Arc::new(tokio::sync::Notify::new());
        let seen = Arc::clone(&entered);
        let _stuck = jobs.register(
            "8",
            RunBackgroundJob {
                kind: RunBackgroundJobKind::Bash,
                id: "slow".into(),
                description: None,
                stop: Arc::new(move |_turn: Option<String>| {
                    let seen = Arc::clone(&seen);
                    boxed(async move {
                        seen.notify_one();
                        std::future::pending::<()>().await;
                        Ok(())
                    })
                }),
            },
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let leader_jobs = jobs.clone();
            let mut leader = Box::pin(async move { leader_jobs.stop("8").await });
            assert!(futures_poll_once(leader.as_mut()).is_none());
            entered.notified().await;
            let follower_jobs = jobs.clone();
            let follower = tokio::spawn(async move { follower_jobs.stop("8").await });
            tokio::task::yield_now().await;
            drop(leader);
            let shared = follower.await.expect("follower");
            assert_eq!(shared, RunBackgroundStopOutcome::default());
        });
    }

    #[test]
    fn a_slot_published_without_a_subscriber_still_delivers_to_a_late_waiter() {
        let (slot, receiver) = StopSlot::new();
        drop(receiver);
        let outcome = RunBackgroundStopOutcome {
            stopped: vec![StoppedRunBackgroundJob {
                kind: RunBackgroundJobKind::Bash,
                id: "late".into(),
                description: None,
            }],
            failed: Vec::new(),
        };
        slot.publish(outcome.clone());
        let late = block_on(wait_for_outcome(slot.sender.subscribe()));
        assert_eq!(late, outcome);
    }

    #[test]
    fn a_stop_dropped_midway_leaves_the_job_retryable() {
        let jobs = RunBackgroundJobs::default();
        let entered = Arc::new(Mutex::new(0u32));
        let seen = Arc::clone(&entered);
        let _stuck = jobs.register(
            "9",
            RunBackgroundJob {
                kind: RunBackgroundJobKind::Bash,
                id: "slow".into(),
                description: None,
                stop: Arc::new(move |_turn: Option<String>| {
                    let seen = Arc::clone(&seen);
                    boxed(async move {
                        let first = {
                            let mut n = seen.lock().unwrap();
                            *n += 1;
                            *n == 1
                        };
                        if first {
                            std::future::pending::<()>().await;
                        }
                        Ok(())
                    })
                }),
            },
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let mut first = Box::pin(jobs.stop("9"));
            assert!(futures_poll_once(first.as_mut()).is_none());
            drop(first);
            let retried = jobs.stop("9").await;
            assert_eq!(retried.stopped.len(), 1);
            assert_eq!(retried.stopped[0].id, "slow");
        });
        assert_eq!(*entered.lock().unwrap(), 2);
    }

    fn futures_poll_once<F: std::future::Future>(
        mut future: std::pin::Pin<&mut F>,
    ) -> Option<F::Output> {
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(value) => Some(value),
            std::task::Poll::Pending => None,
        }
    }

    /// senpi#7862 review 3: start order is the registration serial, never the turn id's spelling. `"10"` sorts
    /// before `"2"` as a string, so a whole-set stop over turns 2 and 10 must still follow registration order.
    #[test]
    fn the_whole_set_stop_keeps_registration_order_across_turn_ten_and_two() {
        let jobs = RunBackgroundJobs::default();
        let log = Arc::default();
        let _ten = jobs.register("10", job("a", &log, Ok(())));
        let _two = jobs.register("2", job("b", &log, Ok(())));
        let _ten_again = jobs.register("10", job("c", &log, Ok(())));

        let outcome = block_on(jobs.stop_all());

        // Registration order, not the `by_turn` key order ("/10" < "/2" as strings).
        assert_eq!(*log.lock().unwrap(), ["a@", "b@", "c@"]);
        assert_eq!(
            outcome
                .stopped
                .iter()
                .map(|job| job.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
    }

    /// senpi#7862 review 4: a whole-set stop never answers "nothing stopped" while jobs are still being stopped.
    /// While one turn's own stop holds a job in flight, the whole-set stop waits for that outcome, then takes what
    /// is left - here the second job of the same turn, which the turn stop did not claim.
    #[test]
    fn the_whole_set_stop_waits_out_an_in_flight_stop_instead_of_answering_empty() {
        let jobs = RunBackgroundJobs::default();
        let log = Arc::default();
        let entered = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(Mutex::new(Vec::new()));
        // A stop that parks inside its first call, so the caller can run the whole-set stop mid-flight.
        let slow = {
            let entered = Arc::clone(&entered);
            let gate = Arc::clone(&gate);
            RunBackgroundJob {
                kind: RunBackgroundJobKind::Bash,
                id: "slow".into(),
                description: None,
                stop: Arc::new(move |_turn: Option<String>| {
                    let entered = Arc::clone(&entered);
                    let gate = Arc::clone(&gate);
                    boxed(async move {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        gate.lock().unwrap().push(tx);
                        entered.notify_one();
                        let _ = rx.await;
                        Ok::<(), ExtensionFailure>(())
                    })
                }),
            }
        };
        let _slow = jobs.register("2", slow);
        let _other = jobs.register("2", job("other", &log, Ok(())));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let leader = jobs.clone();
        runtime.block_on(async move {
            let turn_stop = tokio::spawn(async move { leader.stop("2").await });
            entered.notified().await;
            // The turn stop holds "slow" in flight and has marked "other" stopping too, so the whole-set stop finds
            // nothing of its own to take. Its first poll must PARK on that in-flight stop, not answer empty.
            let mut whole = Box::pin(jobs.stop_all());
            assert!(
                futures_poll_once(whole.as_mut()).is_none(),
                "a whole-set stop must not answer while a stop it waits on is in flight"
            );
            // Release the held stop, so the wait ends and the whole-set stop answers what that stop settled.
            let sender = gate.lock().unwrap().pop().expect("the held stop");
            let _ = sender.send(());
            let whole = whole.await;
            let _turn = turn_stop.await.unwrap();
            assert_eq!(
                whole
                    .stopped
                    .iter()
                    .map(|job| job.id.as_str())
                    .collect::<Vec<_>>(),
                ["slow", "other"],
                "the in-flight stop's own outcome is the whole-set stop's answer"
            );
        });
    }

    /// senpi#7862 `stopAll`: every recorded job stops, whichever turn (or none) started it, and each is told no turn.
    #[test]
    fn the_whole_set_stop_ends_every_turn_and_names_no_turn_to_each_job() {
        let jobs = RunBackgroundJobs::default();
        let log = Arc::default();
        let _first = jobs.register("1", job("a", &log, Ok(())));
        let _second = jobs.register("2", job("b", &log, Ok(())));
        let _third = jobs.register("2", job("c", &log, Ok(())));

        let outcome = block_on(jobs.stop_all());

        // No turn is named to a whole-set stop, so each log line ends with `@`.
        assert_eq!(*log.lock().unwrap(), ["a@", "b@", "c@"]);
        assert_eq!(
            outcome
                .stopped
                .iter()
                .map(|job| job.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert!(outcome.failed.is_empty());
        // Nothing is left to stop, under either turn or as a whole set.
        assert_eq!(
            block_on(jobs.stop("1")),
            RunBackgroundStopOutcome::default()
        );
        assert_eq!(
            block_on(jobs.stop("2")),
            RunBackgroundStopOutcome::default()
        );
        assert_eq!(
            block_on(jobs.stop_all()),
            RunBackgroundStopOutcome::default()
        );
    }

    /// A whole-set stop after a turn's own stop picks up only what that turn's stop left behind.
    #[test]
    fn the_whole_set_stop_picks_up_what_a_turn_stop_left() {
        let jobs = RunBackgroundJobs::default();
        let log = Arc::default();
        let _stopped_by_turn = jobs.register("1", job("a", &log, Ok(())));
        let _other = jobs.register("2", job("b", &log, Ok(())));

        let turn = block_on(jobs.stop("1"));
        assert_eq!(
            turn.stopped
                .iter()
                .map(|job| job.id.as_str())
                .collect::<Vec<_>>(),
            ["a"]
        );
        let whole = block_on(jobs.stop_all());
        assert_eq!(
            whole
                .stopped
                .iter()
                .map(|job| job.id.as_str())
                .collect::<Vec<_>>(),
            ["b"]
        );
    }

    #[test]
    fn a_released_job_is_no_longer_stopped() {
        let jobs = RunBackgroundJobs::default();
        let log = Arc::default();
        let release = jobs.register("3", job("ended", &log, Ok(())));
        let _live = jobs.register("3", job("live", &log, Ok(())));

        release();
        let outcome = block_on(jobs.stop("3"));

        assert_eq!(*log.lock().unwrap(), ["live@3"]);
        assert_eq!(outcome.stopped.len(), 1);
    }

    #[test]
    fn a_job_without_a_description_is_named_without_the_field() {
        let named = StoppedRunBackgroundJob {
            kind: RunBackgroundJobKind::Bash,
            id: "bash_1".into(),
            description: None,
        };
        assert_eq!(
            serde_json::to_value(&named).unwrap(),
            json!({"kind": "bash", "id": "bash_1"})
        );
    }
}
