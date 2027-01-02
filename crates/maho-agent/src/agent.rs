//! Port of senpi packages/agent/src/agent.ts.
//!
//! Stateful wrapper around the low-level agent loop. The TS class is shared by reference and
//! mutates its own fields from concurrent callbacks, so this port keeps the same shape with an
//! `Arc<AgentInner>` and interior mutability: `Agent` is a cheap clone of that handle.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use maho_ai::model::Model;
use maho_ai::types::{
    ContentBlock, ImageContent, Message, ModelThinkingLevel, OnPayload, OnResponse,
    ProviderRequestOptions, SimpleStreamOptions, ThinkingBudgets, ThinkingSelection, Transport,
    Usage, UsageCost, UserContent, UserMessage,
};
use maho_ai::utils::abort::{AbortController, AbortSignal};

use crate::agent_loop::{
    AgentEventSink, build_provider_context, run_agent_loop, run_agent_loop_continue,
};
use crate::assistant_terminal_state::now_ms;
use crate::stream_fn::get_default_stream_fn;
use crate::types::{
    AfterToolCall, AfterToolCallContext, AfterToolCallResult, AgentContext, AgentEvent,
    AgentLoopConfig, AgentLoopTurnUpdate, AgentMessage, AgentState, AgentTool, BeforeToolCall,
    BeforeToolCallContext, BeforeToolCallResult, ConvertToLlm, CursorExecHandlersConfig, GetApiKey,
    PendingQueue, PrepareNextTurnContext, QueueMode, ResolveUnknownToolCall,
    ShouldStopAfterTurnContext, StreamFn, ToolExecutionMode, TransformContext,
    model_thinking_level_to_reasoning, parse_thinking_level,
};

/// \`shouldStopAfterTurn\` as the host passes it: it also receives the active run signal.
pub type ShouldStopAfterTurnWithSignal = Arc<
    dyn Fn(
            ShouldStopAfterTurnContext,
            Option<AbortSignal>,
        ) -> maho_ai::types::BoxFuture<'static, bool>
        + Send
        + Sync,
>;

/// \`prepareNextTurn\` as the host passes it: it receives only the active run signal.
pub type PrepareNextTurnWithoutContext = Arc<
    dyn Fn(Option<AbortSignal>) -> maho_ai::types::BoxFuture<'static, Option<AgentLoopTurnUpdate>>
        + Send
        + Sync,
>;

/// \`prepareNextTurnWithContext\` as the host passes it: it also receives the active run signal.
pub type PrepareNextTurnWithContext = Arc<
    dyn Fn(
            PrepareNextTurnContext,
            Option<AbortSignal>,
        ) -> maho_ai::types::BoxFuture<'static, Option<AgentLoopTurnUpdate>>
        + Send
        + Sync,
>;

pub type AgentListener =
    Arc<dyn Fn(AgentEvent, AbortSignal) -> maho_ai::types::BoxFuture<'static, ()> + Send + Sync>;

pub type QueuedDrain = Arc<dyn Fn() -> Vec<AgentMessage> + Send + Sync>;

pub struct QueuedGiveBack {
    pub restorable: Arc<dyn Fn() -> bool + Send + Sync>,
    pub restore: Arc<dyn Fn() -> bool + Send + Sync>,
}

pub trait QueuedInputPort: Send + Sync {
    fn claim(
        &self,
        queue: PendingQueue,
        drain: QueuedDrain,
    ) -> maho_ai::types::BoxFuture<'static, Vec<AgentMessage>>;
    fn release(
        &self,
        queue: PendingQueue,
        messages: Vec<AgentMessage>,
        give_back: QueuedGiveBack,
    ) -> maho_ai::types::BoxFuture<'static, ()>;
    fn commit_consumption(
        &self,
        queue: PendingQueue,
        messages: Vec<AgentMessage>,
    ) -> maho_ai::types::BoxFuture<'static, Result<(), String>>;
}

fn default_convert_to_llm(messages: Vec<AgentMessage>) -> Vec<Message> {
    messages
        .into_iter()
        .filter(|message| {
            matches!(
                message.role(),
                "system" | "user" | "assistant" | "toolResult" | "configurationUpdate"
            )
        })
        .map(AgentMessage::into_llm)
        .collect()
}

fn empty_usage() -> Usage {
    Usage {
        context_usage: None,
        cost_unknown: None,
        input: 0,
        output: 0,
        cache_read: 0,
        cache_write: 0,
        cache_write_1h: None,
        reasoning: None,
        reasoning_summarized: None,
        total_tokens: 0,
        cost: UsageCost::default(),
    }
}

pub(crate) fn default_model() -> Model {
    Model {
        id: "unknown".to_owned(),
        name: "unknown".to_owned(),
        api: "unknown".to_owned(),
        provider: "unknown".to_owned(),
        base_url: String::new(),
        reasoning: false,
        default_thinking_level: None,
        thinking_level_map: None,
        input: Vec::new(),
        cost: maho_ai::types::ModelCost {
            unknown: None,
            effective_rates: None,
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
            tiers: None,
        },
        context_window: 0,
        max_tokens: 0,
        sampling_params: None,
        headers: None,
        cache_retention: None,
        prompt_cache: None,
        supports_assistant_prefill: None,
        upstream_model_id: None,
        deprecated: None,
        service_tier: None,
        recover_text_tool_calls: None,
        compat: None,
        input_limits: None,
        release_date: None,
    }
}

/// \`Partial<Omit<AgentState, "pendingToolCalls" | "isStreaming" | "streamingMessage" | "errorMessage">>\`.
#[derive(Clone, Default)]
pub struct PartialAgentState {
    pub system_prompt: Option<String>,
    pub model: Option<Model>,
    pub thinking_level: Option<ModelThinkingLevel>,
    pub thinking_selection: Option<ThinkingSelection>,
    pub reasoning_baseline: Option<String>,
    pub tools: Option<Vec<AgentTool>>,
    pub declared_tools: Option<Vec<AgentTool>>,
    pub messages: Option<Vec<AgentMessage>>,
}

/// Options for constructing an [`Agent`].
#[derive(Default)]
pub struct AgentOptions {
    /// Construction-time channel for senpi's session layer only.
    pub internal_channel: Option<crate::internal_events::InternalAgentChannel>,
    pub initial_state: Option<PartialAgentState>,
    pub convert_to_llm: Option<ConvertToLlm>,
    pub transform_context: Option<TransformContext>,
    pub stream_fn: Option<StreamFn>,
    pub get_api_key: Option<GetApiKey>,
    pub on_payload: Option<OnPayload>,
    pub on_response: Option<OnResponse>,
    pub before_tool_call: Option<BeforeToolCall>,
    pub after_tool_call: Option<AfterToolCall>,
    pub should_stop_after_turn: Option<ShouldStopAfterTurnWithSignal>,
    pub finish_turn: Option<crate::types::FinishTurn>,
    pub prepare_request: Option<crate::types::PrepareRequest>,
    pub queued_input_port: Option<Arc<dyn QueuedInputPort>>,
    pub prepare_next_turn: Option<PrepareNextTurnWithoutContext>,
    pub prepare_next_turn_with_context: Option<PrepareNextTurnWithContext>,
    pub steering_mode: Option<QueueMode>,
    pub follow_up_mode: Option<QueueMode>,
    pub session_id: Option<String>,
    pub thinking_budgets: Option<ThinkingBudgets>,
    pub transport: Option<Transport>,
    pub timeout_ms: Option<u64>,
    pub stream_start_timeout_ms: Option<u64>,
    /// Maximum time to await each raw subscriber; unset or 0 means the 60-second default
    /// (senpi#4054).
    pub listener_timeout_ms: Option<u64>,
    /// Optional bound on a provider request that receives no bytes at all, on routes that send
    /// keep-alives (senpi#4608).
    pub transport_silence_timeout_ms: Option<u64>,
    /// Optional bound on how long keep-alives alone may hold a provider request without content
    /// (senpi#5018).
    pub stream_keep_alive_timeout_ms: Option<u64>,
    pub max_retry_delay_ms: Option<u64>,
    pub tool_execution: Option<ToolExecutionMode>,
    pub removed_tool_hints: Option<BTreeMap<String, String>>,
    pub resolve_unknown_tool_call: Option<ResolveUnknownToolCall>,
    pub abort_server_side_fallback: Option<bool>,
    /// Cursor exec-channel tool handlers; see [`AgentLoopConfig::cursor_exec_handlers`].
    pub cursor_exec_handlers: Option<CursorExecHandlersConfig>,
}

/// Why a continuation could not start; the senpi `continue()` throws with these messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AgentContinueError {
    #[error("Agent is already processing. Wait for completion before continuing.")]
    AlreadyProcessing,
    #[error("No messages to continue from")]
    NoMessages,
    #[error("Cannot continue from message role: assistant")]
    AssistantTail,
}

#[derive(Clone, Default)]
pub struct AgentContinuationOptions {
    /// Keep queued steering and follow-up input out of the continuation's first provider request only.
    pub defer_queued_messages: Option<bool>,
    /// Override the provider stream idle timeout for the continuation's first provider request only.
    pub timeout_ms: Option<u64>,
    /// Override the provider stream-start timeout for the continuation's first provider request only.
    pub stream_start_timeout_ms: Option<u64>,
}

struct PendingMessageQueue {
    messages: Vec<AgentMessage>,
    clear_generation: u64,
    mode: QueueMode,
}

impl PendingMessageQueue {
    fn new(mode: QueueMode) -> Self {
        Self {
            messages: Vec::new(),
            clear_generation: 0,
            mode,
        }
    }

    fn enqueue(&mut self, message: AgentMessage) {
        self.messages.push(message);
    }

    fn has_items(&self) -> bool {
        !self.messages.is_empty()
    }

    fn clear_generation(&self) -> u64 {
        self.clear_generation
    }

    fn drain(&mut self) -> Vec<AgentMessage> {
        if self.mode == QueueMode::All {
            return std::mem::take(&mut self.messages);
        }
        if self.messages.is_empty() {
            return Vec::new();
        }
        let end = if is_background_notice(&self.messages[0]) {
            self.messages
                .iter()
                .take_while(|message| is_background_notice(message))
                .count()
        } else {
            1
        };
        self.messages.drain(..end).collect()
    }

    /// `drain`, or with `only` every message it names, each name taking one; the rest keep their places.
    fn drain_named(&mut self, only: Option<&Mutex<Vec<AgentMessage>>>) -> Vec<AgentMessage> {
        let Some(only) = only else {
            return self.drain();
        };
        let mut only = lock(only);
        let (taken, kept) = std::mem::take(&mut self.messages)
            .into_iter()
            .partition(|message| {
                if let Some(index) = only.iter().position(|named| named == message) {
                    only.remove(index);
                    true
                } else {
                    false
                }
            });
        self.messages = kept;
        taken
    }

    fn peek(&self) -> Vec<AgentMessage> {
        let mut snapshot = Self {
            messages: self.messages.clone(),
            clear_generation: self.clear_generation,
            mode: self.mode,
        };
        snapshot.drain()
    }

    /// Every queued message, whatever the drain mode.
    fn all(&self) -> Vec<AgentMessage> {
        self.messages.clone()
    }

    fn prepend(&mut self, messages: Vec<AgentMessage>) {
        let mut combined = messages;
        combined.append(&mut self.messages);
        self.messages = combined;
    }

    fn remove(&mut self, message: &AgentMessage) -> bool {
        if let Some(index) = self.messages.iter().position(|m| m == message) {
            self.messages.remove(index);
            true
        } else {
            false
        }
    }

    /// senpi `PendingMessageQueue.remove/replace` by identity: Rust messages are values, so the `occurrence`-th
    /// equal message stands for that object. `None` removes it; false once it was drained.
    fn change_nth(
        &mut self,
        message: &AgentMessage,
        occurrence: usize,
        next: Option<AgentMessage>,
    ) -> bool {
        let Some(index) = self
            .messages
            .iter()
            .enumerate()
            .filter(|(_, m)| *m == message)
            .nth(occurrence)
            .map(|(index, _)| index)
        else {
            return false;
        };
        match next {
            Some(next) => self.messages[index] = next,
            None => {
                self.messages.remove(index);
            }
        }
        true
    }

    fn clear(&mut self) {
        self.messages.clear();
        self.clear_generation += 1;
    }
}

/// One claim's drain from `queue`, with the clear generation that drain observed, so the batch can
/// still be given back while its consumption is not committed.
struct ClaimedBatch {
    queue: PendingQueue,
    messages: Vec<AgentMessage>,
    generation: u64,
}

/// The input a commit of claimed batches took, and whether a refused commit gave the rest back to
/// its queue.
struct CommittedInput {
    messages: Vec<AgentMessage>,
    gave_back: bool,
}

fn is_background_notice(message: &AgentMessage) -> bool {
    !matches!(
        message.role(),
        "system" | "user" | "assistant" | "toolResult"
    )
}

/// senpi `listenerTimeoutMs` default (senpi#4054).
const DEFAULT_LISTENER_TIMEOUT_MS: u64 = 60_000;

