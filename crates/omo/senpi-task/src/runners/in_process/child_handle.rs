//! Unified runner outcome types and the in-process child handle (`runners/in-process/child-handle.ts`).

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

use serde::Serialize;
use serde_json::Value;

use crate::host::HostError;
use crate::manager::child_handle::{
    InputIdentity, ManagedChildHandle, ManagedChildListener, Unsubscribe,
};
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
    fn async_work_hold_timing(&self) -> crate::runners::async_work_hold::HoldTiming {
        crate::runners::async_work_hold::HoldTiming::default()
    }
    fn park_idle_memory(&self) {}
    fn dispose(&self);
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

struct TrackedState {
    aborted: bool,
    disposed: bool,
    /// A completed turn is held while the child's own async work is pending.
    holding: bool,
    /// A turn started while held (the work's completion woke the child), and whether it ended.
    woken: bool,
    woken_done: bool,
    /// Every `agent_start` the observer has seen. The main turn's own start and a wake turn's are
    /// told apart by counting, not by clearing: a wake that starts and ends in the reply thread's
    /// gap (prompt returned, lock not yet regained) must survive that gap.
    starts_seen: u64,
    /// Starts seen when the current turn began: its own start is the next one, so a larger count at
    /// arm time means a later turn (a wake) started meanwhile.
    starts_at_turn_begin: u64,
    /// The wake the hold is following (its ordinal in `starts_seen`), kept until `hold_once` takes it.
    followed_start: Option<u64>,
    /// Session events seen while held: the child is doing something, so the hold's bound restarts.
    activity: u64,
    /// From the turn's end (`agent_end`) until a new `agent_start` supersedes the answer: work seen
    /// pending at that end stays evidence even if it drains before `prompt()` resolves, so it makes
    /// no difference whether the work drains just before or just after the turn's idle edge.
    answer_window: bool,
    latched: Option<crate::runners::async_work_hold::PendingAsyncWork>,
    turn: u64,
    outcome: Option<RunnerOutcome>,
    outcomes: std::collections::HashMap<u64, RunnerOutcome>,
    observation: TurnObservation,
}

struct Tracked {
    state: Mutex<TrackedState>,
    settled: Condvar,
}

