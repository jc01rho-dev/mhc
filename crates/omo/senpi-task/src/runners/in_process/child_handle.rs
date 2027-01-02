//! Unified runner outcome types and the in-process child handle (`runners/in-process/child-handle.ts`).

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

use serde::Serialize;
use serde_json::Value;

use crate::host::HostError;
use crate::manager::child_handle::{
    InputIdentity, ManagedChildHandle, ManagedChildListener, Unsubscribe,
};
use crate::runners::async_work_hold::PendingAsyncWork;
use crate::runners::message_text::{MessageTextOptions, slash_text_options};
use crate::runners::rpc::handle::managed_event;
use crate::runners::rpc::turn_outcome::extract_assistant_text;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RunnerFailureKind {
    #[serde(rename = "child-prompt-failed")]
    ChildPromptFailed,
    #[serde(rename = "child-turn-failed")]
    ChildTurnFailed,
    #[serde(rename = "session-create-failed")]
    SessionCreateFailed,
    /// The child session was refused (e.g. the pin check failed) and shutting it down failed; the
    /// Kibitzer ladder must not read this as a pin refusal and skip an innocent model (#11104).
    #[serde(rename = "session-teardown-failed")]
    SessionTeardownFailed,
    #[serde(rename = "depth-exceeded")]
    DepthExceeded,
    #[serde(rename = "model_unavailable")]
    ModelUnavailable,
    #[serde(rename = "tools_unavailable")]
    ToolsUnavailable,
    #[serde(rename = "session_unavailable")]
    SessionUnavailable,
    /// The child stopped answering its heartbeat (stdio) or its host confirmed the unresponsive
    /// session closed (`child-unresponsive`).
    #[serde(rename = "child-unresponsive")]
    ChildUnresponsive,
    /// The child ended its turn while its own async work was still pending and nothing woke it
    /// into a turn that answers (omo#10487); its last reply was a progress note.
    #[serde(rename = "async_work_pending")]
    AsyncWorkPending,
}