/// The next response id (senpi#10148). Process-wide, so two agents running in one task never share an id.
static NEXT_RESPONSE_ID: AtomicU64 = AtomicU64::new(0);

/// The rest of a run's events for a subscriber the run stopped waiting on.
type RetiredQueue = tokio::sync::mpsc::UnboundedSender<(AgentEvent, AbortSignal)>;
type RetiredListeners = Arc<Mutex<HashMap<u64, RetiredQueue>>>;

/// The response being streamed and how to end it (senpi#10148).
struct OpenResponse {
    id: u64,
    end: crate::internal_events::ResponseEndFn,
}

struct ActiveRun {
    completion: tokio::sync::watch::Sender<bool>,
    abort_controller: AbortController,
    suppress_queued_message_drain: bool,
    /// Subscribers whose call this run is waiting on, by subscription id.
    listener_waits: Arc<Mutex<HashSet<u64>>>,
    /// Subscribers this run stopped waiting on (abort, release, budget). Each still receives the
    /// rest of the run's events, in order, from a background queue behind its detached call.
    retired_listeners: RetiredListeners,
    listener_failure: Arc<Mutex<Option<String>>>,
    /// Bumped by `release_held_listeners` to wake the waits it released.
    listener_release: tokio::sync::watch::Sender<u64>,
    /// Bumped by `abandon_run` to wake every held wait, unbounded subscribers included (senpi#8804).
    listener_abandon: tokio::sync::watch::Sender<u64>,
}

struct RunEventHandles {
    controller: AbortController,
    listener_waits: Arc<Mutex<HashSet<u64>>>,
    retired_listeners: RetiredListeners,
    listener_failure: Arc<Mutex<Option<String>>>,
    listener_release: tokio::sync::watch::Sender<u64>,
    listener_abandon: tokio::sync::watch::Sender<u64>,
}

impl ActiveRun {
    fn event_handles(&self) -> RunEventHandles {
        RunEventHandles {
            controller: self.abort_controller.clone(),
            listener_waits: Arc::clone(&self.listener_waits),
            retired_listeners: Arc::clone(&self.retired_listeners),
            listener_failure: Arc::clone(&self.listener_failure),
            listener_release: self.listener_release.clone(),
            listener_abandon: self.listener_abandon.clone(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListenerOutcome {
    Settled,
    TimedOut,
    Aborted,
    Released,
    Abandoned,
}

struct RunGuard<'a> {
    agent: &'a Agent,
    controller: &'a AbortController,
    finished: bool,
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.controller.abort(None);
        }
        self.agent.finish_run_if_active(&self.controller.signal());
    }
}

struct Listeners {
    next_id: u64,
    entries: Vec<(u64, AgentListener)>,
    unbounded: HashSet<u64>,
}

/// Handle returned by [`Agent::subscribe`]; pass it back to [`Agent::unsubscribe`].
#[derive(Clone)]
pub struct AgentSubscription {
    id: u64,
}

/// Handle returned by [`Agent::on_transport_silence`]; pass it back to
/// [`Agent::remove_transport_silence_listener`] (senpi#4608).
#[derive(Clone)]
pub struct TransportSilenceSubscription {
    id: u64,
}

impl AgentSubscription {
    pub fn id(&self) -> u64 {
        self.id
    }
}

struct AgentInner {
    /// Construction-only: there is no getter and no attach path.
    internal_channel: Option<crate::internal_events::InternalAgentChannel>,
    state: Mutex<AgentState>,
    listeners: Mutex<Listeners>,
    /// Detached subscriber work still running, by subscription id (senpi#4054).
    detached_listener_work: Arc<tokio::sync::watch::Sender<BTreeMap<u64, usize>>>,
    next_transport_silence_id: AtomicU64,
    transport_silence_listeners:
        Mutex<Vec<(u64, crate::transport_silence::TransportSilenceListener)>>,
    /// senpi `Agent.onTransportActivity` (senpi#5018): called for every provider byte the active request
    /// received, keep-alives included, so a caller bounding that request's wait reads them as liveness.
    transport_activity_listeners:
        Mutex<Vec<(u64, crate::transport_silence::TransportActivityListener)>>,
    next_transport_activity_id: AtomicU64,
    steering_queue: Mutex<PendingMessageQueue>,
    follow_up_queue: Mutex<PendingMessageQueue>,
    active_run: Mutex<Option<ActiveRun>>,
    /// The response being streamed (senpi#10148). Its id tells a late verdict about it from one about the
    /// response after it.
    open_response: Mutex<Option<OpenResponse>>,
    settings: Mutex<AgentSettings>,
}

struct AgentSettings {
    convert_to_llm: ConvertToLlm,
    transform_context: Option<TransformContext>,
    stream_function: StreamFn,
    get_api_key: Option<GetApiKey>,
    on_payload: Option<OnPayload>,
    on_response: Option<OnResponse>,
    before_tool_call: Option<BeforeToolCall>,
    after_tool_call: Option<AfterToolCall>,
    should_stop_after_turn: Option<ShouldStopAfterTurnWithSignal>,
    finish_turn: Option<crate::types::FinishTurn>,
    prepare_request: Option<crate::types::PrepareRequest>,
    queued_input_port: Option<Arc<dyn QueuedInputPort>>,
    prepare_next_turn: Option<PrepareNextTurnWithoutContext>,
    prepare_next_turn_with_context: Option<PrepareNextTurnWithContext>,
    session_id: Option<String>,
    thinking_budgets: Option<ThinkingBudgets>,
    transport: Option<Transport>,
    timeout_ms: Option<u64>,
    stream_start_timeout_ms: Option<u64>,
    listener_timeout_ms: u64,
    transport_silence_timeout_ms: Option<u64>,
    stream_keep_alive_timeout_ms: Option<u64>,
    max_retry_delay_ms: Option<u64>,
    tool_execution: ToolExecutionMode,
    removed_tool_hints: BTreeMap<String, String>,
    resolve_unknown_tool_call: Option<ResolveUnknownToolCall>,
    abort_server_side_fallback: Option<bool>,
    cursor_exec_handlers: Option<CursorExecHandlersConfig>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Stateful wrapper around the low-level agent loop.
///
/// `Agent` owns the current transcript, emits lifecycle events, executes tools,
/// and exposes queueing APIs for steering and follow-up messages.
#[derive(Clone)]
pub struct Agent {
    inner: Arc<AgentInner>,
}

impl Agent {
    pub fn new(options: AgentOptions) -> Self {
        let listener_timeout_ms = options
            .listener_timeout_ms
            .filter(|timeout_ms| *timeout_ms > 0)
            .unwrap_or(DEFAULT_LISTENER_TIMEOUT_MS);
        let initial_state = options.initial_state.clone().unwrap_or_default();
        let mut state = AgentState::new(
            initial_state.system_prompt.clone().unwrap_or_default(),
            initial_state.model.clone().unwrap_or_else(default_model),
        );
        state.thinking_level = initial_state
            .thinking_level
            .unwrap_or(ModelThinkingLevel::Off);
        state.thinking_selection = initial_state.thinking_selection.clone();
        state.reasoning_baseline = initial_state.reasoning_baseline.clone();
        state.declared_tools = initial_state.declared_tools.clone();
        state.set_tools(initial_state.tools.clone().unwrap_or_default());
        state.set_messages(initial_state.messages.clone().unwrap_or_default());

        let settings = AgentSettings {
            convert_to_llm: options.convert_to_llm.clone().unwrap_or_else(|| {
                Arc::new(|messages| Box::pin(async move { default_convert_to_llm(messages) }))
            }),
            transform_context: options.transform_context.clone(),
            stream_function: options
                .stream_fn
                .clone()
                .unwrap_or_else(get_default_stream_fn),
            get_api_key: options.get_api_key.clone(),
            on_payload: options.on_payload.clone(),
            on_response: options.on_response.clone(),
            before_tool_call: options.before_tool_call.clone(),
            after_tool_call: options.after_tool_call.clone(),
            should_stop_after_turn: options.should_stop_after_turn.clone(),
            finish_turn: options.finish_turn.clone(),
            prepare_request: options.prepare_request.clone(),
            queued_input_port: options.queued_input_port.clone(),
            prepare_next_turn: options.prepare_next_turn.clone(),
            prepare_next_turn_with_context: options.prepare_next_turn_with_context.clone(),
            session_id: options.session_id.clone(),
            thinking_budgets: options.thinking_budgets.clone(),
            transport: options.transport,
            timeout_ms: options.timeout_ms,
            stream_start_timeout_ms: options.stream_start_timeout_ms,
            listener_timeout_ms,
            transport_silence_timeout_ms: options.transport_silence_timeout_ms,
            stream_keep_alive_timeout_ms: options.stream_keep_alive_timeout_ms,
            max_retry_delay_ms: options.max_retry_delay_ms,
            tool_execution: options
                .tool_execution
                .unwrap_or(ToolExecutionMode::Parallel),
            removed_tool_hints: options.removed_tool_hints.clone().unwrap_or_default(),
            resolve_unknown_tool_call: options.resolve_unknown_tool_call.clone(),
            abort_server_side_fallback: options.abort_server_side_fallback,
            cursor_exec_handlers: options.cursor_exec_handlers.clone(),
        };

        Self {
            inner: Arc::new(AgentInner {
                internal_channel: options.internal_channel.clone(),
                state: Mutex::new(state),
                listeners: Mutex::new(Listeners {
                    next_id: 0,
                    entries: Vec::new(),
                    unbounded: HashSet::new(),
                }),
                detached_listener_work: Arc::new(tokio::sync::watch::Sender::new(BTreeMap::new())),
                next_transport_silence_id: AtomicU64::new(0),
                transport_silence_listeners: Mutex::new(Vec::new()),
                transport_activity_listeners: Mutex::new(Vec::new()),
                next_transport_activity_id: AtomicU64::new(0),
                steering_queue: Mutex::new(PendingMessageQueue::new(
                    options.steering_mode.unwrap_or(QueueMode::OneAtATime),
                )),
                follow_up_queue: Mutex::new(PendingMessageQueue::new(
                    options.follow_up_mode.unwrap_or(QueueMode::OneAtATime),
                )),
                active_run: Mutex::new(None),
                open_response: Mutex::new(None),
                settings: Mutex::new(settings),
            }),
        }
    }

    /// Subscribe to agent lifecycle events.
    ///
    /// Listener promises are awaited in subscription order, within
    /// `listener_timeout_ms`, and are included in settlement. Abort releases
    /// outstanding waits; listeners receive the run's abort signal and must
    /// stop their own asynchronous work (senpi#4054).
    ///
    /// `agent_end` is the final emitted event for a run, but the agent does not
    /// become idle until all awaited listeners for that event have settled.
    pub fn subscribe(&self, listener: AgentListener) -> AgentSubscription {
        let mut listeners = lock(&self.inner.listeners);
        let id = listeners.next_id;
        listeners.next_id += 1;
        listeners.entries.push((id, listener));
        AgentSubscription { id }
    }

    /// Subscribe the host's own session listener: awaited in order like any subscriber, but never
    /// timed out and never released by `release_held_listeners` or normal aborts, only by
    /// `abandon_run` (senpi#4054).
    ///
    /// ADAPTATION: senpi's AgentSession listener is synchronous (it queues its own processing), so
    /// the listener budget never applies to it; the Rust session listener awaits that processing,
    /// extension handlers included, and the extension runner's own handler budgets and release
    /// bound it instead.
    pub fn subscribe_unbounded(&self, listener: AgentListener) -> AgentSubscription {
        let subscription = self.subscribe(listener);
        lock(&self.inner.listeners)
            .unbounded
            .insert(subscription.id);
        subscription
    }

    pub fn unsubscribe(&self, subscription: &AgentSubscription) {
        let mut listeners = lock(&self.inner.listeners);
        listeners.entries.retain(|(id, _)| *id != subscription.id);
        listeners.unbounded.remove(&subscription.id);
    }

    /// Current agent state (a snapshot; the TS getter returns the live object).
    pub fn state(&self) -> AgentState {
        lock(&self.inner.state).clone()
    }

    /// Read the active tool list under the lock without cloning the transcript.
    ///
    /// `state()` deep-clones the whole `AgentState`, hydrated transcript included; tool-only readers
    /// (tool listings rebuilt on every provider request and every eval-card render) borrow it here.
    /// `read` runs under the state lock, so it must not call back into this agent.
    pub fn with_tools<T>(&self, read: impl FnOnce(&[AgentTool]) -> T) -> T {
        let state = lock(&self.inner.state);
        read(state.tools())
    }

    /// Read several state fields from one consistent snapshot without cloning the whole state.
    ///
    /// For a caller that needs more than one field (for example the system prompt, tools and model
    /// of the next turn) and would otherwise deep-clone the transcript through `state()`. `read`
    /// runs under the state lock, so it must not call back into this agent.
    pub fn with_state<T>(&self, read: impl FnOnce(&AgentState) -> T) -> T {
        let state = lock(&self.inner.state);
        read(&state)
    }

    /// `state.messages.length` without cloning the transcript.
    pub fn message_count(&self) -> usize {
        lock(&self.inner.state).messages().len()
    }