impl Tracked {
    fn lock(&self) -> MutexGuard<'_, TrackedState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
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
) -> RunnerOutcome {
    let mut outcome = completed;
    loop {
        // The work the answer was given against: what the session reports now, else what it reported
        // when the turn ended.
        let Some(work) = session.pending_async_work().or_else(|| {
            let state = tracked.lock();
            state.answer_window.then(|| state.latched.clone()).flatten()
        }) else {
            return outcome;
        };
        match hold_once(session, tracked, turn, completion, work) {
            Held::Gone => return outcome,
            Held::Failed(failure) => return failure,
            // The woken turn can itself leave work pending.
            Held::Woken(woken) => {
                let completed = matches!(woken, RunnerOutcome::Completed { .. });
                outcome = woken;
                if !completed {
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
    work: crate::runners::async_work_hold::PendingAsyncWork,
) -> Held {
    use crate::runners::async_work_hold::{
        AsyncWorkHold, HoldStep, abandoned_async_work_outcome, async_work_pending_outcome,
    };

    let timing = session.async_work_hold_timing();
    let mut hold = AsyncWorkHold::new(timing, work);
    let baseline = session.get_last_assistant_text();
    {
        let mut state = tracked.lock();
        if state.aborted {
            return Held::Gone;
        }
        if state.turn != turn || state.disposed {
            return Held::Failed(abandoned_async_work_outcome(hold.work()));
        }
        // Armed by the turn that ended (or by the woken turn that ended before this hold): events
        // seen since then are kept, so a wake that raced this call is not lost. Which wake is
        // followed is the ordinal the completion branch recorded; a wake that started after the
        // branch armed (or after this turn began, when the branch did not run) is followed by its
        // own start.
        state.holding = true;
        let main_start = state.starts_at_turn_begin + 1;
        let followed = state
            .followed_start
            .or_else(|| (state.starts_seen > main_start).then_some(state.starts_seen));
        match followed {
            Some(start) => state.followed_start = Some(start),
            None => {
                state.woken = false;
                state.woken_done = false;
                state.observation = TurnObservation {
                    baseline,
                    ..TurnObservation::default()
                };
            }
        }
    }
    let release = |tracked: &Tracked| tracked.lock().holding = false;
    let mut seen_activity = 0;
    loop {
        {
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
                state.observation = TurnObservation::default();
                state.woken = false;
                state.woken_done = false;
                state.followed_start = None;
                state.activity = 0;
                return Held::Woken(woken);
            }
            if state.activity != seen_activity {
                seen_activity = state.activity;
                hold.activity();
            }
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
                starts_seen: 0,
                starts_at_turn_begin: 0,
                followed_start: None,
                activity: 0,
                answer_window: false,
                latched: None,
                turn: 0,
                outcome: Some(settled_session_outcome(session.as_ref(), &evidence)),
                outcomes: std::collections::HashMap::new(),
                observation: TurnObservation::default(),
            }),
            settled: Condvar::new(),
        });
        let observer = Arc::clone(&tracked);
        let observed_session = Arc::downgrade(&session);
        let unsubscribe = session.subscribe(Arc::new(move |event| {
            let event_type = event.get("type").and_then(Value::as_str);
            let ends_turn = event_type == Some("agent_end")
                && event.get("willRetry").and_then(Value::as_bool) != Some(true);
            // Read before taking the tracker's lock: the session answers from its own state.
            let pending_at_end = if ends_turn {
                observed_session
                    .upgrade()
                    .and_then(|session| session.pending_async_work())
            } else {
                None
            };
            let mut state = observer.lock();
            state.observation.observe(event);
            // The window closes only when the follow-up the manager sends starts a turn
            // (begin_turn), never at any agent_start: a wake that starts in the reply gap is
            // still the answer this window describes.
            if ends_turn {
                state.answer_window = true;
                // The first end's evidence stands: a wake's own end (pending already drained)
                // must not clear the work the held answer was given against.
                if state.latched.is_none() {
                    state.latched = pending_at_end;
                }
            }
            // The start and end of a turn are recorded whether or not a hold is armed yet, so a
            // wake turn that started and ended before the hold looked is still adopted by it.
            match event_type {
                Some("agent_start") => {
                    state.starts_seen += 1;
                    // A new turn's observation starts clean, whatever turn it is: the previous
                    // turn's text must never be read as this one's answer.
                    state.observation = TurnObservation::default();
                    state.woken = true;
                }
                Some("agent_end") if state.woken => {
                    state.woken_done = true;
                    observer.settled.notify_all();
                }
                _ => {}
            }
            if state.holding {
                state.activity += 1;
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
            state.followed_start = None;
            state.starts_at_turn_begin = state.starts_seen;
            state.answer_window = false;
            state.latched = None;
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
            let prompted = match &identity {
                Some(identity) => session.prompt_with_identity(&text, identity),
                None => session.prompt(&text),
            };
            let outcome = {
                let mut state = tracked.lock();
                if state.turn != turn {
                    state.outcomes.insert(turn, RunnerOutcome::Cancelled);
                    tracked.settled.notify_all();
                    return;
                }
                let outcome = match prompted {
                    _ if state.aborted => RunnerOutcome::Cancelled,
                    Err(error) => {
                        RunnerOutcome::error(RunnerFailureKind::ChildPromptFailed, error.message)
                    }
                    Ok(()) => turn_outcome(session.as_ref(), &state.observation, completion),
                };
                state.observation = TurnObservation::default();
                // From here a turn the work's completion starts is observed, whatever the session
                // reports next: the hold is armed before the lock is given up. A wake that already
                // started in this gap is kept (its ordinal is recorded); the main turn's own start
                // is not, so the result is never read as a wake of itself.
                if matches!(outcome, RunnerOutcome::Completed { .. }) {
                    state.holding = true;
                    state.activity = 0;
                    let main_start = state.starts_at_turn_begin + 1;
                    if state.starts_seen > main_start {
                        state.followed_start = Some(state.starts_seen);
                    } else {
                        state.woken = false;
                        state.woken_done = false;
                        state.followed_start = None;
                    }
                }
                outcome
            };
            let outcome = if matches!(outcome, RunnerOutcome::Completed { .. }) {
                let held =
                    hold_for_async_work(session.as_ref(), &tracked, turn, completion, outcome);
                tracked.lock().holding = false;
                held
            } else {
                outcome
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
        if self.turn_active() {
            return self.session.follow_up(text);
        }
        self.begin_turn(text);
        Ok(())
    }

    /// While a turn runs a follow-up is queued under its id; once idle it REVIVES the child with
    /// a fresh turn whose prompt carries the id.
    pub fn follow_up_turn_as(&self, text: &str, identity: &InputIdentity) -> Result<(), HostError> {
        if self.turn_active() {
            return self.session.follow_up_with_identity(text, identity);
        }
        self.begin_turn_as(text, Some(identity.clone()));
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

pub fn dispose_rejected_session(session: &dyn ChildSession) {
    session.dispose();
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
        self.session.steer(text)
    }

    fn follow_up(&self, text: &str) -> Result<(), HostError> {
        self.follow_up_turn(text)
    }

    fn steer_with_identity(&self, text: &str, identity: &InputIdentity) -> Result<(), HostError> {
        self.session.steer_with_identity(text, identity)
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
