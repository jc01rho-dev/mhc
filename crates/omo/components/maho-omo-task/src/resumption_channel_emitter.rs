pub type OwnedWorkpoolTaskIdsCallback =
    Option<Arc<dyn Fn() -> Result<std::collections::BTreeSet<String>, String> + Send + Sync>>;
pub type LoggerCallback = Option<Arc<dyn Fn(&str) + Send + Sync>>;
use crate::status_row_format::task_status_description;
use maho_ext_api::{BusSubscription, EventBus};
use senpi_task::state::TaskRecord;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

pub const RESUMPTION_CHANNEL_STATE_EVENT: &str = "wake_source_state";
pub const RESUMPTION_CHANNEL_STATE_REQUEST_EVENT: &str = "wake_source_state_request";

/// How long a child may write nothing to its transcript log before the waiting parent is told once. The log gets a line
/// per assistant message and tool call, so one long command is silent for all its run: test runs of up to an hour are
/// ordinary, and twice that is not.
const CHILD_SILENCE_LIMIT_MS: i64 = 2 * 60 * 60_000;

/// The answer to a scheduled silence check: cancels it when the emitter publishes again or ends.
pub trait SilenceCheckCancel: Send + Sync {
    fn cancel(&self);
}

pub type SilenceCheckRun = Arc<dyn Fn() + Send + Sync>;
pub type SilenceCheckAfter =
    dyn Fn(i64, SilenceCheckRun) -> Arc<dyn SilenceCheckCancel> + Send + Sync;

/// How the emitter reads the time and schedules its silence check; tests move the clock by hand.
#[derive(Clone)]
pub struct ResumptionChannelClock {
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// Runs `run` once after `delay_ms`; the returned handle cancels it.
    pub after: Arc<SilenceCheckAfter>,
}

impl Default for ResumptionChannelClock {
    fn default() -> Self {
        Self {
            now: Arc::new(|| chrono::Utc::now().timestamp_millis()),
            after: Arc::new(system_after),
        }
    }
}

struct ThreadTimer {
    cancelled: std::sync::Mutex<bool>,
    wake: std::sync::Condvar,
}

impl SilenceCheckCancel for ThreadTimer {
    fn cancel(&self) {
        *self
            .cancelled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.wake.notify_all();
    }
}

fn system_after(delay_ms: i64, run: SilenceCheckRun) -> Arc<dyn SilenceCheckCancel> {
    let timer = Arc::new(ThreadTimer {
        cancelled: std::sync::Mutex::new(false),
        wake: std::sync::Condvar::new(),
    });
    let thread_timer = Arc::clone(&timer);
    let delay = u64::try_from(delay_ms.max(0)).unwrap_or(u64::MAX);
    let spawned = std::thread::Builder::new()
        .name("resumption-silence-check".into())
        .spawn(move || {
            // A deadline past `Instant`'s range (a future-dated activity mtime) never arrives; the
            // timer then waits for cancellation instead of panicking on the addition.
            let deadline =
                std::time::Instant::now().checked_add(std::time::Duration::from_millis(delay));
            let mut cancelled = thread_timer
                .cancelled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if *cancelled {
                    return;
                }
                let now = std::time::Instant::now();
                let wait = match deadline {
                    Some(deadline) if now < deadline => deadline - now,
                    Some(_) => break,
                    None => {
                        cancelled = thread_timer
                            .wake
                            .wait(cancelled)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        continue;
                    }
                };
                let (guard, _) = thread_timer
                    .wake
                    .wait_timeout(cancelled, wait)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cancelled = guard;
            }
            if *cancelled {
                return;
            }
            drop(cancelled);
            run();
        });
    if let Err(error) = spawned {
        maho_ext_api::diagnostic(&format!(
            "task resumption silence timer could not start: {error}"
        ));
    }
    timer
}

/// What one snapshot tells a waiting parent: live channels and the children that cannot go on by themselves.
struct ChannelReport {
    channels: Vec<Value>,
    stalled: Vec<Value>,
    silent: Vec<Value>,
}