    /// Read the newest message without cloning the transcript.
    ///
    /// `state()` clones the whole message list, and the interactive footer asks for context usage on
    /// every frame: cloning there cost 2.6 s of a 6.6 s frame on a 132 MB session. Reading the last
    /// message under the lock keeps that per-frame work proportional to one message.
    pub fn with_last_message<T>(&self, read: impl FnOnce(Option<&AgentMessage>) -> T) -> T {
        let state = lock(&self.inner.state);
        read(state.messages().last())
    }

    /// `with_messages` plus the transcript's revision, read under the same lock, for a caller that
    /// later commits a derived transcript through `set_messages_if_unchanged`.
    pub fn with_messages_at_revision<T>(&self, read: impl FnOnce(&[AgentMessage], u64) -> T) -> T {
        let state = lock(&self.inner.state);
        read(state.messages(), state.messages_revision())
    }

    /// `state.messages.length > 0` without cloning the transcript.
    pub fn has_messages(&self) -> bool {
        !lock(&self.inner.state).messages().is_empty()
    }

    /// Read the transcript under the lock without cloning the rest of the state.
    ///
    /// `state()` deep-clones the whole `AgentState`; a reader that needs one message, or only the
    /// message list, borrows it here instead.
    pub fn with_messages<T>(&self, read: impl FnOnce(&[AgentMessage]) -> T) -> T {
        let state = lock(&self.inner.state);
        read(state.messages())
    }

    /// `state.isStreaming || state.pendingToolCalls.size > 0`, read under one lock.
    pub fn is_streaming_or_has_pending_tool_calls(&self) -> bool {
        let state = lock(&self.inner.state);
        state.is_streaming || !state.pending_tool_calls.is_empty()
    }

    /// `state.tools.map(t => t.name)` without cloning the transcript or tool schemas.
    pub fn tool_names(&self) -> Vec<String> {
        lock(&self.inner.state)
            .tools()
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect()
    }

    /// Active tool names plus the named active tool, both from one consistent snapshot.
    pub fn tool_names_and_find(&self, name: &str) -> (Vec<String>, Option<AgentTool>) {
        let state = lock(&self.inner.state);
        let names = state
            .tools()
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        let tool = state
            .tools()
            .iter()
            .find(|candidate| candidate.name() == name)
            .cloned();
        (names, tool)
    }

    /// `state.model` alone, without cloning the transcript and tool list.
    pub fn model(&self) -> Model {
        lock(&self.inner.state).model.clone()
    }

    /// `state.thinkingLevel` alone.
    pub fn thinking_level(&self) -> ModelThinkingLevel {
        lock(&self.inner.state).thinking_level
    }

    /// `state.thinkingSelection` alone.
    pub fn thinking_selection(&self) -> Option<ThinkingSelection> {
        lock(&self.inner.state).thinking_selection.clone()
    }

    /// `state.isStreaming` alone.
    pub fn is_streaming(&self) -> bool {
        lock(&self.inner.state).is_streaming
    }

    /// `state.systemPrompt` alone.
    pub fn system_prompt(&self) -> String {
        lock(&self.inner.state).system_prompt.clone()
    }

    /// Assign `state.tools`, copying the provided top-level array.
    pub fn set_tools(&self, tools: Vec<AgentTool>) {
        lock(&self.inner.state).set_tools(tools);
    }

    pub fn set_declared_tools(&self, tools: Option<Vec<AgentTool>>) {
        lock(&self.inner.state).declared_tools = tools;
    }

    /// Assign `state.messages`, copying the provided top-level array.
    pub fn set_messages(&self, messages: Vec<AgentMessage>) {
        lock(&self.inner.state).set_messages(messages);
    }

    /// Extend `state.messages` under one lock: the transcript already held is neither copied nor
    /// replaced.
    pub fn append_messages(&self, messages: Vec<AgentMessage>) {
        lock(&self.inner.state).append_messages(messages);
    }

    /// Assign `state.messages` only when nothing assigned or appended a message since `revision`
    /// (from `with_messages_at_revision`) and `commit` agrees; returns whether it did. `commit` runs
    /// under the state lock just before the assignment, so whatever it publishes changes together
    /// with the transcript for a reader that checks it inside `with_messages`.
    pub fn set_messages_if_unchanged(
        &self,
        revision: u64,
        messages: Vec<AgentMessage>,
        commit: impl FnOnce(&AgentState) -> bool,
    ) -> bool {
        let mut state = lock(&self.inner.state);
        if state.messages_revision() != revision || !commit(&state) {
            return false;
        }
        state.set_messages(messages);
        true
    }

    /// Assign `state.messages` and run `publish` under the same state lock, so a reader that reads
    /// what `publish` changes inside `with_messages` sees it beside the assignment.
    pub fn set_messages_with(&self, messages: Vec<AgentMessage>, publish: impl FnOnce()) {
        let mut state = lock(&self.inner.state);
        publish();
        state.set_messages(messages);
    }

    pub fn set_system_prompt(&self, system_prompt: impl Into<String>) {
        lock(&self.inner.state).system_prompt = system_prompt.into();
    }

    pub fn set_model(&self, model: Model) {
        lock(&self.inner.state).model = model;
    }

    pub fn set_thinking_level(&self, level: ModelThinkingLevel) {
        lock(&self.inner.state).thinking_level = level;
    }

    /// Assign `state.thinkingSelection`.
    pub fn set_thinking_selection(&self, selection: Option<ThinkingSelection>) {
        lock(&self.inner.state).thinking_selection = selection;
    }

    /// `state.reasoningBaseline` alone.
    pub fn reasoning_baseline(&self) -> Option<String> {
        lock(&self.inner.state).reasoning_baseline.clone()
    }

    /// Assign `state.reasoningBaseline`.
    pub fn set_reasoning_baseline(&self, baseline: Option<String>) {
        lock(&self.inner.state).reasoning_baseline = baseline;
    }

    /// `state.reasoningBaseline ??= level`: keep the first pre-update reasoning level.
    pub fn init_reasoning_baseline(&self, level: &str) {
        lock(&self.inner.state)
            .reasoning_baseline
            .get_or_insert_with(|| level.to_owned());
    }

    pub fn steering_mode(&self) -> QueueMode {
        lock(&self.inner.steering_queue).mode
    }

    /// Controls how queued steering messages are drained.
    pub fn set_steering_mode(&self, mode: QueueMode) {
        lock(&self.inner.steering_queue).mode = mode;
    }

    pub fn follow_up_mode(&self) -> QueueMode {
        lock(&self.inner.follow_up_queue).mode
    }

    /// Controls how queued follow-up messages are drained.
    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        lock(&self.inner.follow_up_queue).mode = mode;
    }

    /// Queue a message to be injected after the current assistant turn finishes.
    pub fn steer(&self, message: AgentMessage) {
        self.steer_with(message, false);
    }

    /// `steer`; `ahead` puts the message before the ones already queued (an answer the agent asked for, senpi#3785).
    pub fn steer_with(&self, message: AgentMessage, ahead: bool) {
        let mut queue = lock(&self.inner.steering_queue);
        if ahead {
            queue.prepend(vec![message]);
        } else {
            queue.enqueue(message);
        }
    }

    /// Queue a message to run only after the agent would otherwise stop.
    pub fn follow_up(&self, message: AgentMessage) {
        self.follow_up_with(message, false);
    }

    /// `follow_up`; `ahead` as for `steer_with`.
    pub fn follow_up_with(&self, message: AgentMessage, ahead: bool) {
        let mut queue = lock(&self.inner.follow_up_queue);
        if ahead {
            queue.prepend(vec![message]);
        } else {
            queue.enqueue(message);
        }
    }

    /// Remove all queued steering messages.
    pub fn clear_steering_queue(&self) {
        lock(&self.inner.steering_queue).clear();
    }

    /// Remove all queued follow-up messages.
    pub fn clear_follow_up_queue(&self) {
        lock(&self.inner.follow_up_queue).clear();
    }

    /// Remove all queued steering and follow-up messages.
    pub fn clear_all_queues(&self) {
        self.clear_steering_queue();
        self.clear_follow_up_queue();
    }

    /// Returns true when either queue still contains pending messages.
    pub fn has_queued_messages(&self) -> bool {
        lock(&self.inner.steering_queue).has_items()
            || lock(&self.inner.follow_up_queue).has_items()
    }

    /// Preview selected messages without consuming them; `all` returns every queued message
    /// regardless of the queues' one-at-a-time drain mode (omo#14428).
    pub fn peek_queued_messages(&self, all: bool) -> Vec<AgentMessage> {
        if all {
            let mut steering = lock(&self.inner.steering_queue).all();
            steering.extend(lock(&self.inner.follow_up_queue).all());
            return steering;
        }
        let steering = lock(&self.inner.steering_queue).peek();
        if steering.is_empty() {
            return lock(&self.inner.follow_up_queue).peek();
        }
        steering
    }

    /// Every message still waiting in `queue`, in queue order, whatever its drain mode.
    pub fn queued_messages(&self, queue: PendingQueue) -> Vec<AgentMessage> {
        lock(self.pending_queue(queue)).messages.clone()
    }

    /// Returns true when `message` is still waiting in either pending queue.
    pub fn contains_queued_message(&self, message: &AgentMessage) -> bool {
        lock(&self.inner.steering_queue)
            .messages
            .iter()
            .any(|candidate| candidate == message)
            || lock(&self.inner.follow_up_queue)
                .messages
                .iter()
                .any(|candidate| candidate == message)
    }

    /// Remove one message from the named queue only, or try steering then follow-up if unspecified.
    /// Returns false once the message has been drained.
    pub fn remove_queued_message(
        &self,
        message: &AgentMessage,
        queue: Option<PendingQueue>,
    ) -> bool {
        if let Some(queue) = queue {
            return lock(self.pending_queue(queue)).remove(message);
        }
        lock(&self.inner.steering_queue).remove(message)
            || lock(&self.inner.follow_up_queue).remove(message)
    }

    /// Take the first message of either pending queue that `pick` selects, with the queue and the place it held,
    /// so a caller that cannot use it can give it back where it was (`restore_queued_message`). The queued message
    /// itself is returned, not a rebuilt copy, so whatever was stamped on it at enqueue time comes with it.
    pub fn take_queued_message(
        &self,
        pick: impl Fn(&AgentMessage) -> bool,
    ) -> Option<(PendingQueue, usize, AgentMessage)> {
        for queue in [PendingQueue::Steering, PendingQueue::FollowUp] {
            let mut pending = lock(self.pending_queue(queue));
            if let Some(index) = pending.messages.iter().position(&pick) {
                let message = pending.messages.remove(index);
                return Some((queue, index, message));
            }
        }
        None
    }

    /// Put a message `take_queued_message` took back into `queue` at `index`, or at the end when the queue has
    /// shrunk meanwhile.
    pub fn restore_queued_message(&self, queue: PendingQueue, index: usize, message: AgentMessage) {
        let mut pending = lock(self.pending_queue(queue));
        let at = index.min(pending.messages.len());
        pending.messages.insert(at, message);
    }

    /// senpi `removeQueuedMessage` / `replaceQueuedMessage`: remove (`next: None`) or replace, keeping its place,
    /// one queued message; false once it was drained into a turn. Replacing a message with itself is a read-only
    /// probe of whether it is still queued.
    ///
    /// ADAPTATION: upstream finds the message object by identity in either queue; Rust messages are values, so
    /// the caller names the queue and which of the equal messages in it it means (`occurrence`, 0-based).
    pub fn change_queued_message(
        &self,
        queue: PendingQueue,
        message: &AgentMessage,
        occurrence: usize,
        next: Option<AgentMessage>,
    ) -> bool {
        lock(self.pending_queue(queue)).change_nth(message, occurrence, next)
    }

    /// Active abort signal for the current run, if any.
    pub fn signal(&self) -> Option<AbortSignal> {
        lock(&self.inner.active_run)
            .as_ref()
            .map(|run| run.abort_controller.signal())
    }

    /// Abort the current run, if one is active.
    pub fn abort(&self, reason: Option<maho_ai::utils::abort::AbortReason>) {
        if let Some(run) = lock(&self.inner.active_run).as_ref() {
            run.abort_controller.abort(reason);
        }
    }

    /// Identifies the response being streamed, for [`Self::end_response`] (senpi#10148).
    pub fn response_id(&self) -> Option<u64> {
        lock(&self.inner.open_response).as_ref().map(|open| open.id)
    }

    /// Ends one streaming response as a completed reply; its run goes on, so queued input, hooks and settlement
    /// behave as after any reply (senpi#10148). `false` when that response is over, was aborted or holds a tool
    /// call.
    pub fn end_response(&self, id: u64) -> bool {
        let end = lock(&self.inner.open_response)
            .as_ref()
            .filter(|open| open.id == id)
            .map(|open| Arc::clone(&open.end));
        end.is_some_and(|end| end())
    }

    /// Maximum time to await each raw subscriber (senpi#4054).
    pub fn listener_timeout_ms(&self) -> u64 {
        lock(&self.inner.settings).listener_timeout_ms
    }