impl RunnerFailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChildPromptFailed => "child-prompt-failed",
            Self::ChildTurnFailed => "child-turn-failed",
            Self::SessionCreateFailed => "session-create-failed",
            Self::SessionTeardownFailed => "session-teardown-failed",
            Self::DepthExceeded => "depth-exceeded",
            Self::ModelUnavailable => "model_unavailable",
            Self::ToolsUnavailable => "tools_unavailable",
            Self::SessionUnavailable => "session_unavailable",
            Self::ChildUnresponsive => "child-unresponsive",
            Self::AsyncWorkPending => "async_work_pending",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerExit {
    pub kind: &'static str,
    pub code: Option<i32>,
    pub signal: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerFailure {
    pub kind: RunnerFailureKind,
    pub message: String,
    /// The classified `failure.cause` (`classifyStartCause`); only typed facts, never the raw error.
    pub cause: Option<Box<crate::manager::start_failure_cause::StartCause>>,
    /// Boxed so `ManagedRunnerError::Runner` stays small (`clippy::result_large_err`).
    pub exit: Option<Box<RunnerExit>>,
}

impl RunnerFailure {
    pub fn new(kind: RunnerFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            cause: None,
            exit: None,
        }
    }

    pub fn with_cause(
        mut self,
        cause: Option<crate::manager::start_failure_cause::StartCause>,
    ) -> Self {
        self.cause = cause.map(Box::new);
        self
    }

    pub fn with_exit(mut self, exit: RunnerExit) -> Self {
        self.exit = Some(Box::new(exit));
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerOutcome {
    Completed {
        final_response: String,
    },
    Error {
        failure: RunnerFailure,
        killed: bool,
    },
    Cancelled,
}

impl RunnerOutcome {
    pub fn completed(final_response: impl Into<String>) -> Self {
        Self::Completed {
            final_response: final_response.into(),
        }
    }

    pub fn error(kind: RunnerFailureKind, message: impl Into<String>) -> Self {
        Self::Error {
            failure: RunnerFailure::new(kind, message),
            killed: false,
        }
    }
}

/// How a settled turn is judged (`ChildCompletionPolicy` in `runners/in-process/child-handle.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChildCompletionPolicy {
    /// `"final-text"`: a turn completes only with assistant text. The default.
    #[default]
    FinalText,
    /// `"turn"`: any normally settled turn completes, even with no assistant text - for tool-only
    /// children whose deliverable is a side effect.
    Turn,
}

/// Host session events are untrusted JSON (`{ type, message? }`).
pub type ChildSessionListener = Arc<dyn Fn(&Value) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkpoolChildIdentity {
    pub task_id: String,
    pub state_dir: String,
    pub run_epoch: u32,
}

/// The host agent-session surface an in-process child drives. `prompt` blocks until the turn ends.
pub trait ChildSession: Send + Sync {
    fn priority_pairing_registry(
        &self,
    ) -> Option<&dyn crate::runners::pinned_model_equivalence::PriorityPairingRegistry> {
        None
    }
    fn model(&self) -> Option<crate::runners::pinned_model_equivalence::ModelIdentity> {
        None
    }
    fn catalog_model(
        &self,
    ) -> Option<crate::runners::pinned_model_equivalence::CatalogModelIdentity> {
        self.model().map(|id| {
            crate::runners::pinned_model_equivalence::CatalogModelIdentity::from_identity(&id)
        })
    }
    fn hold_session(&self) -> Option<Arc<dyn super::native_run_pause::RunHoldSession>> {
        None
    }
    fn run_pause(&self) -> Option<&dyn crate::pause::native_child_pause::NativeRunPause> {
        None
    }
    fn session_id(&self) -> String;
    fn prompt(&self, text: &str) -> Result<(), HostError>;
    fn steer(&self, text: &str) -> Result<(), HostError>;
    fn follow_up(&self, text: &str) -> Result<(), HostError>;
    /// `prompt(text, identity)`: the engine holds the input under the caller's id (#2838). A
    /// session without input identity sends it plain.
    fn prompt_with_identity(&self, text: &str, identity: &InputIdentity) -> Result<(), HostError> {
        let _ = identity;
        self.prompt(text)
    }
    fn steer_with_identity(&self, text: &str, identity: &InputIdentity) -> Result<(), HostError> {
        let _ = identity;
        self.steer(text)
    }
    fn follow_up_with_identity(
        &self,
        text: &str,
        identity: &InputIdentity,
    ) -> Result<(), HostError> {
        let _ = identity;
        self.follow_up(text)
    }
    /// `prompt(text, options)`: a parent's message is text for the child, never a command of its session.
    fn prompt_with_text_options(
        &self,
        text: &str,
        identity: Option<&InputIdentity>,
        options: &MessageTextOptions,
    ) -> Result<(), HostError> {
        let _ = options;
        match identity {
            Some(identity) => self.prompt_with_identity(text, identity),
            None => self.prompt(text),
        }
    }
    fn steer_with_text_options(
        &self,
        text: &str,
        identity: Option<&InputIdentity>,
        options: &MessageTextOptions,
    ) -> Result<(), HostError> {
        let _ = options;
        match identity {
            Some(identity) => self.steer_with_identity(text, identity),
            None => self.steer(text),
        }
    }
    fn follow_up_with_text_options(
        &self,
        text: &str,
        identity: Option<&InputIdentity>,
        options: &MessageTextOptions,
    ) -> Result<(), HostError> {
        let _ = options;
        match identity {
            Some(identity) => self.follow_up_with_identity(text, identity),
            None => self.follow_up(text),
        }
    }
    fn rebind_workpool_identity(
        &self,
        _identity: WorkpoolChildIdentity,
    ) -> Option<Result<(), HostError>> {
        None
    }
    fn abort(&self) -> Result<(), HostError>;
    /// Drops steering and follow-up messages queued on the session but not yet delivered.
    fn clear_queued_input(&self) {}
    fn subscribe(&self, listener: ChildSessionListener) -> Unsubscribe;
    fn get_last_assistant_text(&self) -> Option<String>;
    /// The child's own async work that outlives a turn (a detached eval cell, a background command,
    /// a monitor, its own children), read from the session's lifecycle; `None`: nothing is pending, or
    /// the session reports no lifecycle (omo#10487).
    fn pending_async_work(&self) -> Option<crate::runners::async_work_hold::PendingAsyncWork> {
        None
    }
    /// Whether the session is idle; `None` when its state cannot be read.
    fn is_idle(&self) -> Option<bool> {
        None
    }
    /// Whether a run is active in the engine; `None` when its state cannot be read.
    fn is_streaming(&self) -> Option<bool> {
        None
    }
    /// Blocks until the turn that just ended has settled, a turn its end queued (an open-todo reminder)
    /// included. Called only from the reply thread.
    fn wait_until_settled(&self) {}
    fn async_work_hold_timing(&self) -> crate::runners::async_work_hold::HoldTiming {
        crate::runners::async_work_hold::HoldTiming::default()
    }
    fn park_idle_memory(&self) {}
    fn dispose(&self);
    /// `dispose` as the rejection cleanup sees it: an engine whose teardown can fail reports the
    /// failure instead of dropping it, so a refused session that cannot be shut down fails as
    /// `session-teardown-failed` (#11104) rather than as a model refusal.
    fn dispose_checked(&self) -> Result<(), String> {
        self.dispose();
        Ok(())
    }
}

#[derive(Default)]
struct TurnObservation {
    text: Option<String>,
    stop_reason: Option<String>,
    error_message: Option<String>,
    baseline: Option<String>,
}

impl TurnObservation {
    fn observe(&mut self, event: &Value) {
        if event.get("type").and_then(Value::as_str) != Some("message_end") {
            return;
        }
        let Some(message) = event
            .get("message")
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
        else {
            return;
        };
        if let Some(text) = extract_assistant_text(message) {
            self.text = Some(text);
        }
        let string = |key: &str| message.get(key).and_then(Value::as_str).map(str::to_string);
        self.stop_reason = string("stopReason");
        self.error_message = string("errorMessage");
    }
}

/// Where the manager-sent turn stands for upstream's `settle` (`async-work-turn.ts`). Upstream settles
/// a turn the moment `prompt()` resolves, before any later session event; here the reply thread
/// re-takes the lock after `prompt()` returns, so a turn that starts after the prompted turn's
/// `agent_end` but before the reply thread settled is set aside as that settle would have read it.
enum TurnPhase {
    /// No manager-sent turn is waiting to be settled (a restored handle, or the reply thread settled).
    Settled,
    /// The prompt runs: its events, its own `agent_start` included, are its own.
    Prompting,
    /// The prompted turn's `agent_end` was seen; the reply thread has not settled it yet.
    Ended,
    /// A turn (the work's wake) started after that end, before the reply thread settled: the ended
    /// turn's observation and the work its settle would have read at that end.
    Superseded {
        observation: TurnObservation,
        work: Option<PendingAsyncWork>,
    },
}

struct TrackedState {
    aborted: bool,
    disposed: bool,
    /// A completed turn is held while the child's own async work is pending.
    holding: bool,
    /// The hold's engine turn (the work's completion woke the child) started, and whether it ended.
    woken: bool,
    woken_done: bool,
    phase: TurnPhase,
    /// The prompted turn ended with no work pending and the engine started another one, which has not ended:
    /// an open-todo reminder continues it (omo#17785). Its last answer is the prompt's outcome.
    continuing: bool,
    /// upstream `answerWindow`/`latched`: from a turn's `agent_end` until the next `agent_start`, work
    /// seen pending at that end stays evidence even if it drains before the turn is settled.
    answer_window: bool,
    latched: Option<PendingAsyncWork>,
    /// Session events seen while held: the child is doing something, so the hold's bound restarts.
    activity: u64,
    turn: u64,
    outcome: Option<RunnerOutcome>,
    outcomes: std::collections::HashMap<u64, RunnerOutcome>,
    observation: TurnObservation,
}

impl TrackedState {
    /// upstream `answerWork`: the work a completed answer was given against.
    fn answer_work(&self, current: Option<PendingAsyncWork>) -> Option<PendingAsyncWork> {
        if self.answer_window {
            current.or_else(|| self.latched.clone())
        } else {
            current
        }
    }

    /// An `agent_start`. While a hold is armed (or the prompted turn has ended with its own work pending and is
    /// not settled yet) the first one is the work's engine turn: its observation starts clean. A turn that
    /// follows an end with no work pending continues that turn, so its observation goes on (upstream resets it
    /// only for a prompt and for the work's turn). It always closes the answer window.
    fn turn_started(&mut self, current: Option<PendingAsyncWork>) {
        let ended = matches!(self.phase, TurnPhase::Ended);
        let answered = (ended || self.woken_done) && self.answer_work(current.clone()).is_none();
        if answered && ended {
            self.phase = TurnPhase::Prompting;
            self.continuing = true;
        } else if answered {
            self.woken_done = false;
        } else if self.woken_done || ((self.holding || ended) && !self.woken) {
            // The session's last assistant text when this turn starts (upstream `resetObservation`).
            let baseline = self
                .observation
                .text
                .clone()
                .or_else(|| self.observation.baseline.clone());
            if ended {
                let work = self.answer_work(current);
                let observation = std::mem::take(&mut self.observation);
                self.phase = TurnPhase::Superseded { observation, work };
            }
            self.woken = true;
            self.woken_done = false;
            self.observation = TurnObservation {
                baseline,
                ..TurnObservation::default()
            };
        }
        self.answer_window = false;
        self.latched = None;
    }

    /// An `agent_end` that is not retried (upstream `endsTurn`): the window opens on the work pending now.
    fn turn_ended(&mut self, current: Option<PendingAsyncWork>) {
        if self.woken {
            self.woken_done = true;
        }
        if matches!(self.phase, TurnPhase::Prompting) {
            self.phase = TurnPhase::Ended;
        }
        self.continuing = false;
        self.answer_window = true;
        self.latched = current;
    }
}

struct Tracked {
    state: Mutex<TrackedState>,
    settled: Condvar,
}

impl Tracked {
    fn lock(&self) -> MutexGuard<'_, TrackedState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits while `turn` is being continued; a cancel, a dispose or a newer turn ends the wait.
    fn wait_for_continuation(&self, turn: u64) {
        let state = self
            .settled
            .wait_while(self.lock(), |state| {
                state.turn == turn && state.continuing && !state.aborted && !state.disposed
            })
            .unwrap_or_else(PoisonError::into_inner);
        drop(state);
    }
}

fn turn_outcome(
    session: &dyn ChildSession,
    observation: &TurnObservation,
    completion: ChildCompletionPolicy,
) -> RunnerOutcome {
    if let Some(reason @ ("error" | "aborted")) = observation.stop_reason.as_deref() {
        let message = observation
            .error_message
            .clone()
            .unwrap_or_else(|| format!("child turn ended with stopReason \"{reason}\""));
        return RunnerOutcome::error(RunnerFailureKind::ChildTurnFailed, message);
    }
    if let Some(text) = &observation.text {
        return RunnerOutcome::completed(text.clone());
    }
    match session.get_last_assistant_text() {
        Some(last) if !last.is_empty() && Some(&last) != observation.baseline.as_ref() => {
            RunnerOutcome::completed(last)
        }
        // `turn` judges any normally settled turn as completion, even without assistant text
        // (upstream `completion === "turn"`); `error`/`aborted` stopReasons were handled above, so
        // a genuine failure still wins.
        _ if completion == ChildCompletionPolicy::Turn => RunnerOutcome::completed(""),
        _ => RunnerOutcome::error(
            RunnerFailureKind::ChildTurnFailed,
            observation
                .error_message
                .clone()
                .unwrap_or_else(|| "child turn produced no assistant output".to_string()),
        ),
    }
}

/// How a hold ended: the work woke the child into a turn (its outcome is the result), the hold ran
/// out (`async_work_pending`), or the turn was cancelled or the session went away.
enum Held {
    Woken(RunnerOutcome),
    Failed(RunnerOutcome),
    Gone,
}

/// Holds a completed turn while the child's own async work is pending (omo#10487): the held outcome
/// is a progress note, never the result. A turn the work's completion starts replaces it, and every
/// other way the hold ends is the typed `async_work_pending` failure.
fn hold_for_async_work(
    session: &dyn ChildSession,
    tracked: &Tracked,
    turn: u64,
    completion: ChildCompletionPolicy,
    completed: RunnerOutcome,
    mut work: PendingAsyncWork,
) -> RunnerOutcome {
    let mut outcome = completed;
    loop {
        match hold_once(session, tracked, turn, completion, work.clone()) {
            Held::Gone => return outcome,
            Held::Failed(failure) => return failure,
            // upstream `settle(next)`: the woken turn's answer is held again while work is pending.
            Held::Woken(woken) => {
                if !matches!(woken, RunnerOutcome::Completed { .. }) {
                    return woken;
                }
                outcome = woken;
                let current = session.pending_async_work();
                let next = tracked.lock().answer_work(current);
                if let Some(next) = next {
                    work = next;
                    continue;
                }
                // The woken turn's own end may have queued an open-todo reminder: its turn answers instead.
                session.wait_until_settled();
                if !tracked.lock().woken {
                    return outcome;
                }
            }
        }
    }
}

fn hold_once(
    session: &dyn ChildSession,
    tracked: &Tracked,
    turn: u64,
    completion: ChildCompletionPolicy,
    work: PendingAsyncWork,
) -> Held {
    use crate::runners::async_work_hold::{
        AsyncWorkHold, HoldStep, abandoned_async_work_outcome, async_work_pending_outcome,
    };

    let timing = session.async_work_hold_timing();
    let mut hold = AsyncWorkHold::new(timing, work);
    {
        let mut state = tracked.lock();
        if state.aborted {
            return Held::Gone;
        }
        if state.turn != turn || state.disposed {
            return Held::Failed(abandoned_async_work_outcome(hold.work()));
        }
        // Armed since the completion branch (or the woken turn before this round) without a gap, so
        // a wake that started meanwhile is already in `woken`: it is followed, never cleared.
        state.holding = true;
    }
    let release = |tracked: &Tracked| tracked.lock().holding = false;
    let mut seen_activity = 0;
    loop {
        let woken = {
            let state = tracked.lock();
            let (mut state, _) = tracked
                .settled
                .wait_timeout_while(
                    state,
                    std::time::Duration::from_millis(timing.interval_ms),
                    |state| {
                        !(state.woken_done || state.aborted || state.disposed || state.turn != turn)
                    },
                )
                .unwrap_or_else(PoisonError::into_inner);
            // A cancelled turn is the caller's to settle as cancelled; a session that went away (a
            // dispose, a newer turn) leaves the work abandoned, never the progress note as the result.
            if state.aborted {
                return Held::Gone;
            }
            if state.turn != turn || state.disposed {
                return Held::Failed(abandoned_async_work_outcome(hold.work()));
            }
            if state.woken_done {
                let woken = turn_outcome(session, &state.observation, completion);
                state.woken = false;
                state.woken_done = false;
                state.activity = 0;
                return Held::Woken(woken);
            }
            if state.activity != seen_activity {
                seen_activity = state.activity;
                hold.activity();
            }
            state.woken
        };
        // upstream `hold.disarm()`: while the work's engine turn runs, its end answers, not a confirmation.
        if woken {
            continue;
        }
        if let HoldStep::Fail(why) = hold.confirm(session.pending_async_work(), session.is_idle()) {
            release(tracked);
            return Held::Failed(async_work_pending_outcome(hold.work(), &why));
        }
    }
}

fn settled_session_outcome(
    session: &dyn ChildSession,
    evidence: &crate::runners::async_work_hold::PendingWorkEvidence,
) -> RunnerOutcome {
    // A restored session whose file records its own async work as pending after its last answer:
    // that answer was a progress note, and the work died with the process that started it.
    if let Some(work) = evidence.pending() {
        return crate::runners::async_work_hold::abandoned_async_work_outcome(work);
    }
    match session.get_last_assistant_text() {
        Some(last) if !last.is_empty() => RunnerOutcome::completed(last),
        // A restored handle drains an ALREADY-SETTLED session, so this is not a turn verdict: an
        // absent final text is the normal shape of a child cut off after tool calls, not a child
        // failure. `ChildCompletionPolicy::FinalText` governs turns (`turn_outcome`), and the
        // respawn continuation runs the turn that produces the missing text.
        _ => RunnerOutcome::completed(""),
    }
}

/// The in-process child handle: each prompt runs on its own thread; `wait_for_idle` blocks until
/// the current turn settles. A follow-up while a turn runs queues on the session instead.
pub struct InProcessChildHandle {
    task_id: String,
    session: Arc<dyn ChildSession>,
    tracked: Arc<Tracked>,
    completion: ChildCompletionPolicy,
    native_pause: Option<super::native_run_pause::InProcessRunPause>,
    unsubscribe_observer: Mutex<Option<Unsubscribe>>,
}

impl InProcessChildHandle {
    fn tracked(
        task_id: &str,
        session: Arc<dyn ChildSession>,
        completion: ChildCompletionPolicy,
        evidence: crate::runners::async_work_hold::PendingWorkEvidence,
    ) -> Arc<Self> {
        let tracked = Arc::new(Tracked {
            state: Mutex::new(TrackedState {
                aborted: false,
                disposed: false,
                holding: false,
                woken: false,
                woken_done: false,
                phase: TurnPhase::Settled,
                continuing: false,
                answer_window: false,
                latched: None,
                activity: 0,
                turn: 0,
                outcome: Some(settled_session_outcome(session.as_ref(), &evidence)),
                outcomes: std::collections::HashMap::new(),
                observation: TurnObservation::default(),
            }),
            settled: Condvar::new(),
        });
        let observer = Arc::clone(&tracked);
        let live = Arc::downgrade(&session);
        let unsubscribe = session.subscribe(Arc::new(move |event| {
            let kind = event.get("type").and_then(Value::as_str);
            let starts = kind == Some("agent_start");
            // upstream `endsTurn`: an `agent_end` the engine retries does not end the turn.
            let ends = kind == Some("agent_end")
                && event.get("willRetry").and_then(Value::as_bool) != Some(true);
            // The work pending at this edge, read before taking the lock the reply thread holds
            // while it calls the session.
            let current = if starts || ends {
                live.upgrade()
                    .and_then(|session| session.pending_async_work())
            } else {
                None
            };
            let mut state = observer.lock();
            state.observation.observe(event);
            if state.holding {
                state.activity += 1;
            }
            if starts {
                state.turn_started(current);
            } else if ends {
                state.turn_ended(current);
                observer.settled.notify_all();
            }
        }));
        let native_pause = session.hold_session().map(|hold| {
            let child = session.clone();
            super::native_run_pause::create_in_process_run_pause(
                hold,
                Arc::new(move || Self::watch_engine_turn(child.clone(), completion)),
            )
        });
        Arc::new(Self {
            native_pause,
            task_id: task_id.to_string(),
            session,
            tracked,
            completion,
            unsubscribe_observer: Mutex::new(Some(unsubscribe)),
        })
    }

    pub fn create_staged_child_handle(
        task_id: &str,
        session: Arc<dyn ChildSession>,
        completion: ChildCompletionPolicy,
    ) -> Arc<Self> {
        Self::tracked(
            task_id,
            session,
            completion,
            crate::runners::async_work_hold::PendingWorkEvidence::NonePending,
        )
    }

    pub fn watch_engine_turn(
        session: Arc<dyn ChildSession>,
        completion: ChildCompletionPolicy,
    ) -> super::native_run_pause::EngineTurnWatch {
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let sender = Arc::new(Mutex::new(Some(send)));
        let pending = sender.clone();
        let observation = Arc::new(Mutex::new(TurnObservation {
            baseline: session.get_last_assistant_text(),
            ..Default::default()
        }));
        let observed = observation.clone();
        let child = session.clone();
        let started = std::sync::atomic::AtomicBool::new(false);
        let unsubscribe = session.subscribe(Arc::new(move |event| {
            if event["type"] == "agent_start" {
                started.store(true, std::sync::atomic::Ordering::Release);
            }
            if !started.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            observed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .observe(event);
            if event["type"] == "agent_end" {
                let outcome = turn_outcome(
                    child.as_ref(),
                    &observed.lock().unwrap_or_else(PoisonError::into_inner),
                    completion,
                );
                if let Some(sender) = pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                {
                    let _ = sender.send(outcome);
                }
            }
        }));
        let subscription = Arc::new(Mutex::new(Some(unsubscribe)));
        let cancel_subscription = subscription.clone();
        super::native_run_pause::EngineTurnWatch {
            outcome: Box::new(move || {
                let result = receive.recv().unwrap_or_else(|_| {
                    RunnerOutcome::error(
                        RunnerFailureKind::ChildTurnFailed,
                        "engine turn watch cancelled",
                    )
                });
                if let Some(unsubscribe) = subscription
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                {
                    unsubscribe();
                }
                result
            }),
            cancel: Box::new(move || {
                sender.lock().unwrap_or_else(PoisonError::into_inner).take();
                if let Some(unsubscribe) = cancel_subscription
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                {
                    unsubscribe();
                }
            }),
        }
    }

    /// `createChildHandle` with the DEFAULT `FinalText` policy; other callers keep this signature.
    pub fn start(task_id: &str, session: Arc<dyn ChildSession>, prompt_text: &str) -> Arc<Self> {
        Self::start_with_completion(
            task_id,
            session,
            prompt_text,
            ChildCompletionPolicy::FinalText,
        )
    }

    /// `createChildHandle`: start tracking and immediately run the initial prompt.
    pub fn start_with_completion(
        task_id: &str,
        session: Arc<dyn ChildSession>,
        prompt_text: &str,
        completion: ChildCompletionPolicy,
    ) -> Arc<Self> {
        let handle = Self::tracked(
            task_id,
            session,
            completion,
            crate::runners::async_work_hold::PendingWorkEvidence::NonePending,
        );
        handle.begin_turn(prompt_text);
        handle
    }

    /// `createRestoredChildHandle` with the DEFAULT `FinalText` policy; other callers keep this
    /// signature.
    pub fn restored(task_id: &str, session: Arc<dyn ChildSession>) -> Arc<Self> {
        Self::restored_with_completion(task_id, session, ChildCompletionPolicy::FinalText)
    }

    /// `createRestoredChildHandle`: no prompt is replayed; idle drains the transcript outcome.
    pub fn restored_with_completion(
        task_id: &str,
        session: Arc<dyn ChildSession>,
        completion: ChildCompletionPolicy,
    ) -> Arc<Self> {
        Self::restored_with_evidence(
            task_id,
            session,
            completion,
            crate::runners::async_work_hold::PendingWorkEvidence::Unrecorded,
        )
    }

    /// `createRestoredChildHandle` with what the session file records about the child's own async
    /// work after its last answer (omo#10487).
    pub fn restored_with_evidence(
        task_id: &str,
        session: Arc<dyn ChildSession>,
        completion: ChildCompletionPolicy,
        evidence: crate::runners::async_work_hold::PendingWorkEvidence,
    ) -> Arc<Self> {
        let handle = Self::tracked(task_id, session, completion, evidence);
        handle.session.park_idle_memory();
        handle
    }

    pub(crate) fn begin_turn(&self, text: &str) -> crate::pause::ports::ResumedChildTurn {
        self.begin_turn_as(text, None)
    }

    fn begin_turn_as(
        &self,
        text: &str,
        identity: Option<InputIdentity>,
    ) -> crate::pause::ports::ResumedChildTurn {
        self.begin_turn_with(text, identity, None)
    }

    fn begin_turn_with(
        &self,
        text: &str,
        identity: Option<InputIdentity>,
        text_options: Option<MessageTextOptions>,
    ) -> crate::pause::ports::ResumedChildTurn {
        // The host snapshots its transcript to answer this, so read it before taking the lock the
        // session event observer also needs; no turn is active here, so no event can race it.
        let baseline =
            self.session
                .get_last_assistant_text()
                .or_else(|| match &self.tracked.lock().outcome {
                    Some(RunnerOutcome::Completed { final_response })
                        if !final_response.is_empty() =>
                    {
                        Some(final_response.clone())
                    }
                    _ => None,
                });
        let turn = {
            let mut state = self.tracked.lock();
            state.aborted = false;
            state.woken = false;
            state.woken_done = false;
            state.phase = TurnPhase::Prompting;
            state.continuing = false;
            state.turn += 1;
            state.outcome = None;
            state.observation = TurnObservation {
                baseline,
                ..TurnObservation::default()
            };
            state.turn
        };
        let session = Arc::clone(&self.session);
        let tracked = Arc::clone(&self.tracked);
        let completion = self.completion;
        let text = text.to_string();
        let exact_tracked = Arc::clone(&tracked);
        thread::spawn(move || {
            let prompted = match (&identity, &text_options) {
                (identity, Some(options)) => {
                    session.prompt_with_text_options(&text, identity.as_ref(), options)
                }
                (Some(identity), None) => session.prompt_with_identity(&text, identity),
                (None, None) => session.prompt(&text),
            };
            tracked.wait_for_continuation(turn);
            let current = session.pending_async_work();
            let (outcome, work) = {
                let mut state = tracked.lock();
                if state.turn != turn {
                    state.outcomes.insert(turn, RunnerOutcome::Cancelled);
                    tracked.settled.notify_all();
                    return;
                }
                // upstream `settle`, as it ran when `prompt()` resolved: a wake that started in the
                // gap since then left the ended turn's observation and work set aside, and its own
                // observation (and `woken`) in place for the hold to follow.
                let set_aside = match std::mem::replace(&mut state.phase, TurnPhase::Settled) {
                    TurnPhase::Superseded { observation, work } => Some((observation, work)),
                    _ => None,
                };
                let observation = set_aside
                    .as_ref()
                    .map_or(&state.observation, |(observation, _)| observation);
                let outcome = match prompted {
                    _ if state.aborted => RunnerOutcome::Cancelled,
                    Err(error) => {
                        RunnerOutcome::error(RunnerFailureKind::ChildPromptFailed, error.message)
                    }
                    Ok(()) => turn_outcome(session.as_ref(), observation, completion),
                };
                let work = match set_aside {
                    _ if !matches!(outcome, RunnerOutcome::Completed { .. }) => None,
                    Some((_, work)) => work,
                    None => state.answer_work(current),
                };
                // The hold is armed before the lock is given up, so a wake starting from here on is
                // the hold's engine turn.
                if work.is_some() {
                    state.holding = true;
                    state.activity = 0;
                }
                (outcome, work)
            };
            let outcome = match work {
                Some(work) => {
                    let held = hold_for_async_work(
                        session.as_ref(),
                        &tracked,
                        turn,
                        completion,
                        outcome,
                        work,
                    );
                    tracked.lock().holding = false;
                    held
                }
                None => outcome,
            };
            session.park_idle_memory();
            let mut state = tracked.lock();
            if state.turn != turn {
                state.outcomes.insert(turn, outcome);
                tracked.settled.notify_all();
                return;
            }
            state.outcome = Some(if state.aborted {
                RunnerOutcome::Cancelled
            } else {
                outcome
            });
            let outcome = state.outcome.clone().expect("settled turn");
            state.outcomes.insert(turn, outcome);
            tracked.settled.notify_all();
        });
        crate::pause::ports::ResumedChildTurn {
            turn_id: turn.to_string(),
            outcome: Box::new(move || {
                let mut state = exact_tracked.lock();
                loop {
                    if let Some(outcome) = state.outcomes.remove(&turn) {
                        return outcome;
                    }
                    state = exact_tracked
                        .settled
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }),
        }
    }

    /// Whether a completed turn is held for the child's own async work.
    #[cfg(test)]
    pub(crate) fn holding(&self) -> bool {
        self.tracked.lock().holding
    }

    fn turn_active(&self) -> bool {
        self.tracked.lock().outcome.is_none()
    }

    pub fn session_id(&self) -> String {
        self.session.session_id()
    }

    pub fn wait_for_idle(&self) -> RunnerOutcome {
        let mut state = self.tracked.lock();
        loop {
            if let Some(outcome) = &state.outcome {
                return outcome.clone();
            }
            state = self
                .tracked
                .settled
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub fn follow_up_turn(&self, text: &str) -> Result<(), HostError> {
        let options = slash_text_options(text);
        if self.turn_active() || self.session.is_streaming() == Some(true) {
            return match &options {
                Some(options) => self
                    .session
                    .follow_up_with_text_options(text, None, options),
                None => self.session.follow_up(text),
            };
        }
        self.begin_turn_with(text, None, options);
        Ok(())
    }

    /// While a turn runs a follow-up is queued under its id; once idle it REVIVES the child with
    /// a fresh turn whose prompt carries the id.
    pub fn follow_up_turn_as(&self, text: &str, identity: &InputIdentity) -> Result<(), HostError> {
        let options = slash_text_options(text);
        if self.turn_active() || self.session.is_streaming() == Some(true) {
            return match &options {
                Some(options) => {
                    self.session
                        .follow_up_with_text_options(text, Some(identity), options)
                }
                None => self.session.follow_up_with_identity(text, identity),
            };
        }
        self.begin_turn_with(text, Some(identity.clone()), options);
        Ok(())
    }

    /// Steering a child that runs no turn starts one (omo fa3820adfe); a run the engine started is
    /// active before its events reach here, so the session is asked as well.
    pub fn steer_turn(
        &self,
        text: &str,
        identity: Option<&InputIdentity>,
    ) -> Result<(), HostError> {
        let options = slash_text_options(text);
        if self.turn_active() || self.session.is_streaming() == Some(true) {
            return match (identity, &options) {
                (Some(identity), Some(options)) => {
                    self.session
                        .steer_with_text_options(text, Some(identity), options)
                }
                (Some(identity), None) => self.session.steer_with_identity(text, identity),
                (None, Some(options)) => self.session.steer_with_text_options(text, None, options),
                (None, None) => self.session.steer(text),
            };
        }
        self.begin_turn_with(text, identity.cloned(), options);
        Ok(())
    }

    pub fn abort_turn(&self) -> Result<(), HostError> {
        self.tracked.lock().aborted = true;
        // A turn held for its own async work ends at once; no later turn runs.
        self.tracked.settled.notify_all();
        self.session.abort()
    }

    pub fn dispose_handle(&self) {
        {
            let mut state = self.tracked.lock();
            if state.disposed {
                return;
            }
            state.disposed = true;
        }
        self.tracked.settled.notify_all();
        let unsubscribe = self
            .unsubscribe_observer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(unsubscribe) = unsubscribe {
            unsubscribe();
        }
        self.session.dispose();
    }
}

pub fn dispose_rejected_session(session: &dyn ChildSession) -> Result<(), String> {
    session.dispose_checked()
}

impl ManagedChildHandle for InProcessChildHandle {
    fn start_initial_turn(&self, text: &str) -> Option<crate::pause::ports::ResumedChildTurn> {
        Some(self.begin_turn(text))
    }
    fn run_pause(&self) -> Option<&dyn crate::pause::native_child_pause::NativeRunPause> {
        self.native_pause
            .as_ref()
            .map(|pause| pause as &dyn crate::pause::native_child_pause::NativeRunPause)
            .or_else(|| self.session.run_pause())
    }
    fn task_id(&self) -> &str {
        &self.task_id
    }

    fn session_id(&self) -> Option<String> {
        Some(self.session.session_id())
    }

    fn pid(&self) -> Option<i64> {
        None
    }

    fn steer(&self, text: &str) -> Result<(), HostError> {
        self.steer_turn(text, None)
    }

    fn follow_up(&self, text: &str) -> Result<(), HostError> {
        self.follow_up_turn(text)
    }

    fn steer_with_identity(&self, text: &str, identity: &InputIdentity) -> Result<(), HostError> {
        self.steer_turn(text, Some(identity))
    }

    fn follow_up_with_identity(
        &self,
        text: &str,
        identity: &InputIdentity,
    ) -> Result<(), HostError> {
        self.follow_up_turn_as(text, identity)
    }

    fn rebind_workpool_identity(
        &self,
        identity: crate::manager::child_handle::WorkpoolChildIdentity,
    ) -> Option<Result<(), HostError>> {
        self.session
            .rebind_workpool_identity(WorkpoolChildIdentity {
                task_id: identity.task_id,
                state_dir: identity.state_dir,
                run_epoch: identity.run_epoch,
            })
    }

    fn abort(&self) -> Result<(), HostError> {
        self.abort_turn()
    }

    /// A cancel without abort lets the running turn reach its outcome boundary, but the session's
    /// queued steering/follow-up messages would each start another turn and keep the cancelled child
    /// working. Drop them so the turn in flight is the last one.
    fn mark_stopping(&self) {
        self.session.clear_queued_input();
    }

    fn subscribe(&self, listener: ManagedChildListener) -> Unsubscribe {
        self.session
            .subscribe(Arc::new(move |event| listener(&managed_event(event))))
    }

    fn wait_for_outcome(&self) -> RunnerOutcome {
        self.wait_for_idle()
    }

    fn last_assistant_text(&self) -> Option<String> {
        self.session
            .get_last_assistant_text()
            .or_else(|| match &self.tracked.lock().outcome {
                Some(RunnerOutcome::Completed { final_response }) if !final_response.is_empty() => {
                    Some(final_response.clone())
                }
                _ => None,
            })
    }

    fn dispose(&self) -> Result<(), HostError> {
        self.dispose_handle();
        Ok(())
    }
}