impl ChannelReport {
    fn nothing_live() -> Self {
        Self {
            channels: Vec::new(),
            stalled: Vec::new(),
            silent: Vec::new(),
        }
    }

    /// A change is a change of WHICH children are live, stalled or silent, not only how many.
    fn key(&self) -> String {
        let channel_ids: Vec<&str> = self
            .channels
            .iter()
            .filter_map(|channel| channel.get("id").and_then(Value::as_str))
            .collect();
        let stalled: Vec<Value> = self
            .stalled
            .iter()
            .map(|item| json!([item.get("id"), item.get("reason")]))
            .collect();
        let silent: Vec<Value> = self
            .silent
            .iter()
            .map(|item| json!([item.get("id"), item.get("sinceMs")]))
            .collect();
        json!([channel_ids, stalled, silent]).to_string()
    }
}

/// The last moment the child did something: its transcript log's mtime, never before it started.
fn last_activity_ms(state_dir: &std::path::Path, task_id: &str, started_at_ms: i64) -> i64 {
    senpi_task::dag::node_activity::read_dag_node_activity_at(state_dir, task_id)
        .and_then(|written| {
            chrono::DateTime::parse_from_rfc3339(&written)
                .ok()
                .map(|date| date.timestamp_millis())
        })
        .map_or(started_at_ms, |written| started_at_ms.max(written))
}

/// One live child's channel entry plus whether it is stalled (waiting for input) or silent.
fn channel_entries(
    record: &TaskRecord,
    now: i64,
    state_dir: Option<&std::path::Path>,
    next_check_ms: &mut Option<i64>,
) -> (Value, Option<Value>, Option<Value>) {
    let started_ms = chrono::DateTime::parse_from_rfc3339(&record.created_at)
        .map_or(now, |date| date.timestamp_millis());
    let started = chrono::DateTime::parse_from_rfc3339(&record.created_at)
        .map_or(Value::Null, |date| json!(date.timestamp_millis()));
    let description = task_status_description(record);
    let id = record.task_id.clone();
    let channel = json!({"id":id.clone(),"description":description.clone(),"startedAtMs":started});
    if let Some(awaiting) = senpi_task::tools::output::snapshot::awaiting_input_details(record) {
        let stalled = json!({"id":id,"description":description,"reason":awaiting.explanation});
        return (channel, Some(stalled), None);
    }
    let Some(state_dir) = state_dir else {
        return (channel, None, None);
    };
    let since_ms = last_activity_ms(state_dir, &id, started_ms);
    let is_silent = now.saturating_sub(since_ms) >= CHILD_SILENCE_LIMIT_MS;
    let silent = if is_silent {
        Some(json!({"id":id,"description":description,"sinceMs":since_ms}))
    } else {
        None
    };
    let check_in_ms = if is_silent {
        CHILD_SILENCE_LIMIT_MS
    } else {
        since_ms
            .saturating_add(CHILD_SILENCE_LIMIT_MS)
            .saturating_sub(now)
    };
    *next_check_ms = Some(next_check_ms.map_or(check_in_ms, |current| current.min(check_in_ms)));
    (channel, None, silent)
}

pub trait ResumptionChannelManager: Send + Sync {
    fn list(&self, session_id: &str) -> Vec<TaskRecord>;
    fn was_background(&self, task_id: &str) -> bool;
    /// The ids this session's workpools own (#10782). A pool worker is claimed without a terminal
    /// notification, yet it is still this session's child work, so it must keep "done" away.
    /// An unreadable pool store is an `Err`: the caller logs once and keeps the round's records counted.
    fn owned_workpool_task_ids(&self) -> Result<std::collections::BTreeSet<String>, String> {
        Ok(std::collections::BTreeSet::new())
    }
    fn is_owned_team_member(&self, record: &TaskRecord, session_id: &str) -> bool;
    /// The state dir whose `logs/<task>.jsonl` carries each child's last activity; `None` disables the silence check.
    fn state_dir(&self) -> Option<PathBuf> {
        None
    }
    fn resolve_owned_team_member<'a>(
        &'a self,
        record: &'a TaskRecord,
        session_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async move { self.is_owned_team_member(record, session_id) })
    }
}
pub struct TaskResumptionChannelManager {
    pub manager: Arc<senpi_task::manager::TaskManager>,
    pub ownership: senpi_task::team::liveness_ownership::TeamMemberOwnershipDeps,
    /// The session's workpool ownership view, when the composition wires one.
    pub owned_workpool_task_ids: OwnedWorkpoolTaskIdsCallback,
}