    /// senpi `releaseHeldListeners` (senpi#4054): stop waiting on the subscribers the current run is
    /// holding. A released call keeps running detached, and its subscriber receives the rest of the
    /// run's events behind it. Returns how many waits were released.
    pub fn release_held_listeners(&self) -> usize {
        let active = lock(&self.inner.active_run);
        let Some(run) = active.as_ref() else {
            return 0;
        };
        let released = std::mem::take(&mut *lock(&run.listener_waits)).len();
        if released > 0 {
            run.listener_release
                .send_modify(|generation| *generation = generation.wrapping_add(1));
        }
        released
    }

    /// Whether `subscription` still has a call a run stopped waiting on, or events queued behind it
    /// (senpi#4054).
    pub fn has_detached_listener_work(&self, subscription: &AgentSubscription) -> bool {
        self.inner
            .detached_listener_work
            .borrow()
            .contains_key(&subscription.id)
    }

    /// Resolves once `subscription` has no detached work left (senpi#4054).
    pub async fn wait_for_detached_listener_work(&self, subscription: &AgentSubscription) {
        let id = subscription.id;
        let mut work = self.inner.detached_listener_work.subscribe();
        let _ = work.wait_for(|work| !work.contains_key(&id)).await;
    }

    /// An independent settlement guard must allow each ordered subscriber its own budget (senpi#4054).
    pub fn listener_settlement_timeout_ms(&self) -> u64 {
        let count = lock(&self.inner.listeners).entries.len() as u64;
        self.listener_timeout_ms().saturating_mul(count.max(1))
    }

    /// Keep queued steering and follow-up messages for an external owner after
    /// this run reaches agent_end, without changing the active abort signal.
    /// This is ownership suppression for one active run; terminal error/abort
    /// parking is a separate stop-reason policy enforced by the run lifecycle.
    pub fn suppress_queued_message_drain(&self) {
        if let Some(run) = lock(&self.inner.active_run).as_mut() {
            run.suppress_queued_message_drain = true;
        }
    }

    /// Resolve when the current run and all awaited event listeners have finished.
    ///
    /// This resolves after `agent_end` listeners settle.
    pub async fn wait_for_idle(&self) {
        let receiver = lock(&self.inner.active_run)
            .as_ref()
            .map(|run| run.completion.subscribe());
        if let Some(mut receiver) = receiver {
            let _ = receiver.wait_for(|done| *done).await;
        }
    }

    /// Clear transcript state, runtime state, and queued messages.
    pub fn reset(&self) {
        if lock(&self.inner.active_run).is_some() {
            panic!("Agent is already processing. Wait for completion before resetting.");
        }

        {
            let mut state = lock(&self.inner.state);
            state.set_messages(Vec::new());
            state.is_streaming = false;
            state.streaming_message = None;
            state.pending_tool_calls.clear();
            state.error_message = None;
            state.provider_diagnostic = None;
        }
        self.clear_follow_up_queue();
        self.clear_steering_queue();
    }

    /// Start a new prompt from text, a single message, or a batch of messages. Input still queued
    /// when the run starts reaches the model ahead of this prompt (senpi#6308).
    pub async fn prompt(&self, input: AgentPromptInput) {
        if lock(&self.inner.active_run).is_some() {
            panic!(
                "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion."
            );
        }
        let messages = self.normalize_prompt_input(input);
        crate::heap_future::heap_future(|| {
            self.run_prompt_messages(messages, PromptRunOptions::default(), None)
        })
        .await;
    }

    /// `prompt` for a run whose start was claimed earlier: of the queued follow-ups only `follow_ups_ahead`, the
    /// ones already waiting at the claim, go ahead of it. Later ones wait for the run's follow-up polls, so they get
    /// their own turn (senpi#9274). Steering is taken as in `prompt`.
    pub async fn prompt_ahead_of_later_follow_ups(
        &self,
        input: AgentPromptInput,
        follow_ups_ahead: Vec<AgentMessage>,
    ) {
        if lock(&self.inner.active_run).is_some() {
            panic!(
                "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion."
            );
        }
        let messages = self.normalize_prompt_input(input);
        crate::heap_future::heap_future(|| {
            self.run_prompt_messages(
                messages,
                PromptRunOptions::default(),
                Some(follow_ups_ahead),
            )
        })
        .await;
    }

    /// Continue by delivering queued input first when a compaction leaves custom context at the tail.
    /// Queue-first recovery takes precedence over `deferQueuedMessages`: the selected queued message is
    /// the continuation input, while timeout overrides still apply to its first provider request.
    pub async fn continue_with_queued_messages(
        &self,
        options: AgentContinuationOptions,
    ) -> Result<(), AgentContinueError> {
        if lock(&self.inner.active_run).is_some() {
            return Err(AgentContinueError::AlreadyProcessing);
        }

        let last_role = lock(&self.inner.state)
            .messages()
            .last()
            .map(|message| message.role().to_owned());
        if last_role.as_deref() == Some("assistant") {
            return self.continue_run(options).await;
        }

        if lock(&self.inner.steering_queue).has_items() {
            self.run_queued_messages(
                PendingQueue::Steering,
                PromptRunOptions {
                    skip_initial_steering_poll: true,
                    initial_request_timeout_ms: options.timeout_ms,
                    initial_request_stream_start_timeout_ms: options.stream_start_timeout_ms,
                },
            )
            .await?;
            return Ok(());
        }

        if lock(&self.inner.follow_up_queue).has_items() {
            self.run_queued_messages(
                PendingQueue::FollowUp,
                PromptRunOptions {
                    skip_initial_steering_poll: false,
                    initial_request_timeout_ms: options.timeout_ms,
                    initial_request_stream_start_timeout_ms: options.stream_start_timeout_ms,
                },
            )
            .await?;
            return Ok(());
        }

        self.continue_run(options).await
    }

    /// Continue from the current transcript. The last message must be a user or tool-result message.
    /// Queue deferral and timeout overrides apply only to the first provider request; later requests in
    /// the same run and later runs use the configured Agent defaults.
    pub async fn continue_run(
        &self,
        options: AgentContinuationOptions,
    ) -> Result<(), AgentContinueError> {
        if lock(&self.inner.active_run).is_some() {
            return Err(AgentContinueError::AlreadyProcessing);
        }

        let last_message = lock(&self.inner.state).messages().last().cloned();
        let Some(last_message) = last_message else {
            return Err(AgentContinueError::NoMessages);
        };

        if last_message.role() == "assistant" {
            if lock(&self.inner.steering_queue).has_items() {
                self.run_queued_messages(
                    PendingQueue::Steering,
                    PromptRunOptions {
                        skip_initial_steering_poll: true,
                        initial_request_timeout_ms: options.timeout_ms,
                        initial_request_stream_start_timeout_ms: options.stream_start_timeout_ms,
                    },
                )
                .await?;
                return Ok(());
            }

            if lock(&self.inner.follow_up_queue).has_items() {
                self.run_queued_messages(
                    PendingQueue::FollowUp,
                    PromptRunOptions {
                        skip_initial_steering_poll: false,
                        initial_request_timeout_ms: options.timeout_ms,
                        initial_request_stream_start_timeout_ms: options.stream_start_timeout_ms,
                    },
                )
                .await?;
                return Ok(());
            }

            return Err(AgentContinueError::AssistantTail);
        }

        crate::heap_future::heap_future(|| self.run_continuation(options)).await
    }

    /// Explicit extension boundary continuation, including an assistant-only transcript tail.
    pub async fn continue_boundary(&self) -> Result<(), AgentContinueError> {
        if lock(&self.inner.active_run).is_some() {
            return Err(AgentContinueError::AlreadyProcessing);
        }
        if !self.has_messages() {
            return Err(AgentContinueError::NoMessages);
        }
        self.run_with_lifecycle(|signal| async move {
            Box::pin(run_agent_loop(
                Vec::new(),
                self.create_context_snapshot(),
                self.create_loop_config(PromptRunOptions::default()),
                run_event_sink(self.clone(), signal.clone()),
                signal,
                Some(self.stream_function()),
            ))
            .await;
        })
        .await
    }

    fn normalize_prompt_input(&self, input: AgentPromptInput) -> Vec<AgentMessage> {
        match input {
            AgentPromptInput::Messages(messages) => messages,
            AgentPromptInput::Message(message) => vec![message],
            AgentPromptInput::Text { text, images } => {
                let mut content = vec![ContentBlock::text(text)];
                content.extend(images.into_iter().map(ContentBlock::Image));
                vec![AgentMessage::Llm(Message::User(UserMessage {
                    content: UserContent::Blocks(content),
                    timestamp: now_ms(),
                    client_message_id: None,
                    client_turn_id: None,
                    details: None,
                    prompt_cache_breakpoint: None,
                }))]
            }
        }
    }