#[derive(Clone, Copy)]
enum Emission {
    Start,
    Changed,
    Shutdown,
    Snapshot,
}
struct QueueEntry {
    id: u64,
    wake: Option<tokio::sync::oneshot::Sender<()>>,
    waiters: Vec<tokio::sync::oneshot::Sender<bool>>,
}
struct QueuedState {
    last_key: String,
    queue: VecDeque<QueueEntry>,
    /// Queue entry ID of the queued `Changed` refresh that has not started building its snapshot
    /// yet (omo f9044533c0): later mutations await that refresh instead of queueing another.
    refresh_queued: Option<u64>,
    next_id: u64,
}
pub struct QueuedResumptionChannelEmitter {
    events: EventBus,
    manager: Arc<dyn ResumptionChannelManager>,
    session_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    logger: LoggerCallback,
    active: std::sync::atomic::AtomicBool,
    state: std::sync::Mutex<QueuedState>,
    clock: std::sync::Mutex<ResumptionChannelClock>,
    /// Runs one Changed emission when the silence check is due; the owner wires the worker queue.
    silence_due: std::sync::Mutex<Option<SilenceCheckRun>>,
    /// The pending silence check, cancelled whenever a newer snapshot schedules another or the session ends.
    silence_timer: std::sync::Mutex<Option<Arc<dyn SilenceCheckCancel>>>,
}
/// Removes one queued emission from `QueuedState::queue` when it completes or is dropped early,
/// notifying coalesced waiters and promoting the next queued head without letting a dropped
/// middle future allow later emissions to overtake an active head.
struct QueueGuard {
    emitter: Arc<QueuedResumptionChannelEmitter>,
    id: u64,
    completed: bool,
}
impl Drop for QueueGuard {
    fn drop(&mut self) {
        let (removed, next_wake) = {
            let mut state = self
                .emitter
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.refresh_queued == Some(self.id) {
                state.refresh_queued = None;
            }
            let removed = state
                .queue
                .iter()
                .position(|entry| entry.id == self.id)
                .and_then(|index| state.queue.remove(index));
            let next_wake = state.queue.front_mut().and_then(|front| front.wake.take());
            (removed, next_wake)
        };
        if let Some(entry) = removed {
            for waiter in entry.waiters {
                let _ = waiter.send(self.completed);
            }
        }
        if let Some(wake) = next_wake {
            let _ = wake.send(());
        }
    }
}
type EmissionFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;
struct EmissionJob {
    future: EmissionFuture,
    completed: tokio::sync::oneshot::Sender<()>,
}
struct EmissionWorker {
    sender: std::sync::mpsc::Sender<EmissionJob>,
    stop: Arc<tokio::sync::Notify>,
    thread: std::thread::JoinHandle<()>,
    subscription: BusSubscription,
}
pub struct OwnedResumptionChannels {
    emitter: Arc<QueuedResumptionChannelEmitter>,
    worker: Arc<std::sync::Mutex<Option<EmissionWorker>>>,
}
impl OwnedResumptionChannels {
    pub fn new(
        events: EventBus,
        manager: Arc<dyn ResumptionChannelManager>,
        session_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    ) -> Result<Self, std::io::Error> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (sender, receiver) = std::sync::mpsc::channel::<EmissionJob>();
        let emitter = QueuedResumptionChannelEmitter::new(events.clone(), manager, session_id);
        let shutdown = emitter.clone();
        let stop = Arc::new(tokio::sync::Notify::new());
        let stopping = stop.clone();
        let thread = std::thread::Builder::new()
            .name("task-resumption".into())
            .spawn(move || {
                for job in &receiver {
                    let EmissionJob { future, completed } = job;
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        runtime.block_on(async {
                            tokio::select! {
                                biased;
                                () = stopping.notified() => false,
                                () = future => true,
                            }
                        })
                    }));
                    match outcome {
                        Ok(true) => {
                            let _ = completed.send(());
                        }
                        Ok(false) => {
                            break;
                        }
                        Err(payload) => {
                            let message = payload
                                .downcast_ref::<String>()
                                .cloned()
                                .or_else(|| {
                                    payload
                                        .downcast_ref::<&str>()
                                        .map(|value| (*value).to_owned())
                                })
                                .unwrap_or_else(|| {
                                    "task resumption emission job panicked".to_owned()
                                });
                            maho_ext_api::diagnostic(&message);
                            let _ = completed.send(());
                        }
                    }
                }
                for job in receiver.try_iter() {
                    drop(job);
                }
                runtime.block_on(shutdown.emit_shutdown());
            })?;
        let worker = Arc::new(std::sync::Mutex::new(None));
        let weak_worker = Arc::downgrade(&worker);
        let weak_emitter = Arc::downgrade(&emitter);
        let subscription = events.on(
            RESUMPTION_CHANNEL_STATE_REQUEST_EVENT,
            Arc::new(move |_| {
                if let (Some(worker_lock), Some(emitter)) =
                    (weak_worker.upgrade(), weak_emitter.upgrade())
                {
                    drop(Self::submit_job(&worker_lock, &emitter, Emission::Snapshot));
                }
            }),
        );
        *worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(EmissionWorker {
            sender,
            stop,
            thread,
            subscription,
        });
        let due_worker = Arc::downgrade(&worker);
        let due_emitter = Arc::downgrade(&emitter);
        emitter.set_silence_due(Arc::new(move || {
            if let (Some(worker_lock), Some(emitter)) =
                (due_worker.upgrade(), due_emitter.upgrade())
            {
                drop(Self::submit_job(&worker_lock, &emitter, Emission::Changed));
            }
        }));
        Ok(Self { emitter, worker })
    }
    /// Moves the clock the silence check reads and schedules on (tests move it by hand).
    pub fn set_clock(&self, clock: ResumptionChannelClock) {
        self.emitter.set_clock(clock);
    }
    fn submit_job(
        worker_lock: &std::sync::Mutex<Option<EmissionWorker>>,
        emitter: &Arc<QueuedResumptionChannelEmitter>,
        emission: Emission,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (completed, receiver) = tokio::sync::oneshot::channel();
        let worker = worker_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(worker) = worker.as_ref() {
            let future = match emission {
                Emission::Start => emitter.emit_session_start(),
                Emission::Changed => emitter.emit_if_changed(),
                Emission::Shutdown => emitter.emit_shutdown(),
                Emission::Snapshot => emitter.emit_snapshot(),
            };
            if worker
                .sender
                .send(EmissionJob { future, completed })
                .is_err()
            {
                maho_ext_api::diagnostic("task resumption worker stopped before emission");
            }
        }
        receiver
    }
    fn submit(&self, emission: Emission) -> tokio::sync::oneshot::Receiver<()> {
        Self::submit_job(&self.worker, &self.emitter, emission)
    }
    pub async fn emit_session_start(&self) -> Result<(), String> {
        self.submit(Emission::Start)
            .await
            .map_err(|error| error.to_string())
    }
    pub async fn emit_shutdown(&self) -> Result<(), String> {
        self.submit(Emission::Shutdown)
            .await
            .map_err(|error| error.to_string())
    }
    pub fn emit_if_changed(&self) {
        drop(self.submit(Emission::Changed));
    }
    pub fn dispose(&self) {
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(worker) = worker {
            drop(worker.subscription);
            worker.stop.notify_one();
            drop(worker.sender);
            if worker.thread.join().is_err() {
                maho_ext_api::diagnostic("task resumption worker panicked");
            }
        }
    }
}
impl Drop for OwnedResumptionChannels {
    fn drop(&mut self) {
        self.dispose();
    }
}
impl QueuedResumptionChannelEmitter {
    pub fn new(
        events: EventBus,
        manager: Arc<dyn ResumptionChannelManager>,
        session_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    ) -> Arc<Self> {
        Self::with_logger(events, manager, session_id, None)
    }
    pub fn with_logger(
        events: EventBus,
        manager: Arc<dyn ResumptionChannelManager>,
        session_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
        logger: LoggerCallback,
    ) -> Arc<Self> {
        Arc::new(Self {
            events,
            manager,
            session_id,
            logger,
            active: std::sync::atomic::AtomicBool::new(false),
            state: std::sync::Mutex::new(QueuedState {
                last_key: String::new(),
                queue: VecDeque::new(),
                refresh_queued: None,
                next_id: 0,
            }),
            clock: std::sync::Mutex::new(ResumptionChannelClock::default()),
            silence_due: std::sync::Mutex::new(None),
            silence_timer: std::sync::Mutex::new(None),
        })
    }
    /// Moves the clock the silence check reads and schedules on (tests move it by hand).
    pub fn set_clock(&self, clock: ResumptionChannelClock) {
        *self
            .clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = clock;
    }
    /// Wires what runs when the silence check is due (the owned worker submits one Changed emission).
    pub fn set_silence_due(&self, due: SilenceCheckRun) {
        *self
            .silence_due
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(due);
    }
    fn clock_now(&self) -> i64 {
        let clock = self
            .clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (clock.now)()
    }
    fn cancel_silence_check(&self) {
        let cancel = self
            .silence_timer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
    }
    fn schedule_silence_check(&self, next_check_ms: Option<i64>) {
        self.cancel_silence_check();
        let Some(delay_ms) = next_check_ms else {
            return;
        };
        let Some(due) = self
            .silence_due
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let after = self
            .clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .after
            .clone();
        let run: SilenceCheckRun = Arc::new(move || due());
        let cancel = after(delay_ms.max(0), run);
        *self
            .silence_timer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cancel);
    }
    /// A store failure is logged ONCE per snapshot, never once per record.
    fn warn(&self, message: &str, error: &str) {
        match &self.logger {
            Some(logger) => logger(&format!("{message}: {error}")),
            None => maho_ext_api::diagnostic(&format!("{message}: {error}")),
        }
    }
    pub fn emit_session_start(
        self: &Arc<Self>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        self.active.store(true, std::sync::atomic::Ordering::SeqCst);
        self.enqueue(Emission::Start)
    }
    /// Coalesce bursts of store mutations into the one queued refresh: while a refresh is queued
    /// but has not started, its snapshot will list the current state when it runs, so later calls
    /// only wait on the chain tail. The flag clears when a refresh starts building its snapshot,
    /// so a mutation arriving mid-snapshot schedules exactly one trailing refresh.
    pub fn emit_if_changed(
        self: &Arc<Self>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(queued_id) = state.refresh_queued
            && let Some(entry) = state.queue.iter_mut().find(|entry| entry.id == queued_id)
        {
            let (sender, mut receiver) = tokio::sync::oneshot::channel();
            entry.waiters.push(sender);
            drop(state);
            let emitter = self.clone();
            return Box::pin(async move {
                loop {
                    if matches!(receiver.await, Ok(true)) {
                        return;
                    }
                    let next = {
                        let mut state = emitter
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(queued_id) = state.refresh_queued
                            && let Some(entry) =
                                state.queue.iter_mut().find(|entry| entry.id == queued_id)
                        {
                            let (sender, rx) = tokio::sync::oneshot::channel();
                            entry.waiters.push(sender);
                            Err(rx)
                        } else {
                            Ok(emitter.enqueue_locked(state, Emission::Changed))
                        }
                    };
                    match next {
                        Ok(future) => {
                            future.await;
                            return;
                        }
                        Err(rx) => receiver = rx,
                    }
                }
            });
        }
        self.enqueue_locked(state, Emission::Changed)
    }
    fn emit_snapshot(
        self: &Arc<Self>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        self.enqueue(Emission::Snapshot)
    }
    pub fn emit_shutdown(
        self: &Arc<Self>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        self.active
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.enqueue(Emission::Shutdown)
    }
    fn enqueue(
        self: &Arc<Self>,
        emission: Emission,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.enqueue_locked(state, emission)
    }
    fn enqueue_locked(
        self: &Arc<Self>,
        mut state: std::sync::MutexGuard<'_, QueuedState>,
        emission: Emission,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        state.next_id = state.next_id.wrapping_add(1);
        let id = state.next_id;
        match emission {
            Emission::Start | Emission::Shutdown => state.refresh_queued = None,
            Emission::Changed => state.refresh_queued = Some(id),
            Emission::Snapshot => {}
        }
        let turn_rx = if state.queue.is_empty() {
            state.queue.push_back(QueueEntry {
                id,
                wake: None,
                waiters: Vec::new(),
            });
            None
        } else {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            state.queue.push_back(QueueEntry {
                id,
                wake: Some(sender),
                waiters: Vec::new(),
            });
            Some(receiver)
        };
        drop(state);
        let guard = QueueGuard {
            emitter: self.clone(),
            id,
            completed: false,
        };
        let emitter = self.clone();
        Box::pin(async move {
            let mut guard = guard;
            if let Some(turn_rx) = turn_rx {
                let _ = turn_rx.await;
            }
            if matches!(emission, Emission::Changed) {
                let mut state = emitter
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.refresh_queued == Some(id) {
                    state.refresh_queued = None;
                }
            }
            if matches!(emission, Emission::Changed | Emission::Snapshot)
                && !emitter.active.load(std::sync::atomic::Ordering::SeqCst)
            {
                guard.completed = true;
                return;
            }
            let mut report = ChannelReport::nothing_live();
            let mut next_check_ms: Option<i64> = None;
            if !matches!(emission, Emission::Shutdown)
                && let Some(session) = (emitter.session_id)()
            {
                let now = emitter.clock_now();
                let state_dir = emitter.manager.state_dir();
                // One ownership-store read per snapshot, never one per record.
                let mut pool_readable = true;
                let mut pool_ids: Option<std::collections::BTreeSet<String>> = None;
                let owned_by_pool = |task_id: &str,
                                     readable: &mut bool,
                                     ids: &mut Option<std::collections::BTreeSet<String>>|
                 -> bool {
                    if !*readable {
                        return false;
                    }
                    if ids.is_none() {
                        match emitter.manager.owned_workpool_task_ids() {
                            Ok(owned) => *ids = Some(owned),
                            Err(error) => {
                                *readable = false;
                                emitter.warn("resumption channels: workpool store unreadable, unclassified tasks stay counted this round", &error);
                                return false;
                            }
                        }
                    }
                    ids.as_ref().is_some_and(|ids| ids.contains(task_id))
                };
                for record in emitter.manager.list(&session) {
                    if record.status.is_terminal() {
                        continue;
                    }
                    let background = emitter.manager.was_background(&record.task_id)
                        || owned_by_pool(&record.task_id, &mut pool_readable, &mut pool_ids);
                    let owned = if background {
                        false
                    } else {
                        emitter
                            .manager
                            .resolve_owned_team_member(&record, &session)
                            .await
                    };
                    // A store failure can delay "done" but must never announce it while workers run.
                    if !background && !owned && pool_readable {
                        continue;
                    }
                    let (channel, stalled, silent) =
                        channel_entries(&record, now, state_dir.as_deref(), &mut next_check_ms);
                    report.channels.push(channel);
                    if let Some(stalled) = stalled {
                        report.stalled.push(stalled);
                    }
                    if let Some(silent) = silent {
                        report.silent.push(silent);
                    }
                }
            }
            emitter.schedule_silence_check(next_check_ms);
            let key = report.key();
            {
                let mut state = emitter
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if matches!(emission, Emission::Changed) && key == state.last_key {
                    guard.completed = true;
                    return;
                }
                state.last_key = key;
            }
            let ChannelReport {
                channels,
                stalled,
                silent,
            } = report;
            // Always present, empty included: senpi reads an empty list as "this source watches its
            // children and none of them is blocked right now". An older senpi ignores the lists.
            emitter.events.emit(RESUMPTION_CHANNEL_STATE_EVENT, &json!({"source":"senpi-task","kind":"children","activeCount":channels.len(),"items":channels,"channels":channels,"stalled":stalled,"silent":silent}));
            guard.completed = true;
        })
    }
}
impl Drop for QueuedResumptionChannelEmitter {
    fn drop(&mut self) {
        self.cancel_silence_check();
    }
}
impl ResumptionChannelManager for TaskResumptionChannelManager {
    fn list(&self, session: &str) -> Vec<TaskRecord> {
        self.manager
            .list(&senpi_task::manager::types::ListScope::ParentSession(
                session.into(),
            ))
            .into_iter()
            .map(|entry| entry.record)
            .collect()
    }
    fn was_background(&self, id: &str) -> bool {
        self.manager.was_background(id)
    }
    fn owned_workpool_task_ids(&self) -> Result<std::collections::BTreeSet<String>, String> {
        match &self.owned_workpool_task_ids {
            Some(read) => read(),
            None => Ok(std::collections::BTreeSet::new()),
        }
    }
    fn is_owned_team_member(&self, record: &TaskRecord, session: &str) -> bool {
        senpi_task::team::liveness_ownership::is_owned_team_member_task(
            record.name.as_deref(),
            Some(session),
            &self.ownership,
        )
    }
    fn state_dir(&self) -> Option<PathBuf> {
        Some(self.manager.state_dir().to_path_buf())
    }
}

pub struct ResumptionChannelEmitter {
    pub events: EventBus,
    pub manager: Arc<dyn ResumptionChannelManager>,
    pub session_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    active: bool,
    last_key: String,
}

impl ResumptionChannelEmitter {
    pub fn new(
        events: EventBus,
        manager: Arc<dyn ResumptionChannelManager>,
        session_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    ) -> Self {
        Self {
            events,
            manager,
            session_id,
            active: false,
            last_key: String::new(),
        }
    }

    fn snapshot(&self) -> ChannelReport {
        let Some(session) = (self.session_id)() else {
            return ChannelReport::nothing_live();
        };
        let now = chrono::Utc::now().timestamp_millis();
        let state_dir = self.manager.state_dir();
        let mut report = ChannelReport::nothing_live();
        let mut next_check_ms: Option<i64> = None;
        for record in self.manager.list(&session) {
            if record.status.is_terminal() {
                continue;
            }
            if !(self.manager.was_background(&record.task_id)
                || self.manager.is_owned_team_member(&record, &session))
            {
                continue;
            }
            let (channel, stalled, silent) =
                channel_entries(&record, now, state_dir.as_deref(), &mut next_check_ms);
            report.channels.push(channel);
            if let Some(stalled) = stalled {
                report.stalled.push(stalled);
            }
            if let Some(silent) = silent {
                report.silent.push(silent);
            }
        }
        report
    }

    fn publish(&mut self, report: ChannelReport) {
        self.last_key = report.key();
        let ChannelReport {
            channels,
            stalled,
            silent,
        } = report;
        self.events.emit(
            RESUMPTION_CHANNEL_STATE_EVENT,
            &json!({"source":"senpi-task", "kind":"children", "activeCount":channels.len(), "items":channels, "channels":channels, "stalled":stalled, "silent":silent}),
        );
    }

    pub fn emit_if_changed(&mut self) {
        if !self.active {
            return;
        }
        let report = self.snapshot();
        if report.key() != self.last_key {
            self.publish(report);
        }
    }

    pub fn emit_session_start(&mut self) {
        self.active = true;
        let report = self.snapshot();
        self.publish(report);
    }

    pub fn emit_shutdown(&mut self) {
        self.active = false;
        self.publish(ChannelReport::nothing_live());
    }
}