    async fn run_prompt_messages(
        &self,
        messages: Vec<AgentMessage>,
        options: PromptRunOptions,
        follow_ups_ahead: Option<Vec<AgentMessage>>,
    ) {
        self.run_with_lifecycle(|signal| {
            let messages = messages.clone();
            async move {
                // Input queued before this prompt (a stopped or error-ended run left it) goes
                // first, in submit order: steering, then follow-ups (senpi#6308).
                let queued = match self.take_every_queued_message(follow_ups_ahead).await {
                    Ok(queued) => queued,
                    Err(error) => {
                        let config = self.create_loop_config(options);
                        crate::agent_loop::emit_run_failure(
                            &config,
                            error.0,
                            true,
                            &run_event_sink(self.clone(), signal.clone()),
                        )
                        .await;
                        return;
                    }
                };
                // A refused commit gave input submitted before this prompt back to the follow-up
                // queue: the prompt queues behind it, so the run's own follow-up polls deliver both
                // in submit order, and a second refusal leaves the prompt queued rather than lost.
                let prompts = if queued.gave_back {
                    for message in messages {
                        self.follow_up(message);
                    }
                    queued.messages
                } else {
                    let mut prompts = queued.messages;
                    prompts.extend(messages);
                    prompts
                };
                let context = self.create_context_snapshot();
                let config = self.create_loop_config(options);
                crate::heap_future::heap_future(|| {
                    run_agent_loop(
                        prompts,
                        context,
                        config,
                        run_event_sink(self.clone(), signal.clone()),
                        signal,
                        Some(self.stream_function()),
                    )
                })
                .await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Agent is already processing."));
    }

    async fn run_queued_messages(
        &self,
        queue: PendingQueue,
        options: PromptRunOptions,
    ) -> Result<(), AgentContinueError> {
        self.run_with_lifecycle(|signal| async move {
            Box::pin(self.run_claimed_queue(queue, options, signal)).await;
        })
        .await
    }

    async fn run_claimed_queue(
        &self,
        queue: PendingQueue,
        options: PromptRunOptions,
        signal: Option<AbortSignal>,
    ) {
        let config = self.create_loop_config(options);
        let messages = match self.take_queued_messages(queue).await {
            Ok(messages) => messages,
            Err(error) => {
                crate::agent_loop::emit_run_failure(
                    &config,
                    error.0,
                    true,
                    &run_event_sink(self.clone(), signal.clone()),
                )
                .await;
                return;
            }
        };
        if messages.is_empty() {
            return;
        }
        Box::pin(run_agent_loop(
            messages,
            self.create_context_snapshot(),
            config,
            run_event_sink(self.clone(), signal.clone()),
            signal,
            Some(self.stream_function()),
        ))
        .await;
    }

    async fn run_continuation(
        &self,
        options: AgentContinuationOptions,
    ) -> Result<(), AgentContinueError> {
        self.run_with_lifecycle(|signal| async move {
            let context = self.create_context_snapshot();
            let config = self.create_loop_config(PromptRunOptions {
                skip_initial_steering_poll: options.defer_queued_messages == Some(true),
                initial_request_timeout_ms: options.timeout_ms,
                initial_request_stream_start_timeout_ms: options.stream_start_timeout_ms,
            });
            crate::heap_future::heap_future(|| {
                run_agent_loop_continue(
                    context,
                    config,
                    run_event_sink(self.clone(), signal.clone()),
                    signal,
                    Some(self.stream_function()),
                )
            })
            .await;
        })
        .await
    }

    fn create_context_snapshot(&self) -> AgentContext {
        let state = lock(&self.inner.state);
        AgentContext {
            system_prompt: state.system_prompt.clone(),
            messages: state.messages().to_vec(),
            tools: Some(state.tools().to_vec()),
            declared_tools: state.declared_tools.clone(),
        }
    }

    fn create_loop_config(&self, options: PromptRunOptions) -> AgentLoopConfig {
        // Read before the settings and state locks: events of this run's loop are accepted only
        // while it is active (senpi#8804).
        let run_signal = self.signal();
        let settings = lock(&self.inner.settings);
        let state = lock(&self.inner.state);

        let reasoning = match state.reasoning_baseline.as_deref() {
            Some(baseline) => parse_thinking_level(baseline),
            None => model_thinking_level_to_reasoning(state.thinking_level),
        };

        let mut config = AgentLoopConfig::new(state.model.clone(), settings.convert_to_llm.clone());
        // A run gets a progress sink only if an internal listener exists at run start.
        config.internal_progress_sink =
            crate::internal_events::internal_loop_sink(self.inner.internal_channel.as_ref());
        {
            // Weak: the loop config must not keep the agent alive through its own callback.
            let agent = Arc::downgrade(&self.inner);
            config.on_response_open = Some(Arc::new(move |end| {
                let inner = agent.upgrade()?;
                let mut open = lock(&inner.open_response);
                match end {
                    Some(end) => {
                        let id = NEXT_RESPONSE_ID.fetch_add(1, Ordering::SeqCst) + 1;
                        *open = Some(OpenResponse { id, end });
                        Some(id)
                    }
                    None => {
                        *open = None;
                        None
                    }
                }
            }));
        }
        if config.internal_progress_sink.is_some() {
            let agent = self.clone();
            let run_signal = run_signal.clone();
            config.captured_event_sink = Some(Arc::new(move |event| {
                let agent = agent.clone();
                let run_signal = run_signal.clone();
                Box::pin(async move { agent.emit_run_event(event, run_signal.as_ref()).await })
            }));
        }
        config.options = SimpleStreamOptions {
            stream: maho_ai::types::StreamOptions {
                request: ProviderRequestOptions {
                    timeout_ms: settings.timeout_ms,
                    max_retry_delay_ms: settings.max_retry_delay_ms,
                    on_payload: settings.on_payload.clone(),
                    on_response: settings.on_response.clone(),
                    abort_server_side_fallback: settings.abort_server_side_fallback,
                    ..ProviderRequestOptions::default()
                },
                session_id: settings.session_id.clone(),
                transport: settings.transport,
                ..maho_ai::types::StreamOptions::default()
            },
            reasoning,
            thinking_selection: state.thinking_selection.clone(),
            thinking_budgets: settings.thinking_budgets.clone(),
            ..SimpleStreamOptions::default()
        };
        config.transform_context = settings.transform_context.clone();
        config.get_api_key = settings.get_api_key.clone();
        config.stream_start_timeout_ms = settings.stream_start_timeout_ms;
        config.transport_silence_timeout_ms = settings.transport_silence_timeout_ms;
        {
            // Weak: the loop config must not keep the agent alive through its own callback.
            let agent = Arc::downgrade(&self.inner);
            config.on_transport_silence = Some(Arc::new(move |status| {
                let Some(inner) = agent.upgrade() else {
                    return;
                };
                let listeners: Vec<_> = lock(&inner.transport_silence_listeners)
                    .iter()
                    .map(|(_, listener)| Arc::clone(listener))
                    .collect();
                for listener in listeners {
                    listener(status);
                }
            }));
        }
        config.initial_request_timeout_ms = options.initial_request_timeout_ms;
        {
            // Weak: the loop config must not keep the agent alive through its own callback.
            let agent = Arc::downgrade(&self.inner);
            config.on_transport_activity = Some(Arc::new(move || {
                let Some(inner) = agent.upgrade() else {
                    return;
                };
                let listeners: Vec<_> = {
                    let guard = lock(&inner.transport_activity_listeners);
                    if guard.is_empty() {
                        return;
                    }
                    guard
                        .iter()
                        .map(|(_, listener)| Arc::clone(listener))
                        .collect()
                };
                for listener in listeners {
                    listener();
                }
            }));
        }
        config.initial_request_stream_start_timeout_ms =
            options.initial_request_stream_start_timeout_ms;
        config.tool_execution = Some(settings.tool_execution);
        config.removed_tool_hints = Some(settings.removed_tool_hints.clone());
        config.resolve_unknown_tool_call = settings.resolve_unknown_tool_call.clone();
        config.before_tool_call = settings.before_tool_call.clone();
        config.after_tool_call = settings.after_tool_call.clone();
        config.cursor_exec_handlers = settings.cursor_exec_handlers.clone();
        // `{ action: "end" }` ends the run without polling queues, so the fork's post-run queue drain is
        // suppressed for this run as well: queued input stays for its owner.
        config.finish_turn = settings.finish_turn.clone().map(|finish_turn| {
            let agent = self.clone();
            let wrapped: crate::types::FinishTurn = Arc::new(move |context, signal| {
                let agent = agent.clone();
                let finish_turn = finish_turn.clone();
                Box::pin(async move {
                    let decision = finish_turn(context, signal).await;
                    if decision == Some(crate::types::AgentTurnDecision::End) {
                        agent.suppress_queued_message_drain();
                    }
                    decision
                })
            });
            wrapped
        });
        config.prepare_request = settings.prepare_request.clone();

        if let Some(should_stop_after_turn) = settings.should_stop_after_turn.clone() {
            let agent = self.clone();
            config.should_stop_after_turn = Some(Arc::new(move |context| {
                let signal = agent.signal();
                should_stop_after_turn(context, signal)
            }));
        }

        if settings.prepare_next_turn_with_context.is_some() || settings.prepare_next_turn.is_some()
        {
            let agent = self.clone();
            let with_context = settings.prepare_next_turn_with_context.clone();
            let without_context = settings.prepare_next_turn.clone();
            config.prepare_next_turn = Some(Arc::new(move |context| {
                let signal = agent.signal();
                if let Some(with_context) = with_context.clone() {
                    return with_context(context, signal);
                }
                match without_context.clone() {
                    Some(without_context) => without_context(signal),
                    None => Box::pin(async { None }),
                }
            }));
        }

        let skip_initial_steering_poll =
            Arc::new(AtomicBool::new(options.skip_initial_steering_poll));
        let steering_generation = Arc::new(Mutex::new(
            lock(&self.inner.steering_queue).clear_generation(),
        ));
        let follow_up_generation = Arc::new(Mutex::new(
            lock(&self.inner.follow_up_queue).clear_generation(),
        ));
        let steering_generation_for_restore = steering_generation.clone();
        let follow_up_generation_for_restore = follow_up_generation.clone();

        let port = settings.queued_input_port.clone();
        let steering_port = port.clone();
        let steering_agent = self.clone();
        config.get_steering_messages = Some(Arc::new(move || {
            if skip_initial_steering_poll.swap(false, Ordering::SeqCst) {
                return Box::pin(async { Vec::new() });
            }
            let agent = steering_agent.clone();
            let generation = steering_generation.clone();
            let drain: QueuedDrain = Arc::new(move || {
                let mut queue = lock(&agent.inner.steering_queue);
                *lock(&generation) = queue.clear_generation();
                queue.drain()
            });
            match &steering_port {
                Some(port) => port.claim(PendingQueue::Steering, drain),
                None => {
                    let messages = drain();
                    Box::pin(async move { messages })
                }
            }
        }));

        let follow_up_port = port.clone();
        let follow_up_agent = self.clone();
        config.get_follow_up_messages = Some(Arc::new(move || {
            let agent = follow_up_agent.clone();
            let generation = follow_up_generation.clone();
            let drain: QueuedDrain = Arc::new(move || {
                let mut queue = lock(&agent.inner.follow_up_queue);
                *lock(&generation) = queue.clear_generation();
                queue.drain()
            });
            match &follow_up_port {
                Some(port) => port.claim(PendingQueue::FollowUp, drain),
                None => {
                    let messages = drain();
                    Box::pin(async move { messages })
                }
            }
        }));

        if let Some(port) = port.clone() {
            config.commit_queued_consumption = Some(Arc::new(move |queue, messages| {
                port.commit_consumption(queue, messages)
            }));
        }

        let restore_agent = self.clone();
        config.restore_pending_messages = Some(Arc::new(move |queue, messages| {
            let generation = match queue {
                PendingQueue::Steering => *lock(&steering_generation_for_restore),
                PendingQueue::FollowUp => *lock(&follow_up_generation_for_restore),
            };
            let give_back = restore_agent.give_back(queue, messages.clone(), generation);
            match &port {
                Some(port) => port.release(queue, messages, give_back),
                None => {
                    (give_back.restore)();
                    Box::pin(async {})
                }
            }
        }));

        config
    }

    fn pending_queue(&self, queue: PendingQueue) -> &Mutex<PendingMessageQueue> {
        match queue {
            PendingQueue::Steering => &self.inner.steering_queue,
            PendingQueue::FollowUp => &self.inner.follow_up_queue,
        }
    }

    fn give_back(
        &self,
        queue: PendingQueue,
        messages: Vec<AgentMessage>,
        generation: u64,
    ) -> QueuedGiveBack {
        let check_agent = self.clone();
        let restore_agent = self.clone();
        QueuedGiveBack {
            restorable: Arc::new(move || {
                lock(check_agent.pending_queue(queue)).clear_generation() == generation
            }),
            restore: Arc::new(move || {
                let mut pending = lock(restore_agent.pending_queue(queue));
                if pending.clear_generation() != generation {
                    return false;
                }
                pending.prepend(messages.clone());
                true
            }),
        }
    }

    /// The owner's queued-input port, with every error it reports tagged local.
    fn local_queued_input_port(&self) -> Option<Arc<crate::local_failure::LocalFailurePort>> {
        lock(&self.inner.settings)
            .queued_input_port
            .clone()
            .map(crate::local_failure::local_failure_port)
    }

    /// One drain of `queue`, claimed through the owner's port when there is one. `only` limits the drain to the
    /// messages it names.
    async fn claim_queued_batch(
        &self,
        port: Option<&crate::local_failure::LocalFailurePort>,
        queue: PendingQueue,
        only: Option<Arc<Mutex<Vec<AgentMessage>>>>,
    ) -> ClaimedBatch {
        let Some(port) = port else {
            let mut pending = lock(self.pending_queue(queue));
            return ClaimedBatch {
                queue,
                messages: pending.drain_named(only.as_deref()),
                generation: pending.clear_generation(),
            };
        };
        let generation = Arc::new(Mutex::new(
            lock(self.pending_queue(queue)).clear_generation(),
        ));
        let drain_generation = generation.clone();
        let agent = self.clone();
        let messages = port
            .claim(
                queue,
                Arc::new(move || {
                    let mut pending = lock(agent.pending_queue(queue));
                    *lock(&drain_generation) = pending.clear_generation();
                    pending.drain_named(only.as_deref())
                }),
            )
            .await;
        let generation = *lock(&generation);
        ClaimedBatch {
            queue,
            messages,
            generation,
        }
    }

    /// Commits claimed batches as one consumption per queue, steering first. The owner records
    /// committed input as consumed and never hands it out again, so a refused commit gives back
    /// only the batches not yet committed, newest first so each prepend keeps submit order. With
    /// nothing committed the refusal fails the take; once a queue is committed its input is taken,
    /// and the refused rest waits in its queue for the run's own polls, which commit it again and
    /// fail the run if the owner still refuses.
    async fn commit_claimed_batches(
        &self,
        port: Option<&crate::local_failure::LocalFailurePort>,
        batches: Vec<ClaimedBatch>,
    ) -> Result<CommittedInput, crate::local_failure::LocalFailure> {
        let Some(port) = port else {
            return Ok(CommittedInput {
                messages: batches
                    .into_iter()
                    .flat_map(|batch| batch.messages)
                    .collect(),
                gave_back: false,
            });
        };
        let mut taken = Vec::new();
        let mut committed = Vec::new();
        for queue in [PendingQueue::Steering, PendingQueue::FollowUp] {
            let messages: Vec<AgentMessage> = batches
                .iter()
                .filter(|batch| batch.queue == queue)
                .flat_map(|batch| batch.messages.iter().cloned())
                .collect();
            if messages.is_empty() {
                continue;
            }
            if let Err(error) = port.commit_local(queue, messages.clone()).await {
                let uncommitted = batches
                    .into_iter()
                    .filter(|batch| !committed.contains(&batch.queue));
                for batch in uncommitted.rev() {
                    let give_back =
                        self.give_back(batch.queue, batch.messages.clone(), batch.generation);
                    port.release(batch.queue, batch.messages, give_back).await;
                }
                return if committed.is_empty() {
                    Err(error)
                } else {
                    Ok(CommittedInput {
                        messages: taken,
                        gave_back: true,
                    })
                };
            }
            committed.push(queue);
            taken.extend(messages);
        }
        Ok(CommittedInput {
            messages: taken,
            gave_back: false,
        })
    }

    async fn take_queued_messages(
        &self,
        queue: PendingQueue,
    ) -> Result<Vec<AgentMessage>, crate::local_failure::LocalFailure> {
        let port = self.local_queued_input_port();
        let batch = self.claim_queued_batch(port.as_deref(), queue, None).await;
        self.commit_claimed_batches(port.as_deref(), vec![batch])
            .await
            .map(|committed| committed.messages)
    }

    /// Every message still queued when new input starts a run, steering first: it was submitted
    /// before that input, so the model reads it first (senpi#6308). Each queue drains whole,
    /// whatever its mode, so none of it lands behind the prompt. Every drain is claimed before any
    /// commit, so a refused commit never strands input an earlier commit already consumed. With
    /// `follow_ups_ahead`, only those follow-ups are taken.
    async fn take_every_queued_message(
        &self,
        follow_ups_ahead: Option<Vec<AgentMessage>>,
    ) -> Result<CommittedInput, crate::local_failure::LocalFailure> {
        let port = self.local_queued_input_port();
        let follow_ups_ahead = follow_ups_ahead.map(|messages| Arc::new(Mutex::new(messages)));
        let mut batches = Vec::new();
        for queue in [PendingQueue::Steering, PendingQueue::FollowUp] {
            let only = follow_ups_ahead
                .as_ref()
                .filter(|_| queue == PendingQueue::FollowUp);
            while lock(self.pending_queue(queue)).has_items()
                && only.is_none_or(|only| !lock(only).is_empty())
            {
                let batch = self
                    .claim_queued_batch(port.as_deref(), queue, only.cloned())
                    .await;
                if batch.messages.is_empty() {
                    break;
                }
                batches.push(batch);
            }
        }
        self.commit_claimed_batches(port.as_deref(), batches).await
    }

    pub fn set_finish_turn(&self, callback: Option<crate::types::FinishTurn>) {
        lock(&self.inner.settings).finish_turn = callback;
    }

    pub fn prepare_request(&self) -> Option<crate::types::PrepareRequest> {
        lock(&self.inner.settings).prepare_request.clone()
    }

    pub fn set_prepare_request(&self, callback: Option<crate::types::PrepareRequest>) {
        lock(&self.inner.settings).prepare_request = callback;
    }

    pub fn set_queued_input_port(&self, port: Option<Arc<dyn QueuedInputPort>>) {
        lock(&self.inner.settings).queued_input_port = port;
    }

    async fn run_with_lifecycle<F, Fut>(&self, executor: F) -> Result<(), AgentContinueError>
    where
        F: FnOnce(Option<AbortSignal>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let abort_controller = AbortController::new();
        {
            let mut slot = lock(&self.inner.active_run);
            if slot.is_some() {
                return Err(AgentContinueError::AlreadyProcessing);
            }
            let (completion, _) = tokio::sync::watch::channel(false);
            *slot = Some(ActiveRun {
                completion,
                abort_controller: abort_controller.clone(),
                suppress_queued_message_drain: false,
                listener_waits: Arc::new(Mutex::new(HashSet::new())),
                retired_listeners: Arc::new(Mutex::new(HashMap::new())),
                listener_failure: Arc::new(Mutex::new(None)),
                listener_release: tokio::sync::watch::Sender::new(0),
                listener_abandon: tokio::sync::watch::Sender::new(0),
            });
        }
        let mut guard = RunGuard {
            agent: self,
            controller: &abort_controller,
            finished: false,
        };

        {
            let mut state = lock(&self.inner.state);
            state.is_streaming = true;
            state.streaming_message = None;
            state.error_message = None;
            state.provider_diagnostic = None;
        }

        // Snapshot the listener-failure slot before awaiting: a MutexGuard held across the await
        // would make this future non-Send and poison every caller that spawns it.
        let listener_failure_slot = lock(&self.inner.active_run)
            .as_ref()
            .map(|run| Arc::clone(&run.listener_failure));

        let run_signal = abort_controller.signal();
        crate::heap_future::heap_future(|| executor(Some(run_signal.clone()))).await;
        // An abandoned run already emitted its terminal events and freed the agent (senpi#8804).
        if !self.is_active_run(&run_signal) {
            guard.finished = true;
            return Ok(());
        }
        self.emit_listener_failure(listener_failure_slot.as_ref(), &run_signal)
            .await;

        // A provider-returned terminal error/abort has no safe implicit owner for
        // queued work. Park it until an external retry/compaction owner continues,
        // or until a later admitted prompt takes it ahead of its own input.
        loop {
            let run_continues = {
                let active_run = lock(&self.inner.active_run);
                match active_run.as_ref() {
                    Some(run) => {
                        run.abort_controller.signal().same_signal(&run_signal)
                            && !run_signal.aborted()
                            && !run.suppress_queued_message_drain
                    }
                    None => false,
                }
            };
            if !run_continues
                || !self.can_drain_queued_messages_after_run()
                || !self.has_queued_messages()
            {
                break;
            }
            self.run_queued_messages_after_agent_end(Some(run_signal.clone()))
                .await;
            if !self.is_active_run(&run_signal) {
                guard.finished = true;
                return Ok(());
            }
            self.emit_listener_failure(listener_failure_slot.as_ref(), &run_signal)
                .await;
        }

        guard.finished = true;
        Ok(())
    }

    /// Terminalize a run its abort could not end (senpi#8804): something the loop awaits ignores
    /// the abort signal, so the run would otherwise hold the agent forever. The aborted terminal
    /// events go out under a fresh run context, then the agent is free; any later event the
    /// abandoned loop emits is dropped, and queued input stays queued. Returns false when no run
    /// is active.
    pub async fn abandon_run(&self, reason: maho_ai::utils::abort::AbortReason) -> bool {
        let terminal_controller = AbortController::new();
        let (abandoned_controller, listener_waits, listener_release, listener_abandon) = {
            let mut slot = lock(&self.inner.active_run);
            let Some(abandoned) = slot.take() else {
                return false;
            };
            *slot = Some(ActiveRun {
                completion: abandoned.completion,
                abort_controller: terminal_controller.clone(),
                suppress_queued_message_drain: true,
                listener_waits: Arc::new(Mutex::new(HashSet::new())),
                retired_listeners: Arc::new(Mutex::new(HashMap::new())),
                listener_failure: Arc::new(Mutex::new(None)),
                listener_release: tokio::sync::watch::Sender::new(0),
                listener_abandon: tokio::sync::watch::Sender::new(0),
            });
            (
                abandoned.abort_controller,
                abandoned.listener_waits,
                abandoned.listener_release,
                abandoned.listener_abandon,
            )
        };
        // Guard the terminal run context so cancellation or a panicking subscriber during
        // `emit_abandoned_run` still calls `finish_run_if_active` and never leaves the agent stuck.
        let mut guard = RunGuard {
            agent: self,
            controller: &terminal_controller,
            finished: false,
        };
        if !abandoned_controller.signal().aborted() {
            abandoned_controller.abort(Some(reason.clone()));
        }
        lock(&listener_waits).clear();
        listener_release.send_modify(|generation| *generation = generation.wrapping_add(1));
        listener_abandon.send_modify(|generation| *generation = generation.wrapping_add(1));
        let config = self.create_loop_config(PromptRunOptions::default());
        let terminal_signal = terminal_controller.signal();
        crate::agent_loop::emit_abandoned_run(
            &config,
            reason.message,
            &run_event_sink(self.clone(), Some(terminal_signal)),
        )
        .await;
        guard.finished = true;
        drop(guard);
        true
    }

    fn is_active_run(&self, run_signal: &AbortSignal) -> bool {
        lock(&self.inner.active_run)
            .as_ref()
            .is_some_and(|run| run.abort_controller.signal().same_signal(run_signal))
    }

    /// A subscriber that ran out of its budget ends the run as a local failure (senpi#4054). The
    /// Rust event sink cannot throw into the loop, so the loop's own terminal events come first and
    /// the failure follows as a second terminal sequence, as senpi's `handleRunFailure` emits after
    /// a throwing `agent_end` listener. The slot is drained, so a later timeout reports once more.
    async fn emit_listener_failure(
        &self,
        slot: Option<&Arc<Mutex<Option<String>>>>,
        run_signal: &AbortSignal,
    ) {
        let failure = slot.and_then(|slot| lock(slot).take());
        let Some(failure) = failure else {
            return;
        };
        let config = self.create_loop_config(PromptRunOptions::default());
        crate::agent_loop::emit_run_failure(
            &config,
            failure,
            true,
            &run_event_sink(self.clone(), Some(run_signal.clone())),
        )
        .await;
    }

    fn can_drain_queued_messages_after_run(&self) -> bool {
        let state = lock(&self.inner.state);
        let Some(last_message) = state.messages().last() else {
            return true;
        };
        match last_message.as_assistant() {
            Some(assistant) => {
                assistant.stop_reason != maho_ai::types::StopReason::Error
                    && assistant.stop_reason != maho_ai::types::StopReason::Aborted
            }
            None => true,
        }
    }

    async fn run_queued_messages_after_agent_end(&self, signal: Option<AbortSignal>) {
        if lock(&self.inner.steering_queue).has_items() {
            self.run_claimed_queue(
                PendingQueue::Steering,
                PromptRunOptions {
                    skip_initial_steering_poll: true,
                    initial_request_timeout_ms: None,
                    initial_request_stream_start_timeout_ms: None,
                },
                signal,
            )
            .await;
            return;
        }
        if lock(&self.inner.follow_up_queue).has_items() {
            self.run_claimed_queue(PendingQueue::FollowUp, PromptRunOptions::default(), signal)
                .await;
        }
    }

    /// `finishRun`, only for the run that is still the active one: an abandoned run's late
    /// settlement must not end the run that replaced it (senpi#8804).
    fn finish_run_if_active(&self, run_signal: &AbortSignal) {
        let mut state = lock(&self.inner.state);
        let mut active_run = lock(&self.inner.active_run);
        let Some(run) = active_run.as_ref() else {
            return;
        };
        if !run.abort_controller.signal().same_signal(run_signal) {
            return;
        }
        state.is_streaming = false;
        state.streaming_message = None;
        state.pending_tool_calls.clear();
        let _ = run.completion.send(true);
        *active_run = None;
    }

    /// Reduce internal state for a loop event, then await listeners.
    ///
    /// `agent_end` only means no further loop events will be emitted. The run is
    /// considered idle later, after all awaited listeners for `agent_end` finish
    /// and `finishRun()` clears runtime-owned state.
    async fn process_events(&self, event: AgentEvent) {
        self.process_captured_events(maho_ai::utils::assistant_capture::Captured::bare(event))
            .await;
    }

    /// `processEvents` for an event that may carry its assistant capture; only the internal
    /// channel sees the capture, public listeners get the bare event.
    async fn process_captured_events(
        &self,
        captured: maho_ai::utils::assistant_capture::Captured<AgentEvent>,
    ) {
        let run = {
            let mut state = lock(&self.inner.state);
            reduce_event(&mut state, &captured.value);
            lock(&self.inner.active_run)
                .as_ref()
                .map(ActiveRun::event_handles)
        };
        let Some(run) = run else {
            // TS throws "Agent listener invoked outside active run"; the Rust event sink has no
            // error channel, and no loop event is ever emitted outside a run.
            return;
        };
        self.dispatch_run_event(captured, &run).await;
    }

    /// The listener half of `processEvents`, for the run `run` belongs to.
    async fn dispatch_run_event(
        &self,
        captured: maho_ai::utils::assistant_capture::Captured<AgentEvent>,
        run: &RunEventHandles,
    ) {
        let event = captured.value.clone();
        if let Some(internal) = crate::internal_events::dispatch_internal_agent(
            self.inner.internal_channel.as_ref(),
            crate::internal_events::InternalEvent::Event(Box::new(captured)),
        ) {
            internal.await;
        }
        let listeners: Vec<(u64, AgentListener, bool)> = {
            let listeners = lock(&self.inner.listeners);
            listeners
                .entries
                .iter()
                .map(|(id, listener)| (*id, listener.clone(), !listeners.unbounded.contains(id)))
                .collect()
        };
        let last = listeners.len().saturating_sub(1);
        let mut owned = Some(event);
        for (index, (listener_id, listener, bounded)) in listeners.iter().enumerate() {
            let next = if index == last {
                owned.take()
            } else {
                owned.clone()
            };
            if let Some(next) = next
                && !self
                    .await_listener(*listener_id, listener, *bounded, next, run)
                    .await
            {
                return;
            }
        }
    }

    /// senpi `awaitListener` (senpi#4054): one subscriber's call, bounded by its budget, ended early
    /// by the run's abort or by `release_held_listeners`. An unfinished call is never dropped
    /// (dropping cancels what it owns, a held extension handler's registration included): it keeps
    /// running detached, and the subscriber receives the rest of the run's events behind it. An
    /// unbounded subscriber (`subscribe_unbounded`) has no budget and is released only by
    /// `abandon_run`. Returns `false` when the run was abandoned or failed by a subscriber timeout
    /// so later subscribers stop seeing this event (senpi#8804).
    async fn await_listener(
        &self,
        listener_id: u64,
        listener: &AgentListener,
        bounded: bool,
        event: AgentEvent,
        run: &RunEventHandles,
    ) -> bool {
        let signal = run.controller.signal();
        // An abandoned run's loop stops reaching subscribers mid-event (senpi#8804).
        if !self.is_active_run(&signal) {
            return false;
        }
        if !bounded {
            let mut abandon = run.listener_abandon.subscribe();
            if !self.is_active_run(&signal) {
                return false;
            }
            let mut call = listener(event, signal.clone());
            let abandoned = async {
                if abandon.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            let was_abandoned = tokio::select! {
                biased;
                () = &mut call => false,
                () = abandoned => true,
            };
            if was_abandoned {
                tokio::spawn(call);
                return false;
            }
            return self.is_active_run(&signal);
        }
        if let Some(queue) = lock(&run.retired_listeners).get(&listener_id).cloned() {
            let _closed = queue.send((event, signal));
            return true;
        }
        let mut release = run.listener_release.subscribe();
        let mut abandon = run.listener_abandon.subscribe();
        lock(&run.listener_waits).insert(listener_id);
        if !self.is_active_run(&signal) {
            lock(&run.listener_waits).remove(&listener_id);
            return false;
        }
        let mut call = listener(event.clone(), signal.clone());
        let timeout_ms = self.listener_timeout_ms();
        let released = async {
            if release.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        let abandoned = async {
            if abandon.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        let outcome = tokio::select! {
            biased;
            () = &mut call => ListenerOutcome::Settled,
            () = abandoned => ListenerOutcome::Abandoned,
            () = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)) => {
                ListenerOutcome::TimedOut
            }
            () = signal.cancelled() => ListenerOutcome::Aborted,
            () = released => ListenerOutcome::Released,
        };
        let was_held = lock(&run.listener_waits).remove(&listener_id);
        if outcome == ListenerOutcome::Settled {
            return self.is_active_run(&signal);
        }
        if outcome == ListenerOutcome::Abandoned || !self.is_active_run(&signal) {
            tokio::spawn(call);
            return false;
        }
        self.retire_listener(listener_id, listener, call, &run.retired_listeners);
        if outcome != ListenerOutcome::TimedOut || !was_held {
            return true;
        }
        let name = format!("subscriber #{}", listener_id + 1);
        let message = format!(
            "Agent subscriber {name} timed out during {} after {timeout_ms}ms",
            agent_event_type_name(&event)
        );
        eprintln!(
            "Agent subscriber timeout listener={name} event={} timeoutMs={timeout_ms}",
            agent_event_type_name(&event)
        );
        {
            let mut slot = lock(&run.listener_failure);
            if slot.is_none() {
                *slot = Some(message.clone());
            }
        }
        run.controller
            .abort(Some(maho_ai::utils::abort::AbortReason::new(
                "LocalFailure",
                message,
            )));
        false
    }

    /// Detach `call` and route the subscriber's later events of this run through an ordered queue
    /// served behind it, so a stuck subscriber can no longer hold the run (senpi#4054).
    fn retire_listener(
        &self,
        listener_id: u64,
        listener: &AgentListener,
        call: maho_ai::types::BoxFuture<'static, ()>,
        retired: &RetiredListeners,
    ) {
        let (queue, mut queued) = tokio::sync::mpsc::unbounded_channel();
        lock(retired).insert(listener_id, queue);
        let work = Arc::clone(&self.inner.detached_listener_work);
        work.send_modify(|work| *work.entry(listener_id).or_insert(0) += 1);
        let listener = Arc::clone(listener);
        tokio::spawn(async move {
            call.await;
            while let Some((event, signal)) = queued.recv().await {
                listener(event, signal).await;
            }
            work.send_modify(|work| {
                let remaining = work
                    .get(&listener_id)
                    .map_or(0, |count| count.saturating_sub(1));
                if remaining == 0 {
                    work.remove(&listener_id);
                } else {
                    work.insert(listener_id, remaining);
                }
            });
        });
    }

    /// `emitRunEvent`: a loop event reaches listeners only while its own run is the active one and
    /// no subscriber has failed it, so an abandoned loop's late events are dropped (senpi#8804).
    /// The check, the state reduction and the capture of the run's listener context happen under
    /// one lock pair, so an abandon cannot slip between.
    async fn emit_run_event(
        &self,
        captured: maho_ai::utils::assistant_capture::Captured<AgentEvent>,
        run_signal: Option<&AbortSignal>,
    ) {
        let Some(run_signal) = run_signal else {
            self.process_captured_events(captured).await;
            return;
        };
        let run = {
            let mut state = lock(&self.inner.state);
            let active_run = lock(&self.inner.active_run);
            let Some(run) = active_run.as_ref().filter(|run| {
                run.abort_controller.signal().same_signal(run_signal)
                    && lock(&run.listener_failure).is_none()
            }) else {
                return;
            };
            reduce_event(&mut state, &captured.value);
            run.event_handles()
        };
        self.dispatch_run_event(captured, &run).await;
    }

    /// Emit a host-generated event through the normal listener pipeline.
    ///
    /// Used by the Cursor exec bridge: bridge-run tools execute inside the
    /// provider stream, outside the loop's executor, so their
    /// `tool_execution_start`/`tool_execution_end` lifecycle must be injected
    /// here or the live tool card for a synthesized call never resolves.
    /// A bridge execution may settle after an aborted run has already ended; its
    /// late lifecycle event belongs to that finished run and must be discarded.
    pub async fn emit_external_event(&self, event: AgentEvent, run_signal: Option<AbortSignal>) {
        let Some(run_signal) = run_signal.or_else(|| self.signal()) else {
            return;
        };
        self.emit_run_event(
            maho_ai::utils::assistant_capture::Captured::bare(event),
            Some(&run_signal),
        )
        .await;
    }

    pub async fn build_provider_context(
        &self,
        context: &AgentContext,
        signal: Option<AbortSignal>,
    ) -> maho_ai::types::Context {
        let config = self.create_loop_config(PromptRunOptions::default());
        build_provider_context(context, &config, signal.as_ref()).await
    }

    /// `Agent.streamFunction`.
    pub fn stream_function(&self) -> StreamFn {
        lock(&self.inner.settings).stream_function.clone()
    }

    /// `Agent.streamFunction` (public mutable field in TS).
    pub fn set_stream_function(&self, stream_fn: StreamFn) {
        lock(&self.inner.settings).stream_function = stream_fn;
    }

    /// `Agent.convertToLlm`.
    pub fn set_convert_to_llm(&self, convert_to_llm: ConvertToLlm) {
        lock(&self.inner.settings).convert_to_llm = convert_to_llm;
    }

    /// `Agent.convertToLlm` (read side of the public TS field).
    pub fn convert_to_llm(&self) -> ConvertToLlm {
        lock(&self.inner.settings).convert_to_llm.clone()
    }

    /// `Agent.transformContext` (read side of the public TS field).
    pub fn transform_context(&self) -> Option<TransformContext> {
        lock(&self.inner.settings).transform_context.clone()
    }

    /// `Agent.onPayload` (read side of the public TS field).
    pub fn on_payload(&self) -> Option<OnPayload> {
        lock(&self.inner.settings).on_payload.clone()
    }

    /// `Agent.onResponse` (read side of the public TS field).
    pub fn on_response(&self) -> Option<OnResponse> {
        lock(&self.inner.settings).on_response.clone()
    }

    /// `Agent.transformContext`.
    pub fn set_transform_context(&self, transform_context: Option<TransformContext>) {
        lock(&self.inner.settings).transform_context = transform_context;
    }

    /// `Agent.getApiKey`.
    pub fn set_get_api_key(&self, get_api_key: Option<GetApiKey>) {
        lock(&self.inner.settings).get_api_key = get_api_key;
    }

    /// `Agent.beforeToolCall`.
    pub fn set_before_tool_call(&self, before_tool_call: Option<BeforeToolCall>) {
        lock(&self.inner.settings).before_tool_call = before_tool_call;
    }

    /// `Agent.afterToolCall`.
    pub fn set_after_tool_call(&self, after_tool_call: Option<AfterToolCall>) {
        lock(&self.inner.settings).after_tool_call = after_tool_call;
    }

    /// `Agent.shouldStopAfterTurn`.
    pub fn set_should_stop_after_turn(&self, callback: Option<ShouldStopAfterTurnWithSignal>) {
        lock(&self.inner.settings).should_stop_after_turn = callback;
    }

    /// `Agent.prepareNextTurn` (getter).
    pub fn prepare_next_turn(&self) -> Option<PrepareNextTurnWithoutContext> {
        lock(&self.inner.settings).prepare_next_turn.clone()
    }

    /// `Agent.prepareNextTurnWithContext` (getter).
    pub fn prepare_next_turn_with_context(&self) -> Option<PrepareNextTurnWithContext> {
        lock(&self.inner.settings)
            .prepare_next_turn_with_context
            .clone()
    }

    /// `Agent.prepareNextTurn`.
    pub fn set_prepare_next_turn(&self, callback: Option<PrepareNextTurnWithoutContext>) {
        lock(&self.inner.settings).prepare_next_turn = callback;
    }

    /// `Agent.prepareNextTurnWithContext`.
    pub fn set_prepare_next_turn_with_context(&self, callback: Option<PrepareNextTurnWithContext>) {
        lock(&self.inner.settings).prepare_next_turn_with_context = callback;
    }

    /// `Agent.sessionId`.
    pub fn session_id(&self) -> Option<String> {
        lock(&self.inner.settings).session_id.clone()
    }

    pub fn set_session_id(&self, session_id: Option<String>) {
        lock(&self.inner.settings).session_id = session_id;
    }

    /// `Agent.thinkingBudgets`.
    pub fn thinking_budgets(&self) -> Option<ThinkingBudgets> {
        lock(&self.inner.settings).thinking_budgets.clone()
    }

    pub fn set_thinking_budgets(&self, thinking_budgets: Option<ThinkingBudgets>) {
        lock(&self.inner.settings).thinking_budgets = thinking_budgets;
    }

    /// `Agent.transport`.
    pub fn transport(&self) -> Option<Transport> {
        lock(&self.inner.settings).transport
    }

    pub fn set_transport(&self, transport: Option<Transport>) {
        lock(&self.inner.settings).transport = transport;
    }

    /// `Agent.timeoutMs`.
    pub fn timeout_ms(&self) -> Option<u64> {
        lock(&self.inner.settings).timeout_ms
    }

    pub fn set_timeout_ms(&self, timeout_ms: Option<u64>) {
        lock(&self.inner.settings).timeout_ms = timeout_ms;
    }

    /// `Agent.streamStartTimeoutMs`.
    pub fn stream_start_timeout_ms(&self) -> Option<u64> {
        lock(&self.inner.settings).stream_start_timeout_ms
    }

    pub fn set_stream_start_timeout_ms(&self, timeout_ms: Option<u64>) {
        lock(&self.inner.settings).stream_start_timeout_ms = timeout_ms;
    }

    /// `Agent.transportSilenceTimeoutMs` (senpi#4608).
    pub fn transport_silence_timeout_ms(&self) -> Option<u64> {
        lock(&self.inner.settings).transport_silence_timeout_ms
    }

    pub fn set_transport_silence_timeout_ms(&self, timeout_ms: Option<u64>) {
        lock(&self.inner.settings).transport_silence_timeout_ms = timeout_ms;
    }

    /// `Agent.streamKeepAliveTimeoutMs` (senpi#5018): how long keep-alives alone may hold a request.
    pub fn stream_keep_alive_timeout_ms(&self) -> Option<u64> {
        lock(&self.inner.settings).stream_keep_alive_timeout_ms
    }

    pub fn set_stream_keep_alive_timeout_ms(&self, timeout_ms: Option<u64>) {
        lock(&self.inner.settings).stream_keep_alive_timeout_ms = timeout_ms;
    }

    /// The provider-wait status of the active request (senpi#4608). Returns the subscription.
    pub fn on_transport_silence(
        &self,
        listener: crate::transport_silence::TransportSilenceListener,
    ) -> TransportSilenceSubscription {
        let id = self
            .inner
            .next_transport_silence_id
            .fetch_add(1, Ordering::SeqCst);
        lock(&self.inner.transport_silence_listeners).push((id, listener));
        TransportSilenceSubscription { id }
    }

    pub fn remove_transport_silence_listener(&self, subscription: &TransportSilenceSubscription) {
        lock(&self.inner.transport_silence_listeners).retain(|(id, _)| *id != subscription.id);
    }

    /// senpi `Agent.onTransportActivity` (senpi#5018): subscribed to every byte of the active provider request,
    /// keep-alives included, so a caller bounding that request's wait reads them as liveness.
    pub fn on_transport_activity(
        &self,
        listener: crate::transport_silence::TransportActivityListener,
    ) -> TransportSilenceSubscription {
        let id = self
            .inner
            .next_transport_activity_id
            .fetch_add(1, Ordering::SeqCst);
        lock(&self.inner.transport_activity_listeners).push((id, listener));
        TransportSilenceSubscription { id }
    }

    pub fn remove_transport_activity_listener(&self, subscription: &TransportSilenceSubscription) {
        lock(&self.inner.transport_activity_listeners).retain(|(id, _)| *id != subscription.id);
    }

    /// `Agent.maxRetryDelayMs`.
    pub fn max_retry_delay_ms(&self) -> Option<u64> {
        lock(&self.inner.settings).max_retry_delay_ms
    }

    pub fn set_max_retry_delay_ms(&self, max_retry_delay_ms: Option<u64>) {
        lock(&self.inner.settings).max_retry_delay_ms = max_retry_delay_ms;
    }

    /// `Agent.toolExecution`.
    pub fn tool_execution(&self) -> ToolExecutionMode {
        lock(&self.inner.settings).tool_execution
    }

    pub fn set_tool_execution(&self, tool_execution: ToolExecutionMode) {
        lock(&self.inner.settings).tool_execution = tool_execution;
    }

    /// `Agent.removedToolHints`.
    pub fn removed_tool_hints(&self) -> BTreeMap<String, String> {
        lock(&self.inner.settings).removed_tool_hints.clone()
    }

    pub fn set_removed_tool_hints(&self, hints: BTreeMap<String, String>) {
        lock(&self.inner.settings).removed_tool_hints = hints;
    }

    /// `Agent.resolveUnknownToolCall`.
    pub fn set_resolve_unknown_tool_call(&self, resolver: Option<ResolveUnknownToolCall>) {
        lock(&self.inner.settings).resolve_unknown_tool_call = resolver;
    }

    /// `Agent.abortServerSideFallback`.
    pub fn abort_server_side_fallback(&self) -> Option<bool> {
        lock(&self.inner.settings).abort_server_side_fallback
    }

    pub fn set_abort_server_side_fallback(&self, abort_server_side_fallback: Option<bool>) {
        lock(&self.inner.settings).abort_server_side_fallback = abort_server_side_fallback;
    }

    /// `Agent.cursorExecHandlers`.
    pub fn set_cursor_exec_handlers(&self, handlers: Option<CursorExecHandlersConfig>) {
        lock(&self.inner.settings).cursor_exec_handlers = handlers;
    }

    /// `onPayload`, forwarded to the stream function.
    pub fn set_on_payload(&self, on_payload: Option<OnPayload>) {
        lock(&self.inner.settings).on_payload = on_payload;
    }

    /// `onResponse`, forwarded to the stream function.
    pub fn set_on_response(&self, on_response: Option<OnResponse>) {
        lock(&self.inner.settings).on_response = on_response;
    }
}

/// `Agent.prompt(input)` accepts text (+images), a single message, or a batch.
///
/// The union mirrors the TS overloads; the variants differ in size only because a batch carries a
/// `Vec`, so the enum keeps the TS shape instead of boxing one arm.
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub enum AgentPromptInput {
    Text {
        text: String,
        images: Vec<ImageContent>,
    },
    Message(AgentMessage),
    Messages(Vec<AgentMessage>),
}

impl AgentPromptInput {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct PromptRunOptions {
    skip_initial_steering_poll: bool,
    initial_request_timeout_ms: Option<u64>,
    initial_request_stream_start_timeout_ms: Option<u64>,
}

/// Unused marker so the empty-usage helper stays part of the ported surface.
pub fn empty_failure_usage() -> Usage {
    empty_usage()
}

/// An `AgentEvent` sink that forwards into an `Agent`'s listener pipeline.
pub fn agent_event_sink(agent: Agent) -> AgentEventSink {
    Arc::new(move |event| {
        let agent = agent.clone();
        Box::pin(async move { agent.process_events(event).await })
    })
}

/// The state half of `processEvents`: what one loop event changes in the agent state.
fn reduce_event(state: &mut AgentState, event: &AgentEvent) {
    match event {
        AgentEvent::MessageStart { message, .. } | AgentEvent::MessageUpdate { message, .. } => {
            state.streaming_message = Some(message.clone());
        }
        AgentEvent::MessageEnd { message } => {
            state.streaming_message = None;
            state.push_message(message.clone());
        }
        AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
            state.pending_tool_calls.insert(tool_call_id.clone());
        }
        AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
            state.pending_tool_calls.remove(tool_call_id);
        }
        AgentEvent::TurnEnd { message, .. } => {
            if let Some(assistant) = message.as_assistant()
                && let Some(error_message) = assistant.error_message.clone()
                && !error_message.is_empty()
            {
                state.error_message = Some(error_message);
                state.provider_diagnostic = assistant
                    .provider_diagnostic
                    .as_ref()
                    .and_then(maho_ai::types::sanitize_provider_diagnostic);
            }
        }
        AgentEvent::AgentEnd { .. } => {
            state.streaming_message = None;
        }
        _ => {}
    }
}

/// The sink a run's loop writes into: its events are dropped once the run is no longer the active one.
fn run_event_sink(agent: Agent, run_signal: Option<AbortSignal>) -> AgentEventSink {
    Arc::new(move |event| {
        let agent = agent.clone();
        let run_signal = run_signal.clone();
        Box::pin(async move {
            agent
                .emit_run_event(
                    maho_ai::utils::assistant_capture::Captured::bare(event),
                    run_signal.as_ref(),
                )
                .await;
        })
    })
}

#[allow(dead_code)]
fn unused_marker(
    _: &AtomicU64,
    _: &AfterToolCallContext,
    _: &AfterToolCallResult,
    _: &BeforeToolCallContext,
    _: &BeforeToolCallResult,
) {
}

/// The TS `event.type` discriminant for an agent lifecycle event.
pub fn agent_event_type_name(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::AgentStart => "agent_start",
        AgentEvent::AgentEnd { .. } => "agent_end",
        AgentEvent::TurnStart => "turn_start",
        AgentEvent::TurnEnd { .. } => "turn_end",
        AgentEvent::MessageStart { .. } => "message_start",
        AgentEvent::MessageUpdate { .. } => "message_update",
        AgentEvent::MessageEnd { .. } => "message_end",
        AgentEvent::ToolExecutionStart { .. } => "tool_execution_start",
        AgentEvent::ToolExecutionUpdate { .. } => "tool_execution_update",
        AgentEvent::ToolExecutionEnd { .. } => "tool_execution_end",
    }
}

#[cfg(test)]
mod queue_ownership_tests {
    use super::*;

    fn options() -> AgentOptions {
        AgentOptions {
            stream_fn: Some(Arc::new(|_, _, _| {
                panic!("queue ownership tests must not request a provider stream")
            })),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn provider_diagnostic_follows_error_projection_and_reset_lifecycle() {
        // Given: a terminal provider failure with structured quota evidence.
        let agent = Agent::new(options());
        let diagnostic = maho_ai::types::ProviderDiagnostic {
            resets_at: None,
            account_pool: None,
            category: maho_ai::types::ProviderDiagnosticCategory::Quota,
            http_status: Some(429),
            code: Some("insufficient_quota".into()),
            evidence: maho_ai::types::ProviderDiagnosticEvidence::StructuredCode,
        };
        let message = crate::assistant_terminal_state::create_terminal_failure_assistant_message(
            &default_model(),
            maho_ai::types::StopReason::Error,
            &crate::assistant_terminal_state::AgentStreamError::ProviderFailure {
                message: "failure".into(),
                diagnostic: diagnostic.clone(),
            },
            None,
        );
        // When: the terminal event is projected into public state.
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            agent.process_events(AgentEvent::TurnEnd {
                message: maho_ai::types::Message::Assistant(std::sync::Arc::new(message)).into(),
                tool_results: Vec::new(),
            }),
        )
        .await
        .expect("bounded event projection");
        // Then: the structured cause is public and reset removes it with the error.
        assert_eq!(agent.state().provider_diagnostic, Some(diagnostic));
        agent.reset();
        assert!(agent.state().provider_diagnostic.is_none());
        assert!(agent.state().error_message.is_none());
    }

    #[test]
    fn with_tools_and_with_state_read_the_same_values_as_state() {
        let agent = Agent::new(options());
        let tool = AgentTool {
            label: "Probe".to_owned(),
            prepare_arguments: None,
            execute: Arc::new(|_id, _args, _signal, _on_update| {
                Box::pin(async { crate::types::AgentToolResult::text("ok") })
            }),
            replay: None,
            execution_mode: None,
            tool: maho_ai::types::Tool {
                name: "probe".to_owned(),
                description: "probe tool".to_owned(),
                parameters: serde_json::json!({"type": "object"}),
                output_schema: None,
                freeform: None,
                constrained_sampling: None,
            },
        };
        agent.set_tools(vec![tool]);
        agent.set_system_prompt("system");
        agent.set_messages(agent.normalize_prompt_input(AgentPromptInput::text("hello")));
        let snapshot = agent.state();
        let names = agent.with_tools(|tools| {
            tools
                .iter()
                .map(|tool| {
                    (
                        tool.name().to_owned(),
                        tool.label.clone(),
                        tool.tool.clone(),
                    )
                })
                .collect::<Vec<_>>()
        });
        let expected = snapshot
            .tools()
            .iter()
            .map(|tool| {
                (
                    tool.name().to_owned(),
                    tool.label.clone(),
                    tool.tool.clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(names, expected);
        assert_eq!(names.len(), 1);
        let (system_prompt, model_id, message_count) = agent.with_state(|state| {
            (
                state.system_prompt.clone(),
                state.model.id.clone(),
                state.messages().len(),
            )
        });
        assert_eq!(system_prompt, snapshot.system_prompt);
        assert_eq!(model_id, snapshot.model.id);
        assert_eq!(message_count, 1);
        assert_eq!(message_count, snapshot.messages().len());
    }

    struct RejectConsumption;

    impl QueuedInputPort for RejectConsumption {
        fn claim(
            &self,
            _: PendingQueue,
            drain: QueuedDrain,
        ) -> maho_ai::types::BoxFuture<'static, Vec<AgentMessage>> {
            Box::pin(async move { drain() })
        }

        fn release(
            &self,
            _: PendingQueue,
            _: Vec<AgentMessage>,
            give_back: QueuedGiveBack,
        ) -> maho_ai::types::BoxFuture<'static, ()> {
            Box::pin(async move {
                (give_back.restore)();
            })
        }

        fn commit_consumption(
            &self,
            _: PendingQueue,
            _: Vec<AgentMessage>,
        ) -> maho_ai::types::BoxFuture<'static, Result<(), String>> {
            Box::pin(async { Err("not durable".into()) })
        }
    }

    #[tokio::test]
    async fn queue_first_continuation_restores_rejected_consumption() {
        // Given: a queue owner that refuses durable consumption.
        let agent = Agent::new(AgentOptions {
            queued_input_port: Some(Arc::new(RejectConsumption)),
            ..options()
        });
        let message = agent
            .normalize_prompt_input(AgentPromptInput::text("queued"))
            .remove(0);
        agent.steer(message);
        // When: continuation tries to admit that queue as its initial prompt.
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            agent.continue_with_queued_messages(AgentContinuationOptions::default()),
        )
        .await
        .expect("bounded continuation")
        .expect("continuation admitted");
        // Then: input is restored, never emitted, and the run settles.
        assert!(agent.has_queued_messages());
        assert!(
            !agent
                .state()
                .messages()
                .iter()
                .any(|message| message.role() == "user")
        );
        assert!(!agent.is_streaming());
    }

    #[test]
    fn append_messages_extends_the_transcript_in_place_like_set_messages_of_the_extended_copy() {
        let agent = Agent::new(options());
        let held = agent.normalize_prompt_input(AgentPromptInput::text("held"));
        let added = agent.normalize_prompt_input(AgentPromptInput::text("added"));

        agent.set_messages(held.clone());
        agent.append_messages(added.clone());

        let mut expected = held;
        expected.extend(added);
        let reference = Agent::new(options());
        reference.set_messages(expected.clone());
        assert_eq!(agent.state().messages(), expected.as_slice());
        assert_eq!(agent.state().messages(), reference.state().messages());
    }

    #[test]
    fn clear_after_claim_prevents_give_back() {
        // Given: a give-back token from the current queue generation.
        let agent = Agent::new(options());
        let messages = agent.normalize_prompt_input(AgentPromptInput::text("claimed"));
        let generation = lock(&agent.inner.steering_queue).clear_generation();
        let give_back = agent.give_back(PendingQueue::Steering, messages, generation);
        // When: the owner clears the queue after the claim.
        agent.clear_steering_queue();
        // Then: both admission checks reject restoration.
        assert!(!(give_back.restorable)());
        assert!(!(give_back.restore)());
        assert!(!agent.has_queued_messages());
    }

    #[test]
    fn a_transcript_commit_is_refused_once_the_transcript_moved() {
        let agent = Agent::new(options());
        let first = agent.normalize_prompt_input(AgentPromptInput::text("first"));
        let derived = agent.normalize_prompt_input(AgentPromptInput::text("derived"));
        let revision = agent.with_messages_at_revision(|_, revision| revision);
        // Any assignment between the read and the commit invalidates the read revision.
        agent.set_messages(first.clone());
        assert!(!agent.set_messages_if_unchanged(revision, derived.clone(), |_| true));
        assert_eq!(agent.state().messages(), first.as_slice());
        // A commit the caller declines under the lock leaves the transcript alone.
        let revision = agent.with_messages_at_revision(|_, revision| revision);
        assert!(!agent.set_messages_if_unchanged(revision, derived.clone(), |_| false));
        assert_eq!(agent.state().messages(), first.as_slice());
        // A commit against the current revision lands.
        assert!(agent.set_messages_if_unchanged(revision, derived.clone(), |_| true));
        assert_eq!(agent.state().messages(), derived.as_slice());
        // An append between the read and the commit invalidates the read revision too.
        let revision = agent.with_messages_at_revision(|_, revision| revision);
        agent.append_messages(first.clone());
        let mut appended = derived.clone();
        appended.extend(first);
        assert_ne!(agent.with_messages_at_revision(|_, now| now), revision);
        assert!(!agent.set_messages_if_unchanged(revision, derived, |_| true));
        assert_eq!(agent.state().messages(), appended.as_slice());
    }
}
