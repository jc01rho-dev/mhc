//! Rust mirror of senpi core/extensions/types.ts at fe8c564b.
//! Session, resource, registry and theme ports live here to keep the dependency graph acyclic.
use crate::offload::{
    AccountLimits, ChildModuleRegistration, InputOrigin, OffloadOptions, RegisteredChildModule,
    SubscriptionLimitsListener, UploadRedaction, validate_child_module_registration,
};
pub use maho_agent::harness::messages::CustomMessageContent;
pub use maho_agent::types::{AgentEvent, AgentMessage, CustomAgentMessage};
pub use maho_agent::types::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
pub use maho_ai::types::{AssistantMessage, ContentBlock, Message, UserContent, UserMessage};
pub use maho_ai::{
    model::Model,
    types::{ImageContent, JsonValue, ModelThinkingLevel, ThinkingLevel, Usage},
};
pub use maho_tools::definition::{
    AbortSignal, ToolCall, ToolContent, ToolDispatchIdentity, ToolDispatchIdentityResolver,
    ToolDispatchOwner, ToolError, ToolExecutionMode, ToolExposure, ToolPermissionParser,
    ToolPermissionRequest, ToolResult, ToolSessionManager,
};
pub use maho_tools::filesystem_policy::FilesystemOperation;
pub use maho_tools::tool_definition_wrapper::wrap_tool_definition;
pub use maho_tools::{
    FilesystemPolicy, FilesystemPolicyChecker, FilesystemPolicyDecision, FilesystemPolicyRequest,
    KernelPrelude, ToolContext, ToolDefinition, WalkEntryCheck, WalkPruneCheck,
};
pub use maho_tools::{
    bash::BashToolInput, edit::EditToolInput, find::FindToolInput, grep::index::GrepToolInput,
    ls::LsToolInput, read::ReadToolInput, write::WriteToolInput,
};
pub use maho_tui::autocomplete::AutocompleteItem;
pub use maho_tui::program_status::{ProgramStatus, ProgramStatusKind, ProgramStatusState};
pub use maho_tui::tui::Component;
use std::{
    collections::BTreeMap,
    fmt,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
};

pub fn define_tool(tool: ToolDefinition) -> ToolDefinition {
    tool
}
pub fn is_tool_call_event_type(name: &str, event: &ToolCallEvent) -> bool {
    event.tool_name == name
}
pub fn is_bash_tool_result(event: &ToolResultEvent) -> bool {
    event.tool_name == "bash"
}
pub fn is_power_shell_tool_result(event: &ToolResultEvent) -> bool {
    event.tool_name == "powershell"
}
pub fn is_read_tool_result(event: &ToolResultEvent) -> bool {
    event.tool_name == "read"
}
pub fn is_edit_tool_result(event: &ToolResultEvent) -> bool {
    event.tool_name == "edit"
}
pub fn is_write_tool_result(event: &ToolResultEvent) -> bool {
    event.tool_name == "write"
}
pub fn is_grep_tool_result(event: &ToolResultEvent) -> bool {
    event.tool_name == "grep"
}
pub fn is_find_tool_result(event: &ToolResultEvent) -> bool {
    event.tool_name == "find"
}
pub fn is_ls_tool_result(event: &ToolResultEvent) -> bool {
    event.tool_name == "ls"
}

pub type ExtensionFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, ExtensionFailure>> + Send + 'a>>;
pub type UiFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EvalHandleKind {
    Agent,
    Completion,
    Workpool,
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EvalHandleRef {
    pub kind: EvalHandleKind,
    pub id: String,
    pub run_epoch: i64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvalHandlePhase {
    Pending,
    Succeeded,
    Failed,
    Cancelled,
    Lost,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvalHandleSnapshot {
    pub reference: EvalHandleRef,
    pub phase: EvalHandlePhase,
    pub host_status: String,
    pub revision: i64,
}
#[derive(Clone, Debug, PartialEq)]
pub enum EvalHandleOutcome {
    Fulfilled {
        reference: EvalHandleRef,
        value: JsonValue,
    },
    Rejected {
        reference: EvalHandleRef,
        error: EvalHandleError,
    },
}
#[derive(Clone, Debug, PartialEq)]
pub struct EvalHandleError {
    pub code: String,
    pub message: String,
    pub details: Option<JsonValue>,
}
#[derive(Clone, Debug)]
pub struct EvalHandleCallContext {
    pub owner_session_id: String,
    pub signal: Option<maho_ai::utils::abort::AbortSignal>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvalHandleOutputRequest {
    pub tail: bool,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvalHandleOutputSnapshot {
    pub reference: EvalHandleRef,
    pub text: String,
    pub offset: usize,
    pub total: usize,
    pub truncated: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvalHandleCancelReceipt {
    pub reference: EvalHandleRef,
    pub cancelled: bool,
    pub phase: EvalHandlePhase,
}
pub trait EvalHandleUpdateStream: Send {
    fn poll_next(
        self: Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<EvalHandleSnapshot>>;
}
pub struct EvalHandleWatch {
    pub initial: Vec<EvalHandleSnapshot>,
    pub updates: Pin<Box<dyn EvalHandleUpdateStream>>,
    pub close: Arc<dyn Fn() + Send + Sync>,
}
pub trait EvalHandleHost: Send + Sync {
    fn watch<'a>(
        &'a self,
        references: Vec<EvalHandleRef>,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleWatch>;
    fn result<'a>(
        &'a self,
        reference: EvalHandleRef,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleOutcome>;
    fn send<'a>(
        &'a self,
        reference: EvalHandleRef,
        message: String,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleSnapshot>;
    fn cancel<'a>(
        &'a self,
        reference: EvalHandleRef,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleCancelReceipt>;
    fn output<'a>(
        &'a self,
        reference: EvalHandleRef,
        request: EvalHandleOutputRequest,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleOutputSnapshot>;
}
pub type SharedEvalHandleHost = Arc<dyn EvalHandleHost>;
pub type ToolHookStatusUpdater = Arc<dyn Fn(&str) + Send + Sync>;
pub type ExtensionToolExecutor = Arc<
    dyn for<'a> Fn(
            &'a str,
            JsonValue,
            Option<maho_ai::utils::abort::AbortSignal>,
            Option<maho_agent::types::AgentToolUpdateCallback>,
            &'a ExtensionContext,
        ) -> ExtensionFuture<'a, AgentToolResult>
        + Send
        + Sync,
>;
#[derive(Clone, Debug, PartialEq)]
pub struct TypedAgentToolResult<TDetails> {
    pub content: Vec<ContentBlock>,
    pub details: TDetails,
    pub usage: Option<Usage>,
    pub nested_calls: Option<maho_ai::types::NestedToolCalls>,
    pub added_tool_names: Option<Vec<String>>,
    pub terminate: Option<bool>,
    pub is_error: Option<bool>,
}
impl<TDetails: serde::Serialize> TypedAgentToolResult<TDetails> {
    pub fn into_agent_result(self) -> Result<AgentToolResult, ExtensionFailure> {
        Ok(AgentToolResult {
            content: self.content,
            details: serde_json::to_value(self.details)
                .map_err(|error| ExtensionFailure::new(error.to_string()))?,
            structured_content: None,
            usage: self.usage,
            nested_calls: self.nested_calls,
            added_tool_names: self.added_tool_names,
            terminate: self.terminate,
            is_error: self.is_error,
        })
    }
}
impl<TDetails: serde::de::DeserializeOwned> TypedAgentToolResult<TDetails> {
    pub fn from_agent_result(result: &AgentToolResult) -> Result<Self, ExtensionFailure> {
        Ok(Self {
            content: result.content.clone(),
            details: serde_json::from_value(result.details.clone())
                .map_err(|error| ExtensionFailure::new(error.to_string()))?,
            usage: result.usage,
            nested_calls: result.nested_calls.clone(),
            added_tool_names: result.added_tool_names.clone(),
            terminate: result.terminate,
            is_error: result.is_error,
        })
    }
}
pub type TypedToolUpdateCallback<TDetails> =
    Arc<dyn Fn(TypedAgentToolResult<TDetails>) -> Result<(), ExtensionFailure> + Send + Sync>;
pub type TypedExtensionToolExecutor<TArgs, TDetails> = Arc<
    dyn for<'a> Fn(
            &'a str,
            TArgs,
            Option<maho_ai::utils::abort::AbortSignal>,
            Option<TypedToolUpdateCallback<TDetails>>,
            &'a ExtensionContext,
        ) -> ExtensionFuture<'a, TypedAgentToolResult<TDetails>>
        + Send
        + Sync,
>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolRenderResultOptions {
    pub expanded: bool,
    pub is_partial: bool,
}
pub struct ToolRenderContext<TState, TArgs> {
    pub args: TArgs,
    pub tool_call_id: String,
    pub invalidate: std::rc::Rc<dyn Fn()>,
    pub last_component: Option<Box<dyn Component>>,
    pub state: TState,
    pub cwd: PathBuf,
    pub execution_started: bool,
    pub args_complete: bool,
    pub is_partial: bool,
    pub expanded: bool,
    pub show_images: bool,
    pub image_protocol: Option<maho_tui::image_stub::ImageProtocol>,
    pub is_error: bool,
    pub has_result: Option<bool>,
    pub spinner_frame: Option<usize>,
}
pub type ToolCallRenderer<TState, TArgs> = Arc<
    dyn Fn(&TArgs, &Theme, &mut ToolRenderContext<TState, TArgs>) -> Box<dyn Component>
        + Send
        + Sync,
>;
pub type ToolResultRenderer<TState, TArgs> = Arc<
    dyn Fn(
            &AgentToolResult,
            ToolRenderResultOptions,
            &Theme,
            &mut ToolRenderContext<TState, TArgs>,
        ) -> Box<dyn Component>
        + Send
        + Sync,
>;
pub type TypedToolResultRenderer<TState, TArgs, TDetails> = Arc<
    dyn Fn(
            &TypedAgentToolResult<TDetails>,
            ToolRenderResultOptions,
            &Theme,
            &mut ToolRenderContext<TState, TArgs>,
        ) -> Box<dyn Component>
        + Send
        + Sync,
>;
pub fn typed_tool_result_renderer<
    TState: 'static,
    TArgs: 'static,
    TDetails: serde::de::DeserializeOwned + 'static,
>(
    renderer: TypedToolResultRenderer<TState, TArgs, TDetails>,
) -> ToolResultRenderer<TState, TArgs> {
    Arc::new(move |result, options, theme, context| {
        match TypedAgentToolResult::from_agent_result(result) {
            Ok(result) => renderer(&result, options, theme, context),
            Err(error) => std::panic::panic_any(error),
        }
    })
}
pub struct ToolRenderers<TState, TArgs> {
    pub render_call: Option<ToolCallRenderer<TState, TArgs>>,
    pub render_result: Option<ToolResultRenderer<TState, TArgs>>,
}
pub struct ToolRendererSession<TState, TArgs> {
    pub renderers: Arc<ToolRenderers<TState, TArgs>>,
    pub context: ToolRenderContext<TState, TArgs>,
}
pub struct ToolRendererSlots<TState, TArgs> {
    pub session: ToolRendererSession<TState, TArgs>,
    call_component: Option<Box<dyn Component>>,
    result_component: Option<Box<dyn Component>>,
}
impl<TState, TArgs> ToolRendererSession<TState, TArgs> {
    pub fn into_slots(mut self) -> ToolRendererSlots<TState, TArgs> {
        let call_component = self.context.last_component.take();
        ToolRendererSlots {
            session: self,
            call_component,
            result_component: None,
        }
    }
}
impl<TState, TArgs: Clone> ToolRendererSlots<TState, TArgs> {
    pub fn render_call(&mut self, theme: &Theme, width: usize) -> Option<Vec<String>> {
        self.session.context.last_component = self.call_component.take();
        let lines = self.session.render_call(theme, width);
        self.call_component = self.session.context.last_component.take();
        lines
    }
    pub fn render_result(
        &mut self,
        result: &AgentToolResult,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<String>> {
        self.session.context.last_component = self.result_component.take();
        let lines = self.session.render_result(result, theme, width);
        self.result_component = self.session.context.last_component.take();
        lines
    }
}
impl<TState, TArgs: Clone> ToolRendererSession<TState, TArgs> {
    pub fn render_call(&mut self, theme: &Theme, width: usize) -> Option<Vec<String>> {
        let renderer = self.renderers.render_call.as_ref()?;
        let args = self.context.args.clone();
        let mut component = renderer(&args, theme, &mut self.context);
        let lines = component.render(width);
        self.context.last_component = Some(component);
        Some(lines)
    }
    pub fn render_result(
        &mut self,
        result: &AgentToolResult,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<String>> {
        let renderer = self.renderers.render_result.as_ref()?;
        let options = ToolRenderResultOptions {
            expanded: self.context.expanded,
            is_partial: self.context.is_partial,
        };
        let mut component = renderer(result, options, theme, &mut self.context);
        let lines = component.render(width);
        self.context.last_component = Some(component);
        Some(lines)
    }
}

/// Object-safe, `Send+Sync` view over a registered typed renderer set. The generic parameters are
/// erased at registration time so a host can render any card by tool name with JSON args and no
/// type parameters.
pub trait ErasedToolRenderers: Send + Sync {
    /// senpi `renderCall`/`renderResult` are optional; a host draws its fallback for a missing half.
    fn has_call_renderer(&self) -> bool {
        true
    }
    fn has_result_renderer(&self) -> bool {
        true
    }
    fn render_call(&self, args: &JsonValue, theme: &Theme, width: usize) -> Option<Vec<String>>;
    fn render_result(
        &self,
        args: &JsonValue,
        result: &AgentToolResult,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<String>>;
    /// senpi export `renderResult` with explicit `{ expanded, isPartial }` options and the
    /// context's `isError`; implementors without context state render as `render_result`.
    fn render_result_with(
        &self,
        args: &JsonValue,
        result: &AgentToolResult,
        options: ToolRenderResultOptions,
        is_error: bool,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<String>> {
        let _ = (options, is_error);
        self.render_result(args, result, theme, width)
    }
}
struct TypedErasedToolRenderers<TState, TArgs> {
    renderers: Arc<ToolRenderers<TState, TArgs>>,
    state: Mutex<Option<TState>>,
    cwd: PathBuf,
}
fn erased_render_context<TState, TArgs>(
    args: TArgs,
    state: TState,
    cwd: PathBuf,
) -> ToolRenderContext<TState, TArgs> {
    ToolRenderContext {
        args,
        tool_call_id: String::new(),
        invalidate: std::rc::Rc::new(|| {}),
        last_component: None,
        state,
        cwd,
        execution_started: false,
        args_complete: true,
        is_partial: false,
        expanded: false,
        show_images: false,
        image_protocol: None,
        is_error: false,
        has_result: None,
        spinner_frame: None,
    }
}
impl<TState, TArgs> ErasedToolRenderers for TypedErasedToolRenderers<TState, TArgs>
where
    TState: Default + Send + 'static,
    TArgs: Clone + serde::de::DeserializeOwned + Send + 'static,
{
    fn has_call_renderer(&self) -> bool {
        self.renderers.render_call.is_some()
    }
    fn has_result_renderer(&self) -> bool {
        self.renderers.render_result.is_some()
    }
    fn render_call(&self, args: &JsonValue, theme: &Theme, width: usize) -> Option<Vec<String>> {
        let renderer = self.renderers.render_call.as_ref()?;
        let typed: TArgs = serde_json::from_value(args.clone()).ok()?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut context = erased_render_context(
            typed.clone(),
            state.take().unwrap_or_default(),
            self.cwd.clone(),
        );
        let mut component = renderer(&typed, theme, &mut context);
        let lines = component.render(width);
        *state = Some(context.state);
        Some(lines)
    }
    fn render_result(
        &self,
        args: &JsonValue,
        result: &AgentToolResult,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<String>> {
        self.render_result_with(
            args,
            result,
            ToolRenderResultOptions::default(),
            false,
            theme,
            width,
        )
    }
    fn render_result_with(
        &self,
        args: &JsonValue,
        result: &AgentToolResult,
        options: ToolRenderResultOptions,
        is_error: bool,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<String>> {
        let renderer = self.renderers.render_result.as_ref()?;
        let typed: TArgs = serde_json::from_value(args.clone()).ok()?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut context = erased_render_context(
            typed.clone(),
            state.take().unwrap_or_default(),
            self.cwd.clone(),
        );
        context.expanded = options.expanded;
        context.is_partial = options.is_partial;
        context.is_error = is_error;
        let mut component = renderer(result, options, theme, &mut context);
        let lines = component.render(width);
        *state = Some(context.state);
        Some(lines)
    }
}
/// Erases the generic parameters of a typed renderer set into a `Send+Sync` handle.
pub fn erase_tool_renderers<TState, TArgs>(
    renderers: Arc<ToolRenderers<TState, TArgs>>,
    cwd: PathBuf,
) -> Arc<dyn ErasedToolRenderers>
where
    TState: Default + Send + 'static,
    TArgs: Clone + serde::de::DeserializeOwned + Send + 'static,
{
    Arc::new(TypedErasedToolRenderers {
        renderers,
        state: Mutex::new(None),
        cwd,
    })
}

pub type LazyToolActivator = Arc<dyn Fn(&str) -> bool + Send + Sync>;
/// Consumes the tool-search service's pending native-injection failure (`takeNativeInjectionFailure`).
pub type NativeToolSearchInjectionFailureSource = Arc<dyn Fn() -> Option<String> + Send + Sync>;
pub type ShortcutHandler =
    Arc<dyn for<'a> Fn(&'a ExtensionContext) -> ExtensionFuture<'a, ()> + Send + Sync>;
#[derive(Clone)]
pub struct ExtensionShortcut {
    pub shortcut: String,
    pub description: Option<String>,
    pub handler: ShortcutHandler,
    pub extension_path: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkdownMessageType {
    User,
    Assistant,
    AssistantThinking,
}
#[derive(Clone, Debug)]
pub struct MarkdownTransformContext {
    pub message_type: MarkdownMessageType,
    pub is_streaming: bool,
    pub available_width: usize,
}
pub type MarkdownTransformer = Arc<dyn Fn(&str, &MarkdownTransformContext) -> String + Send + Sync>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactReadKind {
    Docs,
    Resource,
    Skill,
    Memory,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactReadClassification {
    pub kind: CompactReadKind,
    pub label: String,
    pub headline: Option<String>,
}
pub type ReadClassifier =
    Arc<dyn Fn(&Path, &Path) -> Option<CompactReadClassification> + Send + Sync>;
pub type ExtensionRpcRequestHandler =
    Arc<dyn Fn(JsonValue) -> ExtensionFuture<'static, JsonValue> + Send + Sync>;
/// How far an observable read's answer reaches (senpi#7107 `ExtensionRpcObserveScope`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionRpcObserveScope {
    /// The answer is the same from every session of this host, so a read that names no session may ask it.
    Device,
    /// The answer depends on the session that gives it, so the read must name that session.
    Session,
}
impl ExtensionRpcObserveScope {
    /// The wire word (`"device"` / `"session"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Session => "session",
        }
    }
}
/// The two codes an observable read refuses with (senpi `ObservableReadRefusal`).
pub const OBSERVABLE_UNKNOWN_REQUEST: &str = "unknown_observable_request";
pub const OBSERVABLE_AMBIGUOUS_REQUEST: &str = "ambiguous_observable_request";
/// What `read_extension_state` answers when no loaded session with a bound extension runner can give the read; the
/// host never loads or reopens a session for it (senpi `extension_runtime_unavailable`).
pub const EXTENSION_RUNTIME_UNAVAILABLE: &str = "extension_runtime_unavailable";
/// The typed refusal of `read_extension_state`: a handler that was not registered as observable is refused
/// exactly like an unknown name, so the read cannot be used to find the handlers only `extension_request`
/// reaches (senpi#7107). `ambiguous` is a `session`-scoped handler asked without a named session.
pub fn observable_read_refusal(name: &str, ambiguous: bool) -> ExtensionFailure {
    let (code, message) = if ambiguous {
        (
            OBSERVABLE_AMBIGUOUS_REQUEST,
            format!("{name} answers for one session; name the session to read it"),
        )
    } else {
        (
            OBSERVABLE_UNKNOWN_REQUEST,
            format!("No extension answers {name} as an observable read"),
        )
    };
    let mut failure = ExtensionFailure::new(message);
    failure.code = Some(code.into());
    failure
}
pub type ProviderStream = Arc<
    dyn Fn(
            &Model,
            &maho_ai::types::Context,
            Option<maho_ai::types::SimpleStreamOptions>,
        ) -> maho_ai::types::AssistantMessageEventStream
        + Send
        + Sync,
>;
pub type ProviderRefresh = Arc<
    dyn Fn(
            maho_ai::models::RefreshModelsContext,
        ) -> ExtensionFuture<'static, Vec<ProviderModelConfig>>
        + Send
        + Sync,
>;
#[derive(Clone, Debug)]
pub struct ProviderModelConfig {
    pub model_type: Option<maho_ai::types::ModelType>,
    pub output: Option<Vec<maho_ai::types::ImagesOutputModality>>,
    pub image_cost: Option<maho_ai::types::ImagesModelCost>,
    pub input_limits: Option<maho_ai::types::ModelInputLimits>,
    pub prompt_cache: Option<maho_ai::types::ModelPromptCache>,
    pub supports_assistant_prefill: Option<bool>,
    pub default_thinking_level: Option<maho_ai::types::ModelThinkingLevel>,
    pub id: String,
    pub name: String,
    pub release_date: Option<String>,
    pub upstream_model_id: Option<String>,
    pub api: Option<String>,
    pub base_url: Option<String>,
    pub reasoning: bool,
    pub recover_text_tool_calls: Option<bool>,
    pub thinking_level_map: Option<maho_ai::types::ThinkingLevelMap>,
    pub input: Vec<maho_ai::types::InputModality>,
    pub cost: maho_ai::types::ModelCost,
    pub context_window: u64,
    pub max_tokens: u64,
    pub headers: Option<BTreeMap<String, String>>,
    pub extra_body: Option<JsonValue>,
    pub compat: Option<maho_ai::model::ModelCompat>,
}
#[derive(Clone, Default)]
pub struct ProviderConfig {
    pub owns_account_selection: bool,
    pub local_only: bool,
    pub ambient_auth: Option<Arc<dyn maho_ai::auth::types::ApiKeyAuth>>,
    pub images: BTreeMap<String, Arc<dyn maho_ai::types::ProviderImages>>,
    pub classifiers: BTreeMap<String, Arc<dyn maho_ai::types::ProviderClassifier>>,
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api: Option<String>,
    pub stream_simple: Option<ProviderStream>,
    pub headers: Option<BTreeMap<String, String>>,
    pub extra_body: Option<JsonValue>,
    pub auth_header: Option<bool>,
    pub models: Option<Vec<ProviderModelConfig>>,
    pub refresh_models: Option<ProviderRefresh>,
    pub oauth: Option<Arc<dyn maho_ai::auth::types::OAuthAuth>>,
    pub fallback_eligible: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}
#[derive(Clone, Debug, Default)]
pub struct ProviderModelOptions {
    pub service_tier: Option<maho_ai::types::ServiceTierPreference>,
    pub prompt_preset: Option<String>,
    pub sampling_params: Option<BTreeMap<String, JsonValue>>,
    pub cache_retention: Option<maho_ai::types::CacheRetention>,
}
/// Complete provider options without changing existing config struct literals.
#[derive(Clone, Default)]
pub struct ProviderConfigOptions {
    pub config: ProviderConfig,
    pub model_options: BTreeMap<String, ProviderModelOptions>,
    pub retry_policy: Option<maho_ai::utils::retry_profile::types::RetryPolicyProfile>,
}
pub trait ExtensionOAuthConfig: Send + Sync {
    fn name(&self) -> &str;
    fn is_subscription(&self) -> bool {
        false
    }
    fn uses_callback_server(&self) -> Option<bool> {
        None
    }
    fn login<'a>(
        &'a self,
        callbacks: &'a dyn maho_ai::oauth::OAuthLoginCallbacks,
    ) -> ExtensionFuture<'a, maho_ai::oauth::OAuthCredentials>;
    fn refresh_token<'a>(
        &'a self,
        credentials: &'a maho_ai::oauth::OAuthCredentials,
        signal: &'a maho_ai::utils::abort::AbortSignal,
    ) -> ExtensionFuture<'a, maho_ai::oauth::OAuthCredentials>;
    fn get_api_key(&self, credentials: &maho_ai::oauth::OAuthCredentials) -> String;
    fn modify_models(
        &self,
        models: Vec<Model>,
        _: &maho_ai::oauth::OAuthCredentials,
    ) -> Vec<Model> {
        models
    }
    /// Whether `resolve_ambient` is implemented (senpi optional `resolveAmbient`).
    fn has_resolve_ambient(&self) -> bool {
        false
    }
    /// senpi `resolveAmbient`: request auth for credentials that live outside auth.json (an env
    /// token, a CLI login); never consulted once a credential is stored.
    fn resolve_ambient<'a>(
        &'a self,
        _ctx: &'a dyn maho_ai::auth::types::AuthContext,
        _signal: &'a maho_ai::utils::abort::AbortSignal,
    ) -> ExtensionFuture<'a, Option<maho_ai::auth::types::AuthResult>> {
        Box::pin(async { Ok(None) })
    }
}
#[derive(Clone)]
pub enum ProviderRegistration {
    Config {
        name: String,
        config: Box<ProviderConfig>,
    },
    ConfigOptions {
        name: String,
        options: Box<ProviderConfigOptions>,
    },
    Native(Arc<dyn maho_ai::models::Provider>),
}
/// Object-only request fields for callers that want schema constraints at construction.
#[derive(Clone, Default)]
pub struct ProviderObjectConfig {
    pub config: ProviderConfig,
    pub extra_body: Option<BTreeMap<String, JsonValue>>,
    pub model_extra_bodies: BTreeMap<String, BTreeMap<String, JsonValue>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionPresetName {
    FullAccess,
    Workspace,
    ReadOnly,
    Ask,
}
pub type MemoryReporter = Arc<dyn Fn() -> BTreeMap<String, usize> + Send + Sync>;
/// A lazily read extension contribution to an on-demand memory report.
#[derive(Clone)]
pub struct NamedMemoryReporter {
    pub name: String,
    pub reporter: MemoryReporter,
}
/// Sections owned by the report, never by an extension.
/// Includes `tui`, which the upstream builder also publishes as a core section.
pub const RESERVED_MEMORY_REPORT_KEYS: &[&str] = &[
    "sessionId",
    "takenAt",
    "pid",
    "main",
    "kernels",
    "residentStore",
    "runtimeMessages",
    "sessionIndex",
    "tuiRenderCache",
    "tuiTranscript",
    "tuiCaches",
    "tui",
    "regions",
    "heapSnapshot",
    "heap",
    "reporterErrors",
];
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolNamespace {
    pub name: String,
    pub description: Option<String>,
}
pub trait ToolLoadout: Send + Sync {
    fn declared(&self) -> Vec<AgentTool>;
    fn callable(&self) -> Vec<AgentTool>;
    fn registered(&self) -> Vec<AgentTool>;
    fn get_exposure(&self, name: &str) -> Option<ToolExposure>;
    fn get_namespace(&self, name: &str) -> Option<ToolNamespace>;
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolLoadoutChanges {
    pub descriptions: BTreeMap<String, String>,
    pub hidden_declarations: Vec<String>,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolResultEventChanges {
    pub content: Option<Vec<ContentBlock>>,
    pub details: Option<JsonValue>,
    pub structured_content: Option<JsonValue>,
    pub is_error: Option<bool>,
    pub usage: Option<Usage>,
}

impl ProviderRegistration {
    pub fn name(&self) -> &str {
        match self {
            Self::Config { name, .. } | Self::ConfigOptions { name, .. } => name,
            Self::Native(provider) => provider.id(),
        }
    }
}
pub trait ExtensionProviderActions: Send + Sync {
    fn register_provider(
        &self,
        registration: ProviderRegistration,
        extension_path: &str,
    ) -> Result<(), ExtensionFailure>;
    fn unregister_provider(&self, name: &str, extension_path: &str)
    -> Result<(), ExtensionFailure>;
}
pub struct ReadClassifierSubscription {
    state: Arc<Mutex<RuntimeState>>,
    id: u64,
}
impl Drop for ReadClassifierSubscription {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read_classifiers
            .retain(|(id, _)| *id != self.id);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionFailure {
    pub message: String,
    pub stack: Option<String>,
    pub class: Option<String>,
    pub code: Option<String>,
    /// Original cancellation reason; its native payload preserves identity across clones.
    pub abort_reason: Option<Box<maho_ai::utils::abort::AbortReason>>,
    /// The user-facing contract (senpi `userFacing`): what happened and what to do, shown instead of the raw message. Boxed: most failures carry none, and this is the `Err` type of the API.
    pub user_facing: Option<Box<crate::user_facing_error::UserFacingErrorInfo>>,
}
/// `code` of the failure `CompactOptions::on_error` gets when the user cancelled the compaction.
pub const COMPACTION_USER_ABORT_CODE: &str = "compaction_user_abort";
impl ExtensionFailure {
    pub fn from_abort_reason(reason: maho_ai::utils::abort::AbortReason) -> Self {
        Self {
            message: reason.message.clone(),
            stack: None,
            class: Some(reason.name.clone()),
            code: None,
            abort_reason: Some(Box::new(reason)),
            user_facing: None,
        }
    }

    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stack: None,
            class: None,
            code: None,
            abort_reason: None,
            user_facing: None,
        }
    }
    /// senpi `errorKind` = `${error.name}/${error.code}`: keep the machine classification (for
    /// example `ModelsError`/`oauth`) so a caller never has to fingerprint the message for parity.
    pub fn classified(
        message: impl Into<String>,
        class: Option<String>,
        code: Option<String>,
    ) -> Self {
        Self {
            message: message.into(),
            stack: None,
            class,
            code,
            abort_reason: None,
            user_facing: None,
        }
    }
}
impl fmt::Display for ExtensionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ExtensionFailure {}
impl From<String> for ExtensionFailure {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}
impl From<&str> for ExtensionFailure {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EventKind {
    ProjectTrust,
    ResourcesDiscover,
    SessionStart,
    SessionInfoChanged,
    SessionParked,
    SessionResumed,
    SessionBeforeSwitch,
    SessionSwitchFailed,
    SessionBeforeFork,
    SessionBeforeReload,
    SessionBeforeCompact,
    SessionCompactRequested,
    SessionCompact,
    SessionCompactFailed,
    SessionShutdown,
    /// `session_stop` (senpi#7084): a full stop, where every owner must end its work for good.
    SessionStop,
    SessionAbort,
    SessionMoveExport,
    SessionMoveImport,
    SessionHoldChanged,
    SessionExtensionsRemoved,
    SessionBeforeTree,
    SessionTree,
    Context,
    BeforeProviderRequest,
    BeforeProviderHeaders,
    AfterProviderResponse,
    BeforeAgentStart,
    AgentStart,
    AgentEnd,
    AgentSettled,
    AutoRetryStart,
    AutoRetryEnd,
    UiPromptStart,
    UiPromptEnd,
    TurnStart,
    TurnEnd,
    MessageStart,
    MessageUpdate,
    MessageEnd,
    ToolExecutionStart,
    ToolExecutionUpdate,
    ToolExecutionEnd,
    ModelSelect,
    SystemPromptChange,
    ThinkingLevelSelect,
    ToolCall,
    ToolResult,
    UserBash,
    Input,
    InputDisposition,
    ProviderStreamEvent,
    ProviderLoginStart,
    AgentBeforeSettle,
    SessionControlWake,
    ExternalMessageAdmitted,
    ToolActivated,
    HeldWakesReleased,
}
impl EventKind {
    pub const ALL: [Self; 58] = [
        Self::ProjectTrust,
        Self::ResourcesDiscover,
        Self::SessionStart,
        Self::SessionInfoChanged,
        Self::SessionParked,
        Self::SessionResumed,
        Self::SessionBeforeSwitch,
        Self::SessionSwitchFailed,
        Self::SessionBeforeFork,
        Self::SessionBeforeReload,
        Self::SessionBeforeCompact,
        Self::SessionCompactRequested,
        Self::SessionCompact,
        Self::SessionCompactFailed,
        Self::SessionShutdown,
        Self::SessionStop,
        Self::SessionAbort,
        Self::SessionMoveExport,
        Self::SessionMoveImport,
        Self::SessionHoldChanged,
        Self::SessionExtensionsRemoved,
        Self::SessionBeforeTree,
        Self::SessionTree,
        Self::Context,
        Self::BeforeProviderRequest,
        Self::BeforeProviderHeaders,
        Self::AfterProviderResponse,
        Self::BeforeAgentStart,
        Self::AgentStart,
        Self::AgentEnd,
        Self::AgentSettled,
        Self::AutoRetryStart,
        Self::AutoRetryEnd,
        Self::UiPromptStart,
        Self::UiPromptEnd,
        Self::TurnStart,
        Self::TurnEnd,
        Self::MessageStart,
        Self::MessageUpdate,
        Self::MessageEnd,
        Self::ToolExecutionStart,
        Self::ToolExecutionUpdate,
        Self::ToolExecutionEnd,
        Self::ModelSelect,
        Self::SystemPromptChange,
        Self::ThinkingLevelSelect,
        Self::ToolCall,
        Self::ToolResult,
        Self::UserBash,
        Self::Input,
        Self::InputDisposition,
        Self::ProviderStreamEvent,
        Self::ProviderLoginStart,
        Self::AgentBeforeSettle,
        Self::SessionControlWake,
        Self::ExternalMessageAdmitted,
        Self::ToolActivated,
        Self::HeldWakesReleased,
    ];
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProjectTrust => "project_trust",
            Self::ResourcesDiscover => "resources_discover",
            Self::SessionStart => "session_start",
            Self::SessionInfoChanged => "session_info_changed",
            Self::SessionParked => "session_parked",
            Self::SessionResumed => "session_resumed",
            Self::SessionBeforeSwitch => "session_before_switch",
            Self::SessionSwitchFailed => "session_switch_failed",
            Self::SessionBeforeFork => "session_before_fork",
            Self::SessionBeforeReload => "session_before_reload",
            Self::SessionBeforeCompact => "session_before_compact",
            Self::SessionCompactRequested => "session_compact_requested",
            Self::SessionCompact => "session_compact",
            Self::SessionCompactFailed => "session_compact_failed",
            Self::SessionShutdown => "session_shutdown",
            Self::SessionStop => "session_stop",
            Self::SessionAbort => "session_abort",
            Self::SessionMoveExport => "session_move_export",
            Self::SessionMoveImport => "session_move_import",
            Self::SessionHoldChanged => "session_hold_changed",
            Self::SessionExtensionsRemoved => "session_extensions_removed",
            Self::SessionBeforeTree => "session_before_tree",
            Self::SessionTree => "session_tree",
            Self::Context => "context",
            Self::BeforeProviderRequest => "before_provider_request",
            Self::BeforeProviderHeaders => "before_provider_headers",
            Self::AfterProviderResponse => "after_provider_response",
            Self::BeforeAgentStart => "before_agent_start",
            Self::AgentStart => "agent_start",
            Self::AgentEnd => "agent_end",
            Self::AgentSettled => "agent_settled",
            Self::AutoRetryStart => "auto_retry_start",
            Self::AutoRetryEnd => "auto_retry_end",
            Self::UiPromptStart => "ui_prompt_start",
            Self::UiPromptEnd => "ui_prompt_end",
            Self::TurnStart => "turn_start",
            Self::TurnEnd => "turn_end",
            Self::MessageStart => "message_start",
            Self::MessageUpdate => "message_update",
            Self::MessageEnd => "message_end",
            Self::ToolExecutionStart => "tool_execution_start",
            Self::ToolExecutionUpdate => "tool_execution_update",
            Self::ToolExecutionEnd => "tool_execution_end",
            Self::ModelSelect => "model_select",
            Self::SystemPromptChange => "system_prompt_change",
            Self::ThinkingLevelSelect => "thinking_level_select",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::UserBash => "user_bash",
            Self::Input => "input",
            Self::InputDisposition => "input_disposition",
            Self::ProviderStreamEvent => "provider_stream_event",
            Self::ProviderLoginStart => "provider_login_start",
            Self::AgentBeforeSettle => "agent_before_settle",
            Self::SessionControlWake => "session_control_wake",
            Self::ExternalMessageAdmitted => "external_message_admitted",
            Self::ToolActivated => "tool_activated",
            Self::HeldWakesReleased => "held_wakes_released",
        }
    }
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
    pub const fn is_session_before(self) -> bool {
        matches!(
            self,
            Self::SessionBeforeSwitch
                | Self::SessionBeforeFork
                | Self::SessionBeforeReload
                | Self::SessionBeforeCompact
                | Self::SessionBeforeTree
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ExtensionMode {
    Tui,
    Rpc,
    Json,
    #[default]
    Print,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceScope {
    User,
    Project,
    #[default]
    Temporary,
    System,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceOrigin {
    Package,
    #[default]
    TopLevel,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceInfo {
    pub path: String,
    pub source: String,
    pub scope: SourceScope,
    pub origin: SourceOrigin,
    pub base_dir: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillProvenance {
    pub kind: String,
    pub selected_root: String,
    pub project_root: Option<String>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BackgroundTaskStatus {
    pub running: usize,
    pub completed: usize,
    pub total: usize,
    pub queued: usize,
    pub paused: usize,
    pub failed: usize,
}
impl BackgroundTaskStatus {
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
    pub fn is_cleared(&self) -> bool {
        self.total == 0
            || (self.running == 0 && self.queued == 0 && self.paused == 0 && self.failed == 0)
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkillAllowedSet {
    pub roots: Vec<String>,
    pub files: Vec<String>,
    pub digest: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub provenance: Option<SkillProvenance>,
    pub allowed_set: Option<SkillAllowedSet>,
    pub name: String,
    pub description: String,
    pub file_path: String,
    pub base_dir: String,
    pub source_info: SourceInfo,
    pub disable_model_invocation: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceDiscoverEntry {
    pub path: String,
    pub scope: Option<SourceScope>,
}
impl From<String> for ResourceDiscoverEntry {
    fn from(path: String) -> Self {
        Self { path, scope: None }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredResourceEntry {
    pub path: String,
    pub scope: Option<SourceScope>,
    pub extension_path: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResourcesDiscoverResult {
    pub skill_paths: Vec<ResourceDiscoverEntry>,
    pub prompt_paths: Vec<ResourceDiscoverEntry>,
    pub theme_paths: Vec<ResourceDiscoverEntry>,
    pub hook_paths: Vec<ResourceDiscoverEntry>,
    /// Names of the only skills to list, whatever their source (senpi#7777): default roots, packages, the CLI,
    /// any extension's `skill_paths`. Every list returned narrows the set (their intersection); each reload starts
    /// from none.
    pub skill_allow_list: Option<Vec<String>>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredResources {
    pub skill_paths: Vec<DiscoveredResourceEntry>,
    pub prompt_paths: Vec<DiscoveredResourceEntry>,
    pub theme_paths: Vec<DiscoveredResourceEntry>,
    pub hook_paths: Vec<DiscoveredResourceEntry>,
    /// The intersection of every `resources_discover` handler's skill allow-list; `None` lists every skill
    /// (senpi#7777).
    pub skill_allow_list: Option<Vec<String>>,
}
/// A skill allow-list after one more extension returned `next` (senpi `narrowSkillAllowList`, senpi#7777): each list
/// can only narrow the set, so the result is the intersection with what was there (`next` itself when nothing was).
pub fn narrow_skill_allow_list(current: Option<&[String]>, next: &[String]) -> Vec<String> {
    let mut narrowed = Vec::new();
    match current {
        None => {
            for name in next {
                if !narrowed.contains(name) {
                    narrowed.push(name.clone());
                }
            }
        }
        Some(current) => {
            for name in current {
                if next.contains(name) && !narrowed.contains(name) {
                    narrowed.push(name.clone());
                }
            }
        }
    }
    narrowed
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Theme {
    pub name: Option<String>,
    pub colors: BTreeMap<String, String>,
    pub backgrounds: BTreeMap<String, String>,
    pub vars: BTreeMap<String, String>,
}
impl Theme {
    /// senpi's guest `Theme.fg(color, text)`: prefix the text with the named color's exported ANSI
    /// prefix and reset the foreground after it.
    pub fn fg(&self, color: &str, text: &str) -> String {
        let prefix = self
            .colors
            .get(color)
            .map(String::as_str)
            .unwrap_or("\u{1b}[39m");
        format!("{prefix}{text}\u{1b}[39m")
    }
    /// senpi's guest `Theme.bg(color, text)`: prefix the text with the named background's exported
    /// ANSI prefix and reset the background after it.
    pub fn bg(&self, color: &str, text: &str) -> String {
        let prefix = self
            .backgrounds
            .get(color)
            .map(String::as_str)
            .unwrap_or("\u{1b}[49m");
        format!("{prefix}{text}\u{1b}[49m")
    }
    pub fn bold(&self, text: &str) -> String {
        format!("\u{1b}[1m{text}\u{1b}[22m")
    }
}
#[derive(Clone, Debug)]
pub struct ScopedModel {
    pub model: Model,
    pub thinking_level: Option<ThinkingLevel>,
    pub service_tier: Option<ServiceTier>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceTier {
    Auto,
    Flex,
    Priority,
    Ultrafast,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialAccountSource {
    Login,
    Import,
    Env,
}
impl CredentialAccountSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Import => "import",
            Self::Env => "env",
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialAccountSummary {
    pub name: String,
    pub display_name: Option<String>,
    pub source: CredentialAccountSource,
    pub blocked: bool,
    /// Why a blocked account sits out: `auth_error`, `rate_limit` or `disabled`; absent when the stored block names no
    /// reason (senpi#4327).
    pub blocked_reason: Option<&'static str>,
    /// Epoch ms when the block lifts (the re-probe time for `auth_error`); absent for `disabled`.
    pub blocked_until: Option<u64>,
    pub pinned: bool,
    /// Usage limits binding one model (family) while the account serves the rest (senpi#2555).
    pub blocked_models: Vec<CredentialAccountBlockedModel>,
    /// A slot of the other kind than the stored credential: kept, never used, cannot be pinned (senpi#3486).
    pub unused: bool,
    /// A signed-out registration kept for a later sign-in (senpi#5107): no tokens, so it cannot serve.
    pub signed_out: bool,
}

/// One live model-scoped block: the model (family) key and the epoch ms when it lifts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialAccountBlockedModel {
    pub model: String,
    pub until: i64,
}

/// Host implementations adapt their owning registry, without an ext-api -> core edge.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedRequestAuth {
    pub ambient: bool,
    pub request_time_auth: bool,
    pub auth: maho_ai::models::ProviderAuthResult,
    pub extra_body: Option<serde_json::Map<String, JsonValue>>,
    pub upstream_model_id: Option<String>,
    pub service_tier: Option<maho_ai::types::ServiceTierPreference>,
    pub env: Option<maho_ai::types::ProviderEnv>,
}

/// senpi `registry.getProviderAuthStatus(provider)`: the shared, ext-api-owned status type the
/// component reads (`.source` only). It mirrors `maho_core::provider_composer::AuthStatus`; ext-api
/// owns it so a component never needs an ext-api -> core edge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderAuthStatus {
    pub ambient: bool,
    pub configured: bool,
    pub source: Option<String>,
    pub label: Option<String>,
}

pub trait ModelRegistry: Send + Sync {
    fn get_all(&self) -> Vec<Model>;
    fn get_available(&self) -> Vec<Model>;
    fn find(&self, provider: &str, id: &str) -> Option<Model>;
    fn upstream_model_id(&self, model: &Model) -> String {
        model
            .upstream_model_id
            .clone()
            .unwrap_or_else(|| model.id.clone())
    }
    fn catalog_service_tier(&self, model: &Model) -> Option<ServiceTier> {
        model.service_tier.map(|tier| match tier {
            maho_ai::types::ServiceTierPreference::Auto => ServiceTier::Auto,
            maho_ai::types::ServiceTierPreference::Flex => ServiceTier::Flex,
            maho_ai::types::ServiceTierPreference::Priority => ServiceTier::Priority,
            maho_ai::types::ServiceTierPreference::Ultrafast => ServiceTier::Ultrafast,
        })
    }
    /// senpi `model.promptPreset`: the per-model preset from models.json `modelOverrides` or a model definition.
    fn prompt_preset(&self, _model: &Model) -> Option<String> {
        None
    }
    fn has_configured_auth(&self, model: &Model) -> bool;
    /// senpi `registry.getProviderAuthStatus(provider)`: the configured/source status. The default
    /// body reports an absent accessor; the production registry overrides it with the runtime source.
    fn get_provider_auth_status(&self, _provider: &str) -> ProviderAuthStatus {
        ProviderAuthStatus::default()
    }
    fn get_api_key_for_provider<'a>(
        &'a self,
        provider: &'a str,
    ) -> ExtensionFuture<'a, Option<String>>;
    fn get_provider_auth<'a>(
        &'a self,
        _provider: &'a str,
    ) -> ExtensionFuture<'a, Option<maho_ai::models::AuthResolution>> {
        Box::pin(async {
            Err(ExtensionFailure::new(
                "Provider auth is not supported by this model registry",
            ))
        })
    }
    /// senpi `runtime.getAuth(provider, { slotName })`: `None` is senpi's `{}` (the flat/default
    /// credential). The default delegates to the flat probe; the production registry overrides it to
    /// thread the slot, so a default body can never silently reintroduce the hidden flat fallback.
    fn get_provider_auth_for_slot<'a>(
        &'a self,
        provider: &'a str,
        _slot_name: Option<&'a str>,
    ) -> ExtensionFuture<'a, Option<maho_ai::models::AuthResolution>> {
        self.get_provider_auth(provider)
    }
    fn get_stored_credential_type(
        &self,
        _provider: &str,
    ) -> Result<Option<maho_ai::auth::types::CredentialType>, ExtensionFailure> {
        Err(ExtensionFailure::new(
            "Stored credential metadata is not supported by this model registry",
        ))
    }
    fn stream_simple(
        &self,
        _model: &Model,
        _context: &maho_ai::types::Context,
        _options: Option<maho_ai::types::SimpleStreamOptions>,
    ) -> Result<maho_ai::utils::event_stream::AssistantMessageEventStream, ExtensionFailure> {
        Err(ExtensionFailure::new(
            "Configured streaming is not supported by this model registry",
        ))
    }
    /// `streamSimple` with the `ModelsRequestTransforms` senpi passes inside the options object
    /// (senpi `ctx.modelRegistry.streamSimple`, senpi#9535): the header transform runs on the assembled
    /// request headers after auth resolution, so a header a `before_provider_headers` handler removed cannot
    /// return from the provider's own config. The production registry overrides it with the session's runtime.
    fn stream_simple_with_transforms(
        &self,
        model: &Model,
        context: &maho_ai::types::Context,
        options: Option<maho_ai::types::SimpleStreamOptions>,
        _transforms: maho_ai::models::ModelsRequestTransforms,
    ) -> Result<maho_ai::utils::event_stream::AssistantMessageEventStream, ExtensionFailure> {
        self.stream_simple(model, context, options)
    }
    /// senpi `modelRegistry.modelRuntime.stream`: dispatch through the runtime so providers
    /// registered by extensions resolve. The default is the builtin api-registry stream, matching
    /// senpi's behavior for a context constructed without a registry runtime.
    fn stream(
        &self,
        model: &Model,
        context: &maho_ai::types::Context,
        options: Option<maho_ai::types::StreamOptions>,
    ) -> Result<maho_ai::utils::event_stream::AssistantMessageEventStream, ExtensionFailure> {
        Ok(maho_ai::compat::stream(model, context, options))
    }
    fn get_api_key_and_headers<'a>(
        &'a self,
        _model: &'a Model,
    ) -> ExtensionFuture<'a, ResolvedRequestAuth> {
        Box::pin(async {
            Err(ExtensionFailure::new(
                "Model request auth is not supported by this model registry",
            ))
        })
    }
    /// senpi `runtime.getAuth(model, { slotName })`: the MODEL overload with the SAME slot the
    /// provider scope resolved on, so the model's own headers resolve against that account. The
    /// default delegates to the flat model probe; the production registry overrides it.
    fn get_api_key_and_headers_for_slot<'a>(
        &'a self,
        model: &'a Model,
        _slot_name: Option<&'a str>,
    ) -> ExtensionFuture<'a, ResolvedRequestAuth> {
        self.get_api_key_and_headers(model)
    }
    /// senpi `getApiKeyAndHeaders(model, { sessionId })` (senpi#3924): auth for a provider call a session makes outside
    /// its turns (compaction, /btw, look-at, cache keepalive, web search, image generation), resolved as the account
    /// that session's turns use. The default resolves as for a session-less caller; the production registry overrides
    /// it.
    fn get_api_key_and_headers_for_session<'a>(
        &'a self,
        model: &'a Model,
        _session_id: &'a str,
    ) -> ExtensionFuture<'a, ResolvedRequestAuth> {
        self.get_api_key_and_headers(model)
    }
    fn get_credential_accounts<'a>(
        &'a self,
        _provider: &'a str,
    ) -> ExtensionFuture<'a, Vec<CredentialAccountSummary>> {
        Box::pin(async {
            Err(ExtensionFailure::new(
                "Credential account listing is not supported by this model registry",
            ))
        })
    }
    fn pin_credential_account<'a>(
        &'a self,
        _provider: &'a str,
        _name: Option<&'a str>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async {
            Err(ExtensionFailure::new(
                "Credential account pinning is not supported by this model registry",
            ))
        })
    }
    fn reset_credential_account<'a>(
        &'a self,
        _provider: &'a str,
        _name: &'a str,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async {
            Err(ExtensionFailure::new(
                "Credential account reset is not supported by this model registry",
            ))
        })
    }
    fn remove_credential_account<'a>(
        &'a self,
        _provider: &'a str,
        _name: &'a str,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async {
            Err(ExtensionFailure::new(
                "Credential account removal is not supported by this model registry",
            ))
        })
    }
    fn rename_credential_account<'a>(
        &'a self,
        _provider: &'a str,
        _name: &'a str,
        _display_name: Option<&'a str>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async {
            Err(ExtensionFailure::new(
                "Credential account renaming is not supported by this model registry",
            ))
        })
    }
    /// omo #16731/#16732: whether this registry implements live model catalog refresh.
    fn catalog_refresh_supported(&self) -> bool {
        false
    }
    /// Pinned `ModelRegistry.refresh` (`core/model-registry.ts`): reload the provider catalog and
    /// refresh the selected providers' models, returning the pinned `ModelsRefreshResult` (aborted
    /// flag plus per-provider errors) rather than rejecting. The llama.cpp `/llama` flow refreshes
    /// its provider catalog after every server interaction.
    fn refresh<'a>(
        &'a self,
        _options: maho_ai::models::ModelsRefreshOptions,
    ) -> ExtensionFuture<'a, maho_ai::models::ModelsRefreshResult> {
        Box::pin(async {
            Err(ExtensionFailure::new(
                "Model catalog refresh is not supported by this model registry",
            ))
        })
    }
}
pub use maho_ai::models::{ModelsRefreshOptions, ModelsRefreshResult};
#[derive(Clone, Debug, PartialEq)]
pub struct SessionEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    pub kind: String,
    pub data: JsonValue,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkProvenance {
    pub parent_session: String,
    pub inherited_through_entry_id: Option<String>,
}
/// The prefix of a host's resident-string token: a string a session host keeps out of an entry's
/// resident form (see `SessionManager::for_each_entry_where`) is replaced by this prefix and the
/// content hash of the text.
pub const RESIDENT_STRING_PREFIX: &str = "\u{0}senpi-resident-string:v1:";

/// Whether `value` holds a resident-string token anywhere, i.e. whether its resident form may hide
/// text the materialized entry has. Pending nodes are kept on the heap, so deeply nested tool
/// results cannot overflow the call stack (senpi#8747).
pub fn contains_resident_token(value: &JsonValue) -> bool {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            JsonValue::String(text) if text.starts_with(RESIDENT_STRING_PREFIX) => return true,
            JsonValue::Array(items) => pending.extend(items.iter().rev()),
            JsonValue::Object(object) => pending.extend(object.values().rev()),
            _ => {}
        }
    }
    false
}

/// A keep predicate over an entry's resident form (`SessionManager::for_each_entry_where`).
pub type SessionEntryFilter<'a> = dyn Fn(&JsonValue) -> bool + 'a;
/// Maps the `data` of a candidate `custom` entry to the value a lookup wants, or `None` to keep
/// looking further back.
pub type CustomDataPick<'a> = dyn FnMut(&JsonValue) -> Option<JsonValue> + 'a;
pub trait SessionManager: ToolSessionManager {
    fn get_session_dir(&self) -> Option<PathBuf> {
        None
    }
    /// Whether this session is a task/delegate child: its header carries execution ancestry (`spawnedBy`), which is
    /// not fork provenance. A child is done once its run settles.
    fn is_spawned_child(&self) -> bool {
        false
    }
    fn get_entries(&self) -> Vec<SessionEntry>;
    /// The entries of `get_entries()` whose type is one of `kinds`, in the same order. Hosts that
    /// keep large strings out of memory filter before materializing, so a scan for a few small
    /// bookkeeping entries does not copy the whole history.
    fn get_entries_of_kinds(&self, kinds: &[&str]) -> Vec<SessionEntry> {
        self.get_entries()
            .into_iter()
            .filter(|entry| kinds.contains(&entry.kind.as_str()))
            .collect()
    }
    /// `pick` of the `data` of the newest `custom` entry of `custom_type` in
    /// `get_entries_of_kinds(&["custom"])` for which `pick` returns `Some`. Hosts whose resident
    /// history drops only messages answer it from there instead of re-reading the full history.
    fn find_latest_custom_data(
        &self,
        custom_type: &str,
        pick: &mut CustomDataPick<'_>,
    ) -> Option<JsonValue> {
        self.get_entries_of_kinds(&["custom"])
            .into_iter()
            .rev()
            .filter(|entry| {
                entry.data.get("customType").and_then(JsonValue::as_str) == Some(custom_type)
            })
            .find_map(|entry| pick(entry.data.get("data")?))
    }
    /// Visits the entries of `get_entries()` in order. Hosts materialize each entry only for its
    /// own visit, so a full scan never holds a copy of the whole history.
    fn for_each_entry(&self, visit: &mut dyn FnMut(SessionEntry)) {
        self.get_entries().into_iter().for_each(visit);
    }
    /// Visits the entries of `for_each_entry()` that `keep` accepts, in order. Hosts call `keep` on
    /// an entry's resident form before materializing it, so rejected entries are never copied. In
    /// that form a large string may be a resident token (the session resident store replaces a
    /// string of 32 KiB and more with a content-hash token), and so may be an object or array field of
    /// an entry before the latest compaction: `keep` must read only short
    /// identifying fields (`type`, `customType`, `message.role`), or also accept every entry that
    /// holds a token when it inspects content.
    fn for_each_entry_where(
        &self,
        keep: &SessionEntryFilter<'_>,
        visit: &mut dyn FnMut(SessionEntry),
    ) {
        self.for_each_entry(&mut |entry| {
            if keep(&entry.data) {
                visit(entry);
            }
        });
    }
    /// senpi `buildSessionContext().messages`: the LLM-facing messages from the current leaf, or
    /// `None` when the host cannot build them and the caller should project `get_entries()` itself.
    fn build_context_messages(&self) -> Option<Vec<JsonValue>> {
        None
    }
    fn get_branch(&self) -> Vec<SessionEntry>;
    /// senpi `sessionManager.getFullBranch()`: the root-to-current-leaf path over the whole
    /// persisted history, including entries before a compaction trim. Hosts without a trimmed
    /// mirror answer with `get_branch()`; callers that must exclude branches the session navigated
    /// away from use this instead of `get_entries()`.
    fn get_full_branch(&self) -> Vec<SessionEntry> {
        self.get_branch()
    }
    /// Whether the live branch still holds `id`. Callers that only validate a remembered leaf must
    /// ask this instead of cloning the branch with `get_branch()`; on long sessions that clone is
    /// megabytes of JSON on the interactive thread (measured part of the post-Enter freeze).
    fn has_entry(&self, id: &str) -> bool {
        self.get_branch().iter().any(|entry| entry.id == id)
    }
    /// Folds `reduce` over the resident entries, oldest first, starting from `initial`.
    fn reduce_history(
        &self,
        initial: JsonValue,
        reduce: &mut dyn FnMut(JsonValue, &SessionEntry) -> JsonValue,
    ) -> JsonValue {
        self.get_entries().iter().fold(initial, &mut *reduce)
    }
    /// Folds a keyed, memoized fold over the whole history (senpi#7600): the session keeps the state across
    /// extension generations, so a later replay folds only the entries appended since. `key` addresses the fold's
    /// state and the fold identity; a host that cannot memoize answers by folding once (no full-history clone).
    fn reduce_history_memoized(
        &self,
        _key: usize,
        initial: fn() -> JsonValue,
        add: fn(&mut JsonValue, &JsonValue),
    ) -> JsonValue {
        let mut state = initial();
        self.for_each_entry(&mut |entry| add(&mut state, &entry.data));
        state
    }
    /// Folds a keyed, memoized fold over the branch leading to `tip` (senpi `reduceHistory(reducer, { branch })`):
    /// a host that folded the branch at the initial load answers without walking it. The default folds `get_branch()`.
    fn reduce_branch_history_memoized(
        &self,
        _key: usize,
        _tip: &str,
        initial: fn() -> JsonValue,
        add: fn(&mut JsonValue, &JsonValue),
    ) -> JsonValue {
        let mut state = initial();
        for entry in self.get_branch() {
            add(&mut state, &entry.data);
        }
        state
    }
    fn get_usage_totals(&self) -> Option<JsonValue> {
        None
    }
    /// The newest suffix of `get_branch()` plus the TRUE branch length. The suffix holds at least
    /// `min_entries` entries (or the whole branch) and extends further back until `satisfied`,
    /// called on each entry's `data` newest-first, has returned `true` once. Implementations may
    /// walk from the leaf instead of materializing the whole branch.
    fn get_branch_tail(
        &self,
        min_entries: usize,
        satisfied: &mut dyn FnMut(&JsonValue) -> bool,
    ) -> (usize, Vec<SessionEntry>) {
        let mut branch = self.get_branch();
        let len = branch.len();
        let mut start = len;
        let mut done = false;
        while start > 0 && (len - start < min_entries || !done) {
            start -= 1;
            if !done {
                done = satisfied(&branch[start].data);
            }
        }
        (len, branch.split_off(start))
    }
    /// The entries of `get_branch_tail(0, ..)` that `keep` accepts, where the walk stops at the
    /// newest kept entry for which `satisfied` (called on each kept entry's `data` newest-first)
    /// returns `true`, or covers the whole branch when none does. Hosts call `keep` on an entry's
    /// resident form before materializing it, so rejected entries are never copied; `keep` follows
    /// the rules of `for_each_entry_where`.
    fn get_branch_tail_where(
        &self,
        keep: &SessionEntryFilter<'_>,
        satisfied: &mut dyn FnMut(&JsonValue) -> bool,
    ) -> Vec<SessionEntry> {
        let (_, tail) = self.get_branch_tail(0, &mut |data| keep(data) && satisfied(data));
        tail.into_iter().filter(|entry| keep(&entry.data)).collect()
    }
    /// Visits the entries of `get_branch()` that `keep` accepts, newest first, until `visit` breaks.
    /// Hosts materialize each entry only for its own visit, so a reader that takes a few texts from
    /// each message never holds a copy of the branch. `keep` runs on every entry up to the break, on
    /// its resident form, and follows the rules of `for_each_entry_where`.
    fn for_each_branch_entry_rev_where(
        &self,
        keep: &SessionEntryFilter<'_>,
        visit: &mut dyn FnMut(SessionEntry) -> std::ops::ControlFlow<()>,
    ) {
        for entry in self.get_branch().into_iter().rev() {
            if keep(&entry.data) && visit(entry).is_break() {
                return;
            }
        }
    }
    /// The newest entry of `get_branch()` whose type is `kind`. Hosts walk back from the leaf and
    /// materialize only that entry instead of copying the whole branch.
    fn get_latest_branch_entry_of_kind(&self, kind: &str) -> Option<SessionEntry> {
        self.get_branch()
            .into_iter()
            .rev()
            .find(|entry| entry.kind == kind)
    }
    /// Visits every entry on the current branch in root-to-leaf order without materializing large
    /// spilled string payloads. Callers that only inspect types, custom records, roles, timestamps
    /// or metadata avoid rehydrating giant tool outputs and images.
    fn visit_branch_unmaterialized(&self, visit: &mut dyn FnMut(&JsonValue)) {
        for entry in self.get_branch() {
            visit(&entry.data);
        }
    }
    /// Returns the already-deserialized live context messages held by the host agent when
    /// available, avoiding a second JSON materialization and deserialization pass at startup.
    fn get_context_agent_messages(&self) -> Option<Vec<AgentMessage>> {
        None
    }
    fn get_leaf_id(&self) -> Option<String>;
    fn get_session_name(&self) -> Option<String>;
    fn is_child_session(&self) -> bool {
        self.fork_provenance().is_some()
    }
    fn fork_provenance(&self) -> Option<ForkProvenance> {
        None
    }
    fn extension_context_actions(&self) -> Option<&dyn ExtensionContextActions> {
        None
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContextUsage {
    pub tokens: Option<u64>,
    pub context_window: u64,
    pub percent: Option<f64>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReloadVetoDecision {
    pub cancelled: bool,
    pub reason: Option<String>,
}
/// senpi `UserActivityKind`: a draft keystroke in the composer or a submitted prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserActivityKind {
    Draft,
    Prompt,
}
pub type UserActivityListener = Arc<dyn Fn(UserActivityKind) + Send + Sync>;
pub type UserActivityUnsubscribe = Box<dyn FnOnce() + Send>;
/// Provider request prefix of the next user turn (see
/// `ExtensionContextActions::get_prompt_cache_prefix_request`).
#[derive(Clone, Debug)]
pub struct PromptCachePrefixRequest {
    pub model: Model,
    pub context: maho_ai::types::Context,
    pub options: maho_ai::types::SimpleStreamOptions,
}
#[derive(Clone, Debug, Default)]
pub struct PromptCachePrefixRequestOptions {
    /// Inspect composition without resolving credentials.
    pub sizes_only: bool,
    /// Aborting resolves the build as `Skipped`.
    pub signal: Option<maho_ai::utils::abort::AbortSignal>,
}
/// Outcome of `getPromptCachePrefixRequest`.
#[derive(Clone, Debug)]
pub enum PromptCachePrefixResult {
    Ready(Box<PromptCachePrefixRequest>),
    Skipped(String),
}
pub const NO_PROMPT_CACHE_PREFIX_REASON: &str = "the host builds no prompt-cache prefix";
#[derive(Clone, Debug, PartialEq)]
pub struct PromptCacheKeepAliveSettings {
    pub enabled: bool,
    pub max_requests_per_session: u64,
    pub max_cost_usd_per_session: f64,
    pub margin_seconds: f64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookAtSettings {
    pub enabled: bool,
    pub models: Option<Vec<String>>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct AskUserSettings {
    pub enabled: bool,
    pub timeout_minutes: f64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageSettings {
    pub auto_resize: bool,
    pub block_images: bool,
    /// senpi#9482: the historical-image limit compaction requests also honour.
    pub max_historical_images: Option<usize>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedHookSources {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub global_hooks_path: PathBuf,
    pub project_hooks_path: PathBuf,
    pub global_settings_hooks: Option<JsonValue>,
    pub project_settings_hooks: Option<JsonValue>,
    pub global_hook_source_paths: Vec<PathBuf>,
    pub project_hook_source_paths: Vec<PathBuf>,
    pub pre_session_hook_source_paths: Vec<PathBuf>,
    pub runtime_hook_source_paths: Vec<PathBuf>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FallbackRevertPolicy {
    #[default]
    Turn,
    CooldownExpiry,
    Never,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryFallbackSettings {
    pub model_fallback: bool,
    pub chains: BTreeMap<String, Vec<String>>,
    pub revert_policy: FallbackRevertPolicy,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryFallbackStatus {
    pub active: bool,
    pub current_model: Option<String>,
    pub original_selector: Option<String>,
    pub pinned: bool,
}
pub trait ExtensionSessionSettings: Send + Sync {
    fn get_retry_fallback_settings(&self) -> RetryFallbackSettings;
    fn set_fallback_chain<'a>(
        &'a self,
        key: &'a str,
        entries: &'a [String],
    ) -> ExtensionFuture<'a, ()>;
    fn remove_fallback_chain<'a>(&'a self, key: &'a str) -> ExtensionFuture<'a, ()>;
    fn set_model_fallback_enabled(&self, enabled: bool) -> ExtensionFuture<'_, ()>;
    fn set_fallback_revert_policy(&self, policy: FallbackRevertPolicy) -> ExtensionFuture<'_, ()>;
    fn reload(&self) -> ExtensionFuture<'_, ()>;
    fn get_fallback_status(&self) -> Option<RetryFallbackStatus>;
}
#[derive(Clone, Default)]
pub struct CompactOptions {
    pub custom_instructions: Option<String>,
    /// The run continues from the compacted context: a host that stops before the continuation lands has a compacted
    /// run to resume rather than one it can only interrupt (senpi#9537).
    pub continues_run: bool,
    pub on_complete: Option<Arc<dyn Fn(CompactionResult) + Send + Sync>>,
    pub on_error: Option<Arc<dyn Fn(ExtensionFailure) + Send + Sync>>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarmAnchorSnapshot {
    pub first_kept_entry_id: String,
    pub prefix_entry_ids: Vec<String>,
    pub latest_compaction_entry_id: Option<String>,
}
#[derive(Clone, Debug)]
pub struct ApplyCompactionOptions {
    pub reason: CompactionReason,
    pub expected_revision: Option<u64>,
    pub expected_warm_anchor: Option<WarmAnchorSnapshot>,
    pub signal: Option<AbortSignal>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyCompactionResult {
    Applied,
    Stale,
    Rejected,
}
#[derive(Clone, Debug, PartialEq)]
pub struct FastModeResult {
    pub enabled: bool,
    pub applied: bool,
    pub recorded_tier: ServiceTier,
    pub message: String,
    pub memory_model: Option<Model>,
}
pub type FastModeAction =
    Arc<dyn Fn(bool, ExtensionContext) -> ExtensionFuture<'static, FastModeResult> + Send + Sync>;
#[derive(Clone, Debug)]
pub struct BeginCompactionOptions {
    pub reason: CompactionReason,
}
#[derive(Clone, Debug)]
pub struct UpdateCompactionOptions {
    pub reason: CompactionReason,
    pub signal: Option<AbortSignal>,
    pub delta: Option<String>,
    pub text: Option<String>,
}
#[derive(Clone, Debug)]
pub struct EndCompactionOptions {
    pub reason: CompactionReason,
    pub signal: Option<AbortSignal>,
    pub aborted: Option<bool>,
    pub error_message: Option<String>,
}
pub type ProviderHeaderTransform = Arc<
    dyn Fn(
            BTreeMap<String, Option<String>>,
        ) -> ExtensionFuture<'static, BTreeMap<String, Option<String>>>
        + Send
        + Sync,
>;
pub type ProviderPayloadTransform =
    Arc<dyn Fn(JsonValue, Option<Model>) -> ExtensionFuture<'static, JsonValue> + Send + Sync>;
pub struct ProviderRequestPreparation {
    pub messages: Vec<AgentMessage>,
    /// `model` is the request's model, so a `before_provider_request` policy can judge an auxiliary call too.
    pub transform_payload: ProviderPayloadTransform,
    pub transform_headers: ProviderHeaderTransform,
}
#[derive(Clone, Debug, Default)]
pub struct KernelToolInvokeScope {
    pub allow: Option<Vec<String>>,
    pub deny: Option<Vec<String>>,
}
#[derive(Clone, Debug, Default)]
pub struct KernelToolInvokeOptions {
    pub signal: Option<AbortSignal>,
    pub scope: Option<KernelToolInvokeScope>,
}
#[derive(Clone, Debug)]
pub struct KernelToolInvokeRequest {
    pub name: String,
    pub kernel_generation: u64,
    pub definition_revision: u64,
    pub args: JsonValue,
    pub call_id: String,
}
pub trait ExtensionKernelTools: Send + Sync {
    fn invoke_scope(&self) -> bool;
    fn describe<'a>(&'a self, names: &'a [String]) -> ExtensionFuture<'a, JsonValue>;
    fn invoke(
        &self,
        request: KernelToolInvokeRequest,
        options: KernelToolInvokeOptions,
    ) -> ExtensionFuture<'_, JsonValue>;
}
tokio::task_local! {
    static ACTIVE_KERNEL_TOOLS: Option<Arc<dyn ExtensionKernelTools>>;
}
pub fn current_kernel_tools() -> Option<Arc<dyn ExtensionKernelTools>> {
    ACTIVE_KERNEL_TOOLS.try_with(Clone::clone).ok().flatten()
}
pub async fn with_kernel_tools<F: std::future::Future>(
    capability: Option<Arc<dyn ExtensionKernelTools>>,
    future: F,
) -> F::Output {
    ACTIVE_KERNEL_TOOLS.scope(capability, future).await
}
pub fn with_kernel_tools_sync<T>(
    capability: Option<Arc<dyn ExtensionKernelTools>>,
    operation: impl FnOnce() -> T,
) -> T {
    ACTIVE_KERNEL_TOOLS.sync_scope(capability, operation)
}
/// The invocation a tool body runs under, as its host session recorded it. The session defines the payload; a
/// tool that moves work onto another task (an eval cell does) re-installs it there so tools that work calls are
/// attributed to the invocation that is still active (senpi#8086).
#[derive(Clone)]
pub struct ParentInvocation(pub Arc<dyn std::any::Any + Send + Sync>);
tokio::task_local! {
    static ACTIVE_PARENT_INVOCATION: ParentInvocation;
}
pub fn current_parent_invocation() -> Option<ParentInvocation> {
    ACTIVE_PARENT_INVOCATION.try_with(Clone::clone).ok()
}
pub async fn with_parent_invocation<F: std::future::Future>(
    parent: ParentInvocation,
    future: F,
) -> F::Output {
    ACTIVE_PARENT_INVOCATION.scope(parent, future).await
}
pub trait ExtensionContextActions: Send + Sync {
    fn assert_active(&self) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    /// Chain work after the settled handlers return; awaiting this from a handler would deadlock.
    fn agent_settled_delivery_done(&self) -> ExtensionFuture<'static, ()> {
        Box::pin(async { Ok(()) })
    }
    /// senpi `ctx.resolveSecretForFill` (senpi#7945): resolve a secret reference for a browser fill through
    /// the session's registered resolvers. The value is added to the session scrub before this returns.
    /// Meant for the eval kernel's fill bridge only: the value must go to the browser field, never into a
    /// tool result. A host without resolvers answers `unavailable`.
    fn resolve_secret_for_fill(
        &self,
        _request: crate::secret_fill::SecretFillRequest,
        _signal: Option<crate::secret_fill::SecretFillSignal>,
    ) -> ExtensionFuture<'static, crate::secret_fill::SecretFillResolution> {
        Box::pin(async {
            Ok(crate::secret_fill::SecretFillResolution::Refused(
                crate::secret_fill::SecretResolutionCode::Resolver(
                    crate::secret_fill::SecretResolverCode::Unavailable,
                ),
            ))
        })
    }
    fn set_approved_monitor_parent(
        &self,
        _tool_call_id: &str,
        _input: &JsonValue,
        _parent: &Path,
    ) -> Result<(), ExtensionFailure> {
        Err(ExtensionFailure::new(
            "Monitor admission attachment is not supported by this extension context",
        ))
    }
    fn take_approved_monitor_parent(
        &self,
        _tool_call_id: &str,
        _input: &JsonValue,
    ) -> Result<Option<PathBuf>, ExtensionFailure> {
        Err(ExtensionFailure::new(
            "Monitor admission identity is not supported by this extension context",
        ))
    }
    /// senpi `getBrowserEngine`: the session's browser engine (`connected` / `builtin` / `none`).
    fn get_browser_engine(&self) -> Option<&'static str> {
        None
    }
    /// senpi `AgentEndEvent.continuation` (senpi#3900): the core's decision for the last agent_end,
    /// `"retry" | "queued" | "settled" | "required-compaction"` once decided, `None` until then.
    fn last_agent_end_continuation(&self) -> Option<&'static str> {
        None
    }
    /// senpi `getTelemetryPermitted` (senpi#7446): whether telemetry attributed to this session may be collected
    /// or delivered now - the host permits it AND every caller granted it. `false` when no session backs it.
    fn get_telemetry_permitted(&self) -> bool {
        false
    }
    fn get_session_env(&self) -> Option<BTreeMap<String, String>> {
        None
    }
    /// senpi `getSessionGrants` (senpi#7944): the session's grant policy verbatim; `None` is unrestricted.
    fn get_session_grants(&self) -> Option<std::collections::BTreeSet<String>> {
        None
    }
    /// senpi: the shell environment a kernel child of this session gets, with the kill-guard layer for this
    /// session's own agent dir already applied; `Err` refuses the layer instead of starting unguarded (senpi#7311).
    fn get_kill_guard_session_env(
        &self,
        base: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, String> {
        Ok(base.clone())
    }
    fn get_model(&self) -> Option<Model>;
    fn get_service_tier(&self) -> Option<ServiceTier>;
    fn get_effective_service_tier(&self) -> Option<ServiceTier> {
        self.get_service_tier()
    }
    /// The shared `applyFastMode` behind `/fast` and RPC `set_fast_mode`.
    fn apply_fast_mode(
        &self,
        _enabled: bool,
        _context: ExtensionContext,
    ) -> ExtensionFuture<'static, FastModeResult> {
        Box::pin(async {
            Err(ExtensionFailure::new(
                "Fast mode is not available in this session",
            ))
        })
    }
    fn get_scoped_models(&self) -> Vec<ScopedModel>;
    fn get_agent_dir(&self) -> PathBuf;
    fn is_idle(&self) -> bool;
    /// True while engine turns are held (unattended, or `session_start` handlers still running).
    fn engine_turns_held(&self) -> bool {
        false
    }
    /// Records a wake that was held rather than delivered.
    fn note_held_wake(&self, _source: &str) {}
    fn get_pause_state(&self) -> JsonValue {
        serde_json::json!({"pauseSeq": 0, "holds": []})
    }
    fn fence_run(&self, _run_ref: JsonValue) -> Result<(), ExtensionFailure> {
        Err(ExtensionFailure::new("Run fencing is unavailable"))
    }
    fn supports_release_run_fence(&self) -> bool {
        false
    }
    fn release_run_fence(&self, _run_ref: JsonValue) -> Result<(), ExtensionFailure> {
        Err(ExtensionFailure::new("Run fence release is unavailable"))
    }
    /// senpi `registerRunBackgroundJob`: records a background job under the running turn (nothing outside a turn)
    /// and returns the release that drops it once the job ended on its own. A host with no turns records nothing.
    fn register_run_background_job(
        &self,
        _job: crate::run_background_jobs::RunBackgroundJob,
    ) -> crate::run_background_jobs::RunBackgroundJobRelease {
        Box::new(|| {})
    }
    /// Runs a registered child module; `None` when no session backs this context.
    fn offload(
        &self,
        _id: &str,
        _args: JsonValue,
        _options: OffloadOptions,
    ) -> Option<ExtensionFuture<'_, JsonValue>> {
        None
    }
    /// Present only when the host reports question answers delivered as person input.
    fn question_input(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        None
    }
    fn is_project_trusted(&self) -> bool;
    /// senpi `refreshProjectTrust`: the trust decision read fresh, so a trust withdrawn mid-turn (a "Do not trust"
    /// saved by this or another process) is seen at once. An action the project trust gates awaits it before acting,
    /// and a failed read rejects so the action refuses. A host with no trust store answers from its cached decision.
    fn refresh_project_trust(&self) -> ExtensionFuture<'_, bool> {
        let trusted = self.is_project_trusted();
        Box::pin(async move { Ok(trusted) })
    }
    fn get_signal(&self) -> Option<AbortSignal>;
    fn get_steering_signal(&self) -> Option<AbortSignal> {
        None
    }
    fn get_thinking_level(&self) -> Option<ThinkingLevel> {
        None
    }
    fn abort(&self, source: Option<AbortSource>);
    /// A stream rule stops the running turn: a system abort whose message names the rule as its owner.
    fn interrupt_for_stream_rule(&self, _rule: &str) {
        self.abort(Some(AbortSource::System));
    }
    /// senpi `ctx.endResponse` (senpi#10148): from a `message_update` handler, end the response that update
    /// belongs to as a completed reply; the run goes on, unlike `abort`. `false` when that response is
    /// already over, was aborted or holds a tool call.
    fn end_response(&self) -> bool {
        false
    }
    fn has_pending_messages(&self) -> bool;
    /// Person input releases holds; extension-originated messages do not.
    fn has_queued_person_input(&self) -> bool {
        false
    }
    fn todo_turn_end_backstop_enabled(&self) -> bool {
        true
    }
    fn request_reload(&self) -> ExtensionFuture<'_, ()>;
    /// Re-reads only the model catalog (`models.json`) and answers whether it was re-read in place:
    /// a veto or a disposed session leaves it as it was. The default falls back to a full
    /// [`Self::request_reload`], so a host that cannot reload the catalog alone stays correct.
    fn request_models_reload(&self) -> ExtensionFuture<'_, bool> {
        Box::pin(async move { self.request_reload().await.map(|()| false) })
    }
    fn is_compacting(&self) -> bool;
    fn check_reload_veto(&self) -> ExtensionFuture<'_, ReloadVetoDecision>;
    fn shutdown(&self);
    /// senpi `ctx.stopSession()` (senpi#7084): ask every `session_stop` handler to end the work it owns for
    /// good — a task engine's children, a codemode cell — and hand back what each owner answered. Bounded by
    /// the `session_shutdown` handler budget; a failing or hung handler is reported in the report.
    fn stop_session(&self, source: &str) -> ExtensionFuture<'_, SessionStopReport> {
        let _ = source;
        Box::pin(async {
            Err(ExtensionFailure::new(
                "This session cannot be stopped from an extension",
            ))
        })
    }
    /// senpi `ctx.reportToolResult()` (senpi#7232): run the session's `tool_result` handlers for work a tool
    /// already did outside the pipeline. Hosts that cannot reach the dispatch refuse instead of pretending.
    fn report_tool_result(
        &self,
        caller_id: &str,
        ordinal: u32,
        report: ReportedToolResult,
    ) -> ExtensionFuture<'_, ReportedToolResultOutcome> {
        let _ = (caller_id, ordinal, report);
        Box::pin(async {
            Err(ExtensionFailure::new(
                "This host cannot report a tool result from an extension",
            ))
        })
    }
    fn get_context_usage(&self) -> Option<ContextUsage>;
    fn get_compaction_settings(&self) -> CompactionSettings;
    /// senpi `ctx.getCompactionModel()`: the summarizer model (`compaction.model` override when usable).
    fn get_compaction_model(&self) -> Option<Model> {
        None
    }
    fn get_resolved_compaction_settings(&self) -> Option<ResolvedCompactionSettings> {
        None
    }
    fn get_compaction_preparation(&self) -> Option<CompactionPreparationDetails> {
        None
    }
    fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64>;
    /// Goal monitor continuation backstop the user configured for prompt-cache waits; `None` when
    /// unset, so the goal picks its own period and may let a quiet wait grow (senpi dbe3480ea).
    fn get_prompt_cache_goal_backstop_max_seconds(&self) -> Option<f64>;
    fn get_prompt_cache_keep_alive_settings(&self) -> PromptCacheKeepAliveSettings;
    /// senpi `onUserActivity`: subscribe to host-authenticated activity; extensions cannot publish
    /// it. `None` when the host cannot report activity.
    fn on_user_activity(&self, _listener: UserActivityListener) -> Option<UserActivityUnsubscribe> {
        None
    }
    /// senpi `getPromptCachePrefixRequest`: the provider request prefix the next user turn will
    /// send, with an empty conversation. Hosts without a prefix builder skip.
    fn get_prompt_cache_prefix_request(
        &self,
        _options: PromptCachePrefixRequestOptions,
    ) -> ExtensionFuture<'_, PromptCachePrefixResult> {
        Box::pin(async {
            Ok(PromptCachePrefixResult::Skipped(
                NO_PROMPT_CACHE_PREFIX_REASON.into(),
            ))
        })
    }
    fn get_look_at_settings(&self) -> LookAtSettings;
    fn get_ask_user_settings(&self) -> AskUserSettings;
    fn get_image_settings(&self) -> ImageSettings;
    fn session_settings(&self) -> &dyn ExtensionSessionSettings;
    fn compact(&self, options: CompactOptions);
    fn prepare_provider_request(
        &self,
        messages: Vec<AgentMessage>,
    ) -> ExtensionFuture<'_, ProviderRequestPreparation>;
    fn begin_compaction(&self, options: BeginCompactionOptions) -> Option<AbortSignal>;
    fn update_compaction(&self, options: UpdateCompactionOptions);
    fn end_compaction(&self, options: EndCompactionOptions);
    fn get_message_revision(&self) -> u64;
    fn apply_compaction(
        &self,
        result: CompactionResult,
        options: ApplyCompactionOptions,
    ) -> ExtensionFuture<'_, ApplyCompactionResult>;
    fn get_system_prompt(&self) -> String;
    fn get_system_prompt_options(&self) -> BuildSystemPromptOptions;
    fn get_loaded_hook_sources(&self) -> LoadedHookSources;
    fn get_registered_mcp_servers(&self) -> Option<Vec<RegisteredMcpServerDeclaration>> {
        None
    }
    fn kernel_tools(&self) -> Option<&dyn ExtensionKernelTools>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WidgetPlacement {
    #[default]
    AboveEditor,
    BelowEditor,
}
impl WidgetPlacement {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AboveEditor => "aboveEditor",
            Self::BelowEditor => "belowEditor",
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct ExtensionUiDialogOptions {
    /// Collect a single-line secret without transcript, history, or replay exposure (senpi#5120).
    pub secret: bool,
    /// Private local dialog: emits no generic blocked event or pending marker. Not an RPC field.
    pub ephemeral: bool,
    pub signal: Option<AbortSignal>,
    pub timeout_ms: Option<u64>,
    /// Stable ids for the choices of a `select`, in the same order as the labels (senpi `optionIds`, senpi#1783): a
    /// login's provider ids travel with the display labels, so a client answers with either. Empty when the dialog
    /// offers none, and never an RPC field then. Boxed as a slice: these options ride inside UI request enums, and
    /// the collection inline would make every variant that large.
    pub option_ids: Option<Box<[String]>>,
    /// The tool call this dialog is about (senpi `dialogCall`), absent for a dialog that is not a
    /// permission request.
    pub tool_call_id: Option<String>,
    /// Set with `tool_call_id` when another tool (a codemode script) issued that call.
    pub parent_tool_call_id: Option<String>,
    /// A permission prompt's request as fields, sent to RPC clients as is so they never parse the title (senpi#2710).
    /// Boxed: these options ride inside UI request enums, and the request inline would make every variant that large.
    pub permission_request: Option<Box<PermissionPromptRequest>>,
    /// The key a host hands `maho_core::mcp_form_types::mark_mcp_form_presented` once this dialog is
    /// actually on screen (senpi keys the callback by the dialog options object). Not an RPC field.
    pub presented: Option<DialogPresentedKey>,
}
/// What a permission prompt asks, as fields (senpi `PermissionPromptRequest`, senpi#2710). The prompt's title says the
/// same in prose.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionPromptRequest {
    /// The permission asked for: `read`, `edit`, `bash`, `eval`, `external_directory`, or a tool's own name.
    pub permission: String,
    /// The patterns this call needs; "Allow once" approves exactly these.
    pub patterns: Vec<String>,
    /// The patterns "Allow always" approves.
    pub always: Vec<String>,
    /// A wider "always" option the prompt offers: its option label and the patterns it approves.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wider_always: Option<PermissionPromptWiderAlways>,
    /// What the call acts on; `values` is empty when the call did not say.
    pub target: PermissionPromptTarget,
    /// `bash`: the description the call gave its command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `external_directory`: the paths as the call spelled them, before resolving.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_paths: Option<Vec<String>>,
    /// The command or code the call runs (`bash`, `eval`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<PermissionPromptPreview>,
    /// The session's other requests pending when this prompt was raised; a "Deny" refuses them too.
    pub pending_reject_count: usize,
}
/// The wider "always" option of a [`PermissionPromptRequest`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PermissionPromptWiderAlways {
    pub label: String,
    pub patterns: Vec<String>,
}
/// What a [`PermissionPromptRequest`] acts on.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PermissionPromptTarget {
    pub kind: PermissionPromptTargetKind,
    pub values: Vec<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionPromptTargetKind {
    File,
    Path,
    Pattern,
    Command,
    Query,
    Directory,
    Tool,
}
/// The code or command a permission prompt's call runs; `language` is empty when the call did not say.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PermissionPromptPreview {
    pub language: String,
    pub text: String,
}
/// Guarded input options alias matching senpi's `ExtensionUIInputOptions`.
pub type ExtensionUiInputOptions = ExtensionUiDialogOptions;
/// Identity of one dialog's options for the private MCP form presented mark.
#[derive(Clone)]
pub struct DialogPresentedKey(pub Arc<dyn std::any::Any + Send + Sync>);
impl std::fmt::Debug for DialogPresentedKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("DialogPresentedKey")
    }
}
/// A clickable action shown beside a string-array widget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionWidgetAction {
    pub label: String,
    pub command: String,
}
#[derive(Clone, Debug, Default)]
pub struct ExtensionWidgetOptions {
    pub placement: WidgetPlacement,
    /// Clickable command buttons shown beside a string-array widget.
    pub actions: Option<Vec<ExtensionWidgetAction>>,
}
#[derive(Clone, Debug, Default)]
pub struct WorkingIndicatorOptions {
    pub frames: Option<Vec<String>>,
    pub interval_ms: Option<u64>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TerminalInputResult {
    pub consume: Option<bool>,
    pub data: Option<String>,
}
pub type TerminalInputHandler = Arc<dyn Fn(&str) -> Option<TerminalInputResult> + Send + Sync>;
pub type UiUnsubscribe = Box<dyn FnOnce() + Send>;
pub type IdleEscapeHandler = Arc<dyn Fn() -> bool + Send + Sync>;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionOption {
    pub label: String,
    pub description: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<QuestionOption>,
    pub multi_select: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionRequest {
    pub request_id: String,
    pub questions: Vec<Question>,
    pub wait_for_answer: bool,
    pub timeout_ms: u64,
    /// The question gates an action: without an answer that action is refused (senpi#2949).
    pub required: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuestionStatus {
    Answered,
    CommentSubmitted,
    TimedOut,
    Cancelled,
    OrphanedAfterRestart,
    Unavailable,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuestionAnswer {
    pub selected: Vec<String>,
    pub text: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionCancelOrigin {
    User,
    UiFailure,
    TurnAbort,
    SessionClosed,
    AskUserDisabled,
}

impl QuestionCancelOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::UiFailure => "ui_failure",
            Self::TurnAbort => "turn_abort",
            Self::SessionClosed => "session_closed",
            Self::AskUserDisabled => "ask_user_disabled",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionResolvedBy {
    LocalUi,
    RpcConnection,
    ControlEndpoint,
    TypedMessage,
}

impl QuestionResolvedBy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalUi => "local_ui",
            Self::RpcConnection => "rpc_connection",
            Self::ControlEndpoint => "control_endpoint",
            Self::TypedMessage => "typed_message",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionResponse {
    pub status: QuestionStatus,
    pub answers: BTreeMap<String, QuestionAnswer>,
    pub comment: Option<String>,
    pub unanswered: Vec<String>,
    pub auto_resolved_after_ms: Option<u64>,
    pub cancel_origin: Option<QuestionCancelOrigin>,
    pub resolved_by: Option<QuestionResolvedBy>,
}

pub const CANCELLED_BY_USER: &str = "The user cancelled the question after answering part of it.";
pub const CANCELLED_AFTER_ANSWERS: &str =
    "The question was cancelled after part of it was answered.";

pub fn is_cancelled_with_answers_line(line: &str) -> bool {
    line == CANCELLED_BY_USER || line == CANCELLED_AFTER_ANSWERS
}

pub fn shows_partial_answers(response: &QuestionResponse) -> bool {
    if response.status != QuestionStatus::Cancelled {
        return false;
    }
    if !matches!(
        response.cancel_origin,
        Some(QuestionCancelOrigin::User | QuestionCancelOrigin::UiFailure)
    ) {
        return false;
    }
    response.answers.values().any(|answer| {
        !answer.selected.is_empty()
            || answer
                .text
                .as_ref()
                .is_some_and(|text| !text.trim().is_empty())
    })
}

#[derive(Clone, Debug, Default)]
pub struct QuestionDraft {
    pub answers: Option<BTreeMap<String, QuestionAnswer>>,
    pub comment: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum QuestionDelivery {
    #[default]
    ToolResult,
    UserMessage,
}
#[derive(Clone, Default)]
pub struct QuestionOptions {
    pub dialog: ExtensionUiDialogOptions,
    pub on_progress: Option<Arc<dyn Fn(QuestionDraft) + Send + Sync>>,
    pub deliver: QuestionDelivery,
    /// Fixed wall-clock hard cap, captured when the pending timer is created.
    pub hard_deadline_at_ms: Option<u64>,
    /// Authoritative live wall-clock idle deadline; UI countdowns are display-only.
    pub get_deadline_at_ms: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    pub initial_draft: Option<QuestionDraft>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeInfo {
    pub name: String,
    pub path: Option<PathBuf>,
}
#[derive(Clone, Debug)]
pub enum ThemeSelection {
    Name(String),
    Theme(Theme),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetThemeResult {
    pub success: bool,
    pub error: Option<String>,
}
pub type AutocompleteProviderFactory = Arc<
    dyn Fn(
            Box<dyn maho_tui::autocomplete::AutocompleteProvider>,
        ) -> Box<dyn maho_tui::autocomplete::AutocompleteProvider>
        + Send
        + Sync,
>;
pub type EditorFactory = Arc<
    dyn Fn(
            std::rc::Rc<dyn maho_tui::components::editor::EditorTuiHost>,
            maho_tui::components::editor::EditorTheme,
            &maho_tui::keybindings::KeybindingsManager,
        ) -> Box<dyn maho_tui::editor_component::EditorComponent>
        + Send
        + Sync,
>;
pub trait ExtensionUiActions: Send + Sync {
    fn question(
        &self,
        request: QuestionRequest,
        options: QuestionOptions,
    ) -> ExtensionFuture<'_, QuestionResponse>;
    fn on_terminal_input(&self, handler: TerminalInputHandler) -> UiUnsubscribe;
    /// Handle otherwise-unclaimed Escape at the idle TUI editor. Return true to consume it.
    /// `None` means this host does not offer the idle-editor surface.
    fn on_idle_escape(&self, _handler: IdleEscapeHandler) -> Option<UiUnsubscribe> {
        None
    }
    fn set_working_message(&self, message: Option<&str>);
    fn set_working_visible(&self, visible: bool);
    fn set_working_indicator(&self, options: Option<WorkingIndicatorOptions>);
    fn set_hidden_thinking_label(&self, label: Option<&str>);
    fn editor<'a>(
        &'a self,
        title: &'a str,
        prefill: Option<&'a str>,
        opts: ExtensionUiDialogOptions,
    ) -> ExtensionFuture<'a, Option<String>>;
    fn add_autocomplete_provider(&self, factory: AutocompleteProviderFactory);
    fn set_editor_component(&self, factory: Option<EditorFactory>);
    fn get_editor_component(&self) -> Option<EditorFactory>;
    fn get_all_themes(&self) -> Vec<ThemeInfo>;
    fn get_theme(&self, name: &str) -> Option<Theme>;
    fn set_theme(&self, theme: ThemeSelection) -> SetThemeResult;
    fn get_tools_expanded(&self) -> bool;
    fn set_tools_expanded(&self, expanded: bool);
    fn set_subagent_cost(&self, _cost_usd: Option<f64>) {}
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotificationType {
    Info,
    Warning,
    Error,
}
/// Components retain senpi's render/invalidate/input contract; creation occurs on the UI thread.
pub type ComponentFactory = Arc<dyn Fn(&Theme) -> Box<dyn Component> + Send + Sync>;
/// A worker-owned column. Only its factory crosses the UI queue; native components stay on
/// the terminal thread, alongside the transcript's existing scroll/layout tree.
#[derive(Clone)]
pub struct ExtensionSideColumn {
    pub factory: ComponentFactory,
    pub width: Arc<dyn Fn(usize) -> usize + Send + Sync>,
    pub min_columns: usize,
    pub min_transcript_columns: usize,
}
pub trait ExtensionTuiHost {
    fn request_render(&self);
    fn dimensions(&self) -> (u16, u16);
    fn dimensions_reader(&self) -> std::rc::Rc<dyn Fn() -> (u16, u16)> {
        let dimensions = self.dimensions();
        std::rc::Rc::new(move || dimensions)
    }
    fn full_redraws(&self) -> u64 {
        0
    }
    fn invalidate(&self) {}
    fn request_full_redraw(&self) {
        self.request_render();
    }
}
pub trait ReadonlyFooterDataProvider {
    fn get_git_branch(&self) -> Option<String>;
    fn get_extension_statuses(&self) -> BTreeMap<String, String>;
    fn get_available_provider_count(&self) -> usize;
    fn get_subagent_cost(&self) -> Option<f64> {
        None
    }
    fn on_branch_change(&self, callback: Arc<dyn Fn() + Send + Sync>) -> UiUnsubscribe;
}
pub type TuiComponentFactory =
    Arc<dyn Fn(&dyn ExtensionTuiHost, &Theme) -> Box<dyn Component> + Send + Sync>;
pub type FooterComponentFactory = Arc<
    dyn Fn(&dyn ExtensionTuiHost, &Theme, &dyn ReadonlyFooterDataProvider) -> Box<dyn Component>
        + Send
        + Sync,
>;
pub type CustomUiDone = std::rc::Rc<dyn Fn(JsonValue)>;
pub type CustomComponentFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Box<dyn Component>, ExtensionFailure>> + 'a>>;
pub type CustomComponentFactory = Arc<
    dyn for<'a> Fn(
            &'a dyn ExtensionTuiHost,
            &'a Theme,
            &'a maho_tui::keybindings::KeybindingsManager,
            CustomUiDone,
        ) -> CustomComponentFuture<'a>
        + Send
        + Sync,
>;
pub type OverlayOptionsFactory = Arc<dyn Fn() -> maho_tui::tui::OverlayOptions + Send + Sync>;
#[derive(Clone)]
pub enum ExtensionOverlayOptions {
    Static(OverlayOptionsFactory),
    Dynamic(OverlayOptionsFactory),
}
#[derive(Clone, Default)]
pub struct CustomUiFactoryOptions {
    pub overlay: bool,
    pub overlay_options: Option<ExtensionOverlayOptions>,
    pub on_handle: Option<Arc<dyn Fn(maho_tui::tui::OverlayHandle) + Send + Sync>>,
}
pub trait ExtensionUiFactories: Send + Sync {
    fn set_widget_factory(
        &self,
        key: &str,
        factory: Option<TuiComponentFactory>,
        options: ExtensionWidgetOptions,
    );
    fn set_header_factory(&self, factory: Option<TuiComponentFactory>);
    fn set_footer_factory(&self, factory: Option<FooterComponentFactory>);
    fn custom_factory(
        &self,
        factory: CustomComponentFactory,
        options: CustomUiFactoryOptions,
    ) -> ExtensionFuture<'_, JsonValue>;
}
#[derive(Clone)]
pub enum WidgetContent {
    Lines(Vec<String>),
    Component(ComponentFactory),
}
#[derive(Clone, Debug, Default)]
pub struct CustomUiOptions {
    pub overlay: bool,
    pub overlay_options: Option<JsonValue>,
}
pub trait ExtensionUi: Send + Sync {
    /// Whether this run's designated answerer is attached (senpi `capabilities.answerer`, senpi#7572): `None`
    /// for a run without the rule, `Some("absent")` while none of its answerers is connected. Read at ask time.
    fn answerer(&self) -> Option<&'static str> {
        None
    }
    /// Optional capability: host implements private secret collection and typed refusal (`secretInput`).
    fn supports_secret_input(&self) -> bool {
        false
    }
    /// Optional capability: this UI shows one dialog, so a second one dismisses the first, which then
    /// settles without an answer (senpi `capabilities.singleDialog`, senpi#9963).
    fn single_dialog(&self) -> bool {
        false
    }
    /// Collect a private single-line secret or fail closed with [`crate::secret_input::SecretInputUnavailableError`].
    fn input_secret<'a>(
        &'a self,
        title: &'a str,
        placeholder: Option<&'a str>,
        opts: ExtensionUiDialogOptions,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        Option<String>,
                        crate::secret_input::SecretInputUnavailableError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        if opts.secret && !self.supports_secret_input() {
            return Box::pin(async {
                Err(crate::secret_input::SecretInputUnavailableError::new(
                    crate::secret_input::SecretInputUnavailableReason::ClientUnsupported,
                ))
            });
        }
        Box::pin(async move { Ok(self.input(title, placeholder, opts).await) })
    }
    /// Optional footer capability; unsupported engines must not trigger a tree scan.
    fn supports_subagent_cost(&self) -> bool {
        false
    }
    fn set_subagent_cost(&self, _cost: Option<f64>) {}
    fn actions(&self) -> Option<&dyn ExtensionUiActions> {
        None
    }
    fn factories(&self) -> Option<&dyn ExtensionUiFactories> {
        None
    }
    fn set_widget_factory(
        &self,
        key: &str,
        factory: Option<TuiComponentFactory>,
        options: ExtensionWidgetOptions,
    ) -> Result<(), ExtensionFailure> {
        self.factories()
            .ok_or_else(|| ExtensionFailure::new("Widget factories are not available"))?
            .set_widget_factory(key, factory, options);
        Ok(())
    }
    fn set_header_factory(
        &self,
        factory: Option<TuiComponentFactory>,
    ) -> Result<(), ExtensionFailure> {
        self.factories()
            .ok_or_else(|| ExtensionFailure::new("Header factories are not available"))?
            .set_header_factory(factory);
        Ok(())
    }
    fn set_footer_factory(
        &self,
        factory: Option<FooterComponentFactory>,
    ) -> Result<(), ExtensionFailure> {
        self.factories()
            .ok_or_else(|| ExtensionFailure::new("Footer factories are not available"))?
            .set_footer_factory(factory);
        Ok(())
    }
    fn custom_factory(
        &self,
        factory: CustomComponentFactory,
        options: CustomUiFactoryOptions,
    ) -> ExtensionFuture<'_, JsonValue> {
        match self.factories() {
            Some(factories) => factories.custom_factory(factory, options),
            None => Box::pin(async {
                Err(ExtensionFailure::new(
                    "Custom UI factories are not available",
                ))
            }),
        }
    }
    fn question(
        &self,
        request: QuestionRequest,
        options: QuestionOptions,
    ) -> ExtensionFuture<'_, QuestionResponse> {
        match self.actions() {
            Some(actions) => actions.question(request, options),
            None => Box::pin(async move {
                Ok(QuestionResponse {
                    status: QuestionStatus::Unavailable,
                    answers: BTreeMap::new(),
                    comment: None,
                    unanswered: request
                        .questions
                        .into_iter()
                        .map(|question| question.id)
                        .collect(),
                    auto_resolved_after_ms: None,
                    cancel_origin: None,
                    resolved_by: None,
                })
            }),
        }
    }
    fn on_terminal_input(
        &self,
        handler: TerminalInputHandler,
    ) -> Result<UiUnsubscribe, ExtensionFailure> {
        Ok(self
            .actions()
            .ok_or_else(|| ExtensionFailure::new("Terminal input is not available"))?
            .on_terminal_input(handler))
    }
    fn on_idle_escape(
        &self,
        handler: IdleEscapeHandler,
    ) -> Result<Option<UiUnsubscribe>, ExtensionFailure> {
        match self.actions() {
            Some(actions) => Ok(actions.on_idle_escape(handler)),
            None => Ok(None),
        }
    }
    fn set_working_message(&self, message: Option<&str>) -> Result<(), ExtensionFailure> {
        self.actions()
            .ok_or_else(|| ExtensionFailure::new("Working indicator is not available"))?
            .set_working_message(message);
        Ok(())
    }
    fn set_working_visible(&self, visible: bool) -> Result<(), ExtensionFailure> {
        self.actions()
            .ok_or_else(|| ExtensionFailure::new("Working indicator is not available"))?
            .set_working_visible(visible);
        Ok(())
    }
    fn set_working_indicator(
        &self,
        options: Option<WorkingIndicatorOptions>,
    ) -> Result<(), ExtensionFailure> {
        self.actions()
            .ok_or_else(|| ExtensionFailure::new("Working indicator is not available"))?
            .set_working_indicator(options);
        Ok(())
    }
    fn set_hidden_thinking_label(&self, label: Option<&str>) -> Result<(), ExtensionFailure> {
        self.actions()
            .ok_or_else(|| ExtensionFailure::new("Thinking label is not available"))?
            .set_hidden_thinking_label(label);
        Ok(())
    }
    fn editor<'a>(
        &'a self,
        title: &'a str,
        prefill: Option<&'a str>,
    ) -> ExtensionFuture<'a, Option<String>> {
        self.editor_with_opts(title, prefill, ExtensionUiDialogOptions::default())
    }
    /// The editor dialog with its dialog options (signal, timeout, tool call identity), mirroring senpi
    /// `editor(title, prefill, opts)`; an aborted or timed-out dialog settles with `None`. `editor` delegates here,
    /// so an implementation overriding only `editor` still needs the host to return it from `actions()`.
    /// senpi's only three-argument caller is its session dialog API (`createSessionDialogApi`), which this port has
    /// no counterpart of; every host UI (interactive, RPC, lifecycle) implements this method, and an extension calls
    /// it directly when it needs the signal or timeout.
    fn editor_with_opts<'a>(
        &'a self,
        title: &'a str,
        prefill: Option<&'a str>,
        opts: ExtensionUiDialogOptions,
    ) -> ExtensionFuture<'a, Option<String>> {
        match self.actions() {
            Some(actions) => actions.editor(title, prefill, opts),
            None => Box::pin(async { Err(ExtensionFailure::new("Editor is not available")) }),
        }
    }
    fn add_autocomplete_provider(
        &self,
        factory: AutocompleteProviderFactory,
    ) -> Result<(), ExtensionFailure> {
        self.actions()
            .ok_or_else(|| ExtensionFailure::new("Autocomplete is not available"))?
            .add_autocomplete_provider(factory);
        Ok(())
    }
    fn set_editor_component(&self, factory: Option<EditorFactory>) -> Result<(), ExtensionFailure> {
        self.actions()
            .ok_or_else(|| ExtensionFailure::new("Custom editor is not available"))?
            .set_editor_component(factory);
        Ok(())
    }
    fn get_editor_component(&self) -> Result<Option<EditorFactory>, ExtensionFailure> {
        Ok(self
            .actions()
            .ok_or_else(|| ExtensionFailure::new("Custom editor is not available"))?
            .get_editor_component())
    }
    fn get_all_themes(&self) -> Result<Vec<ThemeInfo>, ExtensionFailure> {
        Ok(self
            .actions()
            .ok_or_else(|| ExtensionFailure::new("Theme catalog is not available"))?
            .get_all_themes())
    }
    fn get_theme(&self, name: &str) -> Result<Option<Theme>, ExtensionFailure> {
        Ok(self
            .actions()
            .ok_or_else(|| ExtensionFailure::new("Theme catalog is not available"))?
            .get_theme(name))
    }
    fn set_theme(&self, theme: ThemeSelection) -> Result<SetThemeResult, ExtensionFailure> {
        Ok(self
            .actions()
            .ok_or_else(|| ExtensionFailure::new("Theme selection is not available"))?
            .set_theme(theme))
    }
    fn get_tools_expanded(&self) -> Result<bool, ExtensionFailure> {
        Ok(self
            .actions()
            .ok_or_else(|| ExtensionFailure::new("Tool expansion is not available"))?
            .get_tools_expanded())
    }
    fn set_tools_expanded(&self, expanded: bool) -> Result<(), ExtensionFailure> {
        self.actions()
            .ok_or_else(|| ExtensionFailure::new("Tool expansion is not available"))?
            .set_tools_expanded(expanded);
        Ok(())
    }
    /// Send-safe repaint request. Extension workers (async HTTP backends on non-UI threads) hold an
    /// `Arc<dyn ExtensionUi>` and cannot capture the non-`Send` `ExtensionTuiHost`; this is the
    /// capability-gated seam for them. A context with no repaint path returns an error rather than
    /// silently pretending the frame was scheduled.
    fn request_render(&self) -> Result<(), ExtensionFailure> {
        Err(ExtensionFailure::new("Repaint requests are not available"))
    }
    fn set_side_column(
        &self,
        _column: Option<ExtensionSideColumn>,
    ) -> Result<(), ExtensionFailure> {
        Err(ExtensionFailure::new(
            "Native side columns are not available",
        ))
    }
    fn select<'a>(
        &'a self,
        title: &'a str,
        options: &'a [String],
        opts: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>>;
    fn confirm<'a>(
        &'a self,
        title: &'a str,
        message: &'a str,
        opts: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, bool>;
    fn input<'a>(
        &'a self,
        title: &'a str,
        placeholder: Option<&'a str>,
        opts: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>>;
    fn notify(&self, message: &str, kind: NotificationType);
    fn set_status(&self, key: &str, text: Option<&str>);
    fn set_widget(
        &self,
        key: &str,
        content: Option<WidgetContent>,
        options: ExtensionWidgetOptions,
    );
    fn set_header(&self, factory: Option<ComponentFactory>);
    fn set_footer(&self, factory: Option<ComponentFactory>);
    fn set_title(&self, title: &str);
    /// senpi `setProgramStatus`: report the program's state to the terminal (OSC 7501); `None` clears
    /// it. A host that owns no terminal (RPC, print, headless) reports nothing.
    fn set_program_status(&self, _status: Option<ProgramStatus>) {}
    fn paste_to_editor(&self, text: &str);
    fn set_editor_text(&self, text: &str);
    fn get_editor_text(&self) -> String;
    fn custom(
        &self,
        factory: ComponentFactory,
        options: CustomUiOptions,
    ) -> ExtensionFuture<'_, JsonValue>;
    fn theme(&self) -> Theme;
}

/// Structured logger a host can hand to extensions.
pub trait ComponentLogger: Send + Sync {
    fn info(&self, message: &str, details: Option<&JsonValue>);
    fn warn(&self, message: &str, details: Option<&JsonValue>);
    fn error(&self, message: &str, details: Option<&JsonValue>);
}
/// Host-provided deferred scheduler (upstream `setTimeout(0)`): the host decides how the deferred
/// task is scheduled and ordered. A `tokio::spawn`/`yield_now` is not by itself asserted equivalent
/// to a JS macrotask; the concrete host must establish the ordering.
pub type DeferredMacrotask = Arc<dyn Fn(Box<dyn FnOnce() + Send + 'static>) + Send + Sync>;

/// Context actions are live host callbacks rather than frozen snapshots.
#[derive(Clone)]
pub struct ExtensionContext {
    pub ui: Arc<dyn ExtensionUi>,
    pub mode: ExtensionMode,
    pub has_ui: bool,
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub session_manager: Arc<dyn SessionManager>,
    pub model_registry: Arc<dyn ModelRegistry>,
    pub model: Option<Model>,
    pub thinking_level: Option<ThinkingLevel>,
    pub service_tier: Option<ServiceTier>,
    pub effective_service_tier: Option<ServiceTier>,
    pub scoped_models: Vec<ScopedModel>,
    pub goal_store_file: Option<PathBuf>,
    pub loaded_extension_paths: Vec<String>,
    pub signal: Option<AbortSignal>,
    pub steering_signal: Option<AbortSignal>,
    pub is_idle_fn: Arc<dyn Fn() -> bool + Send + Sync>,
    pub wait_for_idle_fn: Arc<dyn Fn() -> UiFuture<'static, ()> + Send + Sync>,
    pub is_project_trusted_fn: Arc<dyn Fn() -> bool + Send + Sync>,
    pub is_compacting_fn: Arc<dyn Fn() -> bool + Send + Sync>,
    pub get_system_prompt_fn: Arc<dyn Fn() -> String + Send + Sync>,
    pub get_system_prompt_options_fn: Arc<dyn Fn() -> BuildSystemPromptOptions + Send + Sync>,
    pub registered_mcp_servers: Vec<RegisteredMcpServerDeclaration>,
    pub update_tool_hook_status: Option<ToolHookStatusUpdater>,
    /// Host-provided idle-edge injection queue. Opaque to the extension API: the host and the
    /// components that use it agree on the concrete type. `None` = no queue; consumers send directly.
    pub idle_coordinator: Option<Arc<dyn std::any::Any + Send + Sync>>,
    /// Structured component logger. `None` = only `ctx.ui.notify`/`eprintln!` fallbacks.
    pub logger: Option<Arc<dyn ComponentLogger>>,
    /// Host deferred-macrotask scheduler. `None` = no host macrotask entry point.
    pub defer_macrotask: Option<DeferredMacrotask>,
    /// Per-invocation compaction feedback signal, the port of upstream `createContext`'s
    /// `compactionSignal` closure variable: created fresh for every context so a signal begun in one
    /// context is never inherited by another. `ctx.session_manager` stays a shared adapter.
    pub compaction_signal: Arc<Mutex<Option<AbortSignal>>>,
}
impl ExtensionContext {
    fn assert_active_or_panic(&self) {
        if let Some(actions) = self.session_manager.extension_context_actions()
            && let Err(error) = actions.assert_active()
        {
            std::panic::panic_any(error);
        }
    }
    pub fn actions(&self) -> Result<&dyn ExtensionContextActions, ExtensionFailure> {
        let actions = self
            .session_manager
            .extension_context_actions()
            .ok_or_else(|| ExtensionFailure::new("Extension context actions are not bound"))?;
        actions.assert_active()?;
        Ok(actions)
    }
    pub fn engine_turns_held(&self) -> Result<bool, ExtensionFailure> {
        Ok(match self.session_manager.extension_context_actions() {
            Some(actions) => {
                actions.assert_active()?;
                actions.engine_turns_held()
            }
            None => false,
        })
    }
    /// senpi `ctx.session.grants` (senpi#7944): the session's grant policy verbatim; `None` is unrestricted.
    /// A fresh copy on every read, so an extension cannot mutate the session's policy.
    pub fn session_grants(
        &self,
    ) -> Result<Option<std::collections::BTreeSet<String>>, ExtensionFailure> {
        Ok(self.actions()?.get_session_grants())
    }
    /// Whether the session this context belongs to holds `grant` (senpi#7944). A context outside a session has no
    /// policy, so it holds every grant.
    pub fn holds_grant(&self, grant: &str) -> Result<bool, ExtensionFailure> {
        Ok(match self.session_manager.extension_context_actions() {
            Some(actions) => {
                actions.assert_active()?;
                crate::session_grants::grant_holds(actions.get_session_grants().as_ref(), grant)
            }
            None => true,
        })
    }
    pub fn get_pause_state(&self) -> Result<JsonValue, ExtensionFailure> {
        Ok(self.actions()?.get_pause_state())
    }
    pub fn fence_run(&self, run_ref: JsonValue) -> Result<(), ExtensionFailure> {
        self.actions()?.fence_run(run_ref)
    }
    pub fn release_run_fence(&self, run_ref: JsonValue) -> Result<(), ExtensionFailure> {
        self.actions()?.release_run_fence(run_ref)
    }
    pub fn note_held_wake(&self, source: &str) -> Result<(), ExtensionFailure> {
        if let Some(actions) = self.session_manager.extension_context_actions() {
            actions.assert_active()?;
            actions.note_held_wake(source);
        }
        Ok(())
    }
    /// Runs the child module registered under `id`.
    ///
    /// # Errors
    /// Fails with `offload_unavailable` when no session backs this context.
    pub fn offload<'a>(
        &'a self,
        id: &'a str,
        args: JsonValue,
        options: OffloadOptions,
    ) -> ExtensionFuture<'a, JsonValue> {
        Box::pin(async move {
            let actions = self.session_manager.extension_context_actions();
            if let Some(actions) = actions {
                actions.assert_active()?;
            }
            match actions.and_then(|actions| actions.offload(id, args, options)) {
                Some(future) => future.await,
                None => Err(ExtensionFailure::new(format!(
                    "offload_unavailable: no session backs this context (offload {id})"
                ))),
            }
        })
    }
    pub fn current_model(&self) -> Result<Option<Model>, ExtensionFailure> {
        Ok(match self.session_manager.extension_context_actions() {
            Some(actions) => {
                actions.assert_active()?;
                actions.get_model()
            }
            None => self.model.clone(),
        })
    }
    pub fn current_service_tier(&self) -> Result<Option<ServiceTier>, ExtensionFailure> {
        Ok(match self.session_manager.extension_context_actions() {
            Some(actions) => {
                actions.assert_active()?;
                actions.get_service_tier()
            }
            None => self.service_tier,
        })
    }
    pub fn current_effective_service_tier(&self) -> Result<Option<ServiceTier>, ExtensionFailure> {
        Ok(match self.session_manager.extension_context_actions() {
            Some(actions) => {
                actions.assert_active()?;
                actions.get_effective_service_tier()
            }
            None => self.effective_service_tier.or(self.service_tier),
        })
    }
    pub fn current_steering_signal(&self) -> Result<Option<AbortSignal>, ExtensionFailure> {
        Ok(match self.session_manager.extension_context_actions() {
            Some(actions) => {
                actions.assert_active()?;
                actions.get_steering_signal()
            }
            None => self.steering_signal.clone(),
        })
    }
    pub fn current_thinking_level(&self) -> Result<Option<ThinkingLevel>, ExtensionFailure> {
        Ok(match self.session_manager.extension_context_actions() {
            Some(actions) => {
                actions.assert_active()?;
                actions.get_thinking_level()
            }
            None => self.thinking_level,
        })
    }
    pub fn current_model_registry(&self) -> Result<Arc<dyn ModelRegistry>, ExtensionFailure> {
        if let Some(actions) = self.session_manager.extension_context_actions() {
            actions.assert_active()?;
        }
        Ok(Arc::clone(&self.model_registry))
    }
    pub fn current_ui(&self) -> Result<Arc<dyn ExtensionUi>, ExtensionFailure> {
        if let Some(actions) = self.session_manager.extension_context_actions() {
            actions.assert_active()?;
        }
        Ok(Arc::clone(&self.ui))
    }
    pub fn apply_fast_mode(&self, enabled: bool) -> ExtensionFuture<'static, FastModeResult> {
        match self.actions() {
            Ok(actions) => actions.apply_fast_mode(enabled, self.clone()),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }
    /// senpi `ctx.resolveSecretForFill` (senpi#7945). A host that binds no context actions answers
    /// `unavailable`, never a value.
    pub fn resolve_secret_for_fill(
        &self,
        request: crate::secret_fill::SecretFillRequest,
        signal: Option<crate::secret_fill::SecretFillSignal>,
    ) -> ExtensionFuture<'static, crate::secret_fill::SecretFillResolution> {
        match self.actions() {
            Ok(actions) => actions.resolve_secret_for_fill(request, signal),
            Err(_) => Box::pin(async {
                Ok(crate::secret_fill::SecretFillResolution::Refused(
                    crate::secret_fill::SecretResolutionCode::Resolver(
                        crate::secret_fill::SecretResolverCode::Unavailable,
                    ),
                ))
            }),
        }
    }
    pub fn abort(&self, source: Option<AbortSource>) -> Result<(), ExtensionFailure> {
        self.actions()?.abort(source);
        Ok(())
    }
    /// Stops the running turn on behalf of the stream rule `rule`; continue it with
    /// [`ExtensionApi::continue_interrupted_turn`].
    pub fn interrupt_for_stream_rule(&self, rule: &str) -> Result<(), ExtensionFailure> {
        self.actions()?.interrupt_for_stream_rule(rule);
        Ok(())
    }
    /// senpi `ctx.endResponse` (senpi#10148): from a `message_update` handler, end the response that update
    /// belongs to as a completed reply. The run goes on, unlike `abort`. `false` when that response is already
    /// over, was aborted or holds a tool call.
    pub fn end_response(&self) -> Result<bool, ExtensionFailure> {
        Ok(self.actions()?.end_response())
    }
    pub fn has_queued_person_input(&self) -> Result<bool, ExtensionFailure> {
        Ok(self.actions()?.has_queued_person_input())
    }
    pub fn todo_turn_end_backstop_enabled(&self) -> Result<bool, ExtensionFailure> {
        Ok(self.actions()?.todo_turn_end_backstop_enabled())
    }
    pub fn has_pending_messages(&self) -> Result<bool, ExtensionFailure> {
        Ok(self.actions()?.has_pending_messages())
    }
    /// senpi `AgentEndEvent.continuation` (senpi#3900): `"retry" | "queued" | "settled" |
    /// "required-compaction"` once the core decided how the last agent_end continues; `None` while the
    /// decision is pending.
    pub fn last_agent_end_continuation(&self) -> Result<Option<&'static str>, ExtensionFailure> {
        Ok(self.actions()?.last_agent_end_continuation())
    }
    pub async fn request_reload(&self) -> Result<(), ExtensionFailure> {
        self.actions()?.request_reload().await
    }
    pub async fn request_models_reload(&self) -> Result<bool, ExtensionFailure> {
        self.actions()?.request_models_reload().await
    }
    pub async fn check_reload_veto(&self) -> Result<ReloadVetoDecision, ExtensionFailure> {
        let result = self.actions()?.check_reload_veto().await?;
        self.actions()?;
        Ok(result)
    }
    pub fn shutdown(&self) -> Result<(), ExtensionFailure> {
        self.actions()?.shutdown();
        Ok(())
    }
    /// senpi `ctx.stopSession()` (senpi#7084): every `session_stop` handler ends the work it owns, and the
    /// report names each owner's answer. An owner's failure is listed in the report; the call itself fails only when
    /// this session cannot be stopped from an extension (the host has no stop support, or the session is no longer
    /// active).
    pub async fn stop_session(&self, source: &str) -> Result<SessionStopReport, ExtensionFailure> {
        let report = self.actions()?.stop_session(source).await?;
        self.actions()?;
        Ok(report)
    }
    /// senpi `ctx.reportToolResult()` (senpi#7232): run the session's `tool_result` handlers for work this call
    /// already did outside the tool pipeline, for example a file a codemode cell wrote on its own. No tool runs and
    /// no `tool_call` handler is asked, so nothing is written twice, prompted twice or blocked. The event carries
    /// the id `<calling id>/reported-<n>` and the calling id as its parent. Never fails for a handler: a handler
    /// that throws, times out or is interrupted is listed in `failures` while the others still run.
    pub async fn report_tool_result(
        &self,
        caller_id: &str,
        ordinal: u32,
        report: ReportedToolResult,
    ) -> Result<ReportedToolResultOutcome, ExtensionFailure> {
        let inactive = || {
            ExtensionFailure::new(
                "This session is no longer active; its tool result cannot be reported",
            )
        };
        let actions = self.actions().map_err(|_| inactive())?;
        let result = actions
            .report_tool_result(caller_id, ordinal, report)
            .await
            .map_err(|e| {
                if self.actions().is_err() {
                    inactive()
                } else {
                    e
                }
            })?;
        self.actions().map_err(|_| inactive())?;
        Ok(result)
    }
    pub fn get_context_usage(&self) -> Result<Option<ContextUsage>, ExtensionFailure> {
        Ok(self.actions()?.get_context_usage())
    }
    pub fn get_compaction_settings(&self) -> Result<CompactionSettings, ExtensionFailure> {
        Ok(self.actions()?.get_compaction_settings())
    }
    pub fn get_compaction_model(&self) -> Result<Option<Model>, ExtensionFailure> {
        Ok(self.actions()?.get_compaction_model())
    }
    pub fn get_resolved_compaction_settings(
        &self,
    ) -> Result<Option<ResolvedCompactionSettings>, ExtensionFailure> {
        Ok(self.actions()?.get_resolved_compaction_settings())
    }
    pub fn get_compaction_preparation(
        &self,
    ) -> Result<Option<CompactionPreparationDetails>, ExtensionFailure> {
        Ok(self.actions()?.get_compaction_preparation())
    }
    pub fn get_prompt_cache_safe_wait_seconds(&self) -> Result<Option<f64>, ExtensionFailure> {
        Ok(self.actions()?.get_prompt_cache_safe_wait_seconds())
    }
    pub fn get_prompt_cache_goal_backstop_max_seconds(
        &self,
    ) -> Result<Option<f64>, ExtensionFailure> {
        Ok(self.actions()?.get_prompt_cache_goal_backstop_max_seconds())
    }
    pub fn get_prompt_cache_keep_alive_settings(
        &self,
    ) -> Result<PromptCacheKeepAliveSettings, ExtensionFailure> {
        Ok(self.actions()?.get_prompt_cache_keep_alive_settings())
    }
    pub fn on_user_activity(
        &self,
        listener: UserActivityListener,
    ) -> Result<Option<UserActivityUnsubscribe>, ExtensionFailure> {
        Ok(self.actions()?.on_user_activity(listener))
    }
    pub async fn get_prompt_cache_prefix_request(
        &self,
        options: PromptCachePrefixRequestOptions,
    ) -> Result<PromptCachePrefixResult, ExtensionFailure> {
        let result = self
            .actions()?
            .get_prompt_cache_prefix_request(options)
            .await?;
        self.actions()?;
        Ok(result)
    }
    pub fn get_look_at_settings(&self) -> Result<LookAtSettings, ExtensionFailure> {
        Ok(self.actions()?.get_look_at_settings())
    }
    pub fn get_ask_user_settings(&self) -> Result<AskUserSettings, ExtensionFailure> {
        Ok(self.actions()?.get_ask_user_settings())
    }
    pub fn get_image_settings(&self) -> Result<ImageSettings, ExtensionFailure> {
        Ok(self.actions()?.get_image_settings())
    }
    pub fn session_settings(&self) -> Result<&dyn ExtensionSessionSettings, ExtensionFailure> {
        Ok(self.actions()?.session_settings())
    }
    pub fn compact(&self, options: CompactOptions) -> Result<(), ExtensionFailure> {
        self.actions()?.compact(options);
        Ok(())
    }
    pub async fn prepare_provider_request(
        &self,
        messages: Vec<AgentMessage>,
    ) -> Result<ProviderRequestPreparation, ExtensionFailure> {
        let result = self.actions()?.prepare_provider_request(messages).await?;
        self.actions()?;
        Ok(result)
    }
    pub fn begin_compaction(
        &self,
        options: BeginCompactionOptions,
    ) -> Result<Option<AbortSignal>, ExtensionFailure> {
        let signal = self.actions()?.begin_compaction(options);
        *self
            .compaction_signal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = signal.clone();
        Ok(signal)
    }
    pub fn update_compaction(
        &self,
        mut options: UpdateCompactionOptions,
    ) -> Result<(), ExtensionFailure> {
        options.signal = options.signal.or_else(|| {
            self.compaction_signal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });
        self.actions()?.update_compaction(options);
        Ok(())
    }
    pub fn end_compaction(
        &self,
        mut options: EndCompactionOptions,
    ) -> Result<(), ExtensionFailure> {
        options.signal = options.signal.or_else(|| {
            self.compaction_signal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });
        self.actions()?.end_compaction(options);
        Ok(())
    }
    pub fn get_message_revision(&self) -> Result<u64, ExtensionFailure> {
        Ok(self.actions()?.get_message_revision())
    }
    pub async fn apply_compaction(
        &self,
        result: CompactionResult,
        mut options: ApplyCompactionOptions,
    ) -> Result<ApplyCompactionResult, ExtensionFailure> {
        options.signal = options.signal.or_else(|| {
            self.compaction_signal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });
        let result = self.actions()?.apply_compaction(result, options).await?;
        self.actions()?;
        Ok(result)
    }
    pub fn get_loaded_hook_sources(&self) -> Result<LoadedHookSources, ExtensionFailure> {
        Ok(self.actions()?.get_loaded_hook_sources())
    }
    pub fn kernel_tools(&self) -> Result<Option<&dyn ExtensionKernelTools>, ExtensionFailure> {
        Ok(self.actions()?.kernel_tools())
    }
    pub fn set_approved_monitor_parent(
        &self,
        tool_call_id: &str,
        input: &JsonValue,
        parent: &Path,
    ) -> Result<(), ExtensionFailure> {
        self.actions()?
            .set_approved_monitor_parent(tool_call_id, input, parent)
    }
    pub fn take_approved_monitor_parent(
        &self,
        tool_call_id: &str,
        input: &JsonValue,
    ) -> Result<Option<PathBuf>, ExtensionFailure> {
        self.actions()?
            .take_approved_monitor_parent(tool_call_id, input)
    }
    /// senpi: the shell environment a kernel child of this session gets, with the kill-guard layer for this
    /// session's own agent dir already applied; `Err` refuses the layer instead of starting unguarded (senpi#7311).
    pub fn get_kill_guard_session_env(
        &self,
        base: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, ExtensionFailure> {
        self.assert_active_or_panic();
        self.session_manager
            .extension_context_actions()
            .map_or_else(
                || Ok(base.clone()),
                |actions| {
                    actions
                        .get_kill_guard_session_env(base)
                        .map_err(ExtensionFailure::new)
                },
            )
    }
    pub fn is_idle(&self) -> bool {
        self.assert_active_or_panic();
        self.session_manager
            .extension_context_actions()
            .map_or_else(|| (self.is_idle_fn)(), ExtensionContextActions::is_idle)
    }
    pub async fn wait_for_idle(&self) {
        self.assert_active_or_panic();
        (self.wait_for_idle_fn)().await;
        self.assert_active_or_panic();
    }
    pub fn is_project_trusted(&self) -> bool {
        self.assert_active_or_panic();
        self.session_manager
            .extension_context_actions()
            .map_or_else(
                || (self.is_project_trusted_fn)(),
                ExtensionContextActions::is_project_trusted,
            )
    }
    /// senpi `ctx.refreshProjectTrust`, see [`ExtensionContextActions::refresh_project_trust`]. Optional like upstream's:
    /// `None` for a context built outside a session runner (no bound actions), which has no fresh read to offer.
    pub fn refresh_project_trust(&self) -> Option<ExtensionFuture<'_, bool>> {
        self.assert_active_or_panic();
        self.session_manager
            .extension_context_actions()
            .map(ExtensionContextActions::refresh_project_trust)
    }
    pub fn is_compacting(&self) -> bool {
        self.assert_active_or_panic();
        self.session_manager
            .extension_context_actions()
            .map_or_else(
                || (self.is_compacting_fn)(),
                ExtensionContextActions::is_compacting,
            )
    }
    pub fn get_system_prompt(&self) -> String {
        self.assert_active_or_panic();
        (self.get_system_prompt_fn)()
    }
    pub fn get_system_prompt_options(&self) -> BuildSystemPromptOptions {
        self.assert_active_or_panic();
        (self.get_system_prompt_options_fn)()
    }
    pub fn get_registered_mcp_servers(&self) -> Vec<RegisteredMcpServerDeclaration> {
        self.assert_active_or_panic();
        self.session_manager
            .extension_context_actions()
            .and_then(ExtensionContextActions::get_registered_mcp_servers)
            .unwrap_or_else(|| self.registered_mcp_servers.clone())
    }
}
impl ToolContext for ExtensionContext {
    fn as_any(&self) -> Option<&(dyn std::any::Any + Send + Sync + 'static)> {
        Some(self)
    }
    fn cwd(&self) -> &Path {
        self.assert_active_or_panic();
        &self.cwd
    }
    fn model(&self) -> Option<&Model> {
        self.assert_active_or_panic();
        self.model.as_ref()
    }
    fn thinking_level(&self) -> Option<ThinkingLevel> {
        self.assert_active_or_panic();
        self.thinking_level
    }
    fn session_manager(&self) -> &dyn ToolSessionManager {
        self.assert_active_or_panic();
        self.session_manager.as_ref()
    }
    fn goal_store_file(&self) -> Option<&Path> {
        self.assert_active_or_panic();
        self.goal_store_file.as_deref()
    }
    fn browser_engine(&self) -> Option<&str> {
        self.session_manager
            .extension_context_actions()
            .and_then(ExtensionContextActions::get_browser_engine)
    }
    /// senpi#7446 `ctx.telemetryPermitted`: read it when an event is collected and again before a buffered
    /// event is delivered, because a revocation changes it while the session runs.
    fn telemetry_permitted(&self) -> bool {
        self.assert_active_or_panic();
        self.session_manager
            .extension_context_actions()
            .is_some_and(ExtensionContextActions::get_telemetry_permitted)
    }
    fn session_env(&self) -> Option<BTreeMap<String, String>> {
        self.session_manager
            .extension_context_actions()
            .and_then(ExtensionContextActions::get_session_env)
    }
    fn get_steering_signal(&self) -> Option<AbortSignal> {
        self.current_steering_signal().ok().flatten()
    }
    fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64> {
        ExtensionContext::get_prompt_cache_safe_wait_seconds(self)
            .ok()
            .flatten()
    }
    fn take_approved_monitor_parent(
        &self,
        tool_call_id: &str,
        input: &JsonValue,
    ) -> Result<Option<PathBuf>, maho_tools::definition::ToolError> {
        ExtensionContext::take_approved_monitor_parent(self, tool_call_id, input)
            .map_err(|error| maho_tools::definition::ToolError::Message(error.message))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BuildSystemPromptOptions {
    pub cwd: PathBuf,
    pub custom_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    pub tools: Vec<String>,
    pub tool_snippets: BTreeMap<String, String>,
    pub prompt_guidelines: Vec<String>,
    pub skills: Vec<Skill>,
    pub context_files: Vec<ContextFile>,
    pub surface: PromptSurface,
}
/// senpi `ContextFile.scope`: `"user"` marks the user's own standing instruction files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextFileScope {
    User,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextFile {
    pub path: String,
    pub content: String,
    pub scope: Option<ContextFileScope>,
}
/// senpi `PromptSurface`: where the assistant's replies are rendered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PromptSurface {
    #[default]
    Terminal,
    App,
    Chat,
}
#[derive(Clone, Debug, PartialEq)]
pub struct CustomMessage {
    pub custom_type: String,
    pub content: Vec<ToolContent>,
    pub display: bool,
    pub details: Option<JsonValue>,
}
#[derive(Clone, Debug)]
pub struct BeforeAgentStartEvent {
    pub prompt: String,
    /// Turn source: `prompt`, `delivery`, or `extension`, matching senpi.
    pub trigger: String,
    /// True only for prompt composition previews, which must not consume state.
    pub preview: bool,
    pub images: Option<Vec<ImageContent>>,
    pub system_prompt: String,
    pub system_prompt_options: BuildSystemPromptOptions,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DynamicSystemPromptPart {
    pub name: String,
    pub source: Option<String>,
    pub text: String,
}
/// senpi `BeforeAgentStartEventResult.message.placement`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeforeAgentStartPlacement {
    /// Insert before this turn's triggering prompt instead of appending after it.
    BeforePrompt,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BeforeAgentStartEventResult {
    pub system_prompt_parts: Option<Vec<DynamicSystemPromptPart>>,
    pub message: Option<CustomMessage>,
    pub system_prompt: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BeforeAgentStartCombinedResult {
    /// Byte length of the prompt before the first append in the current chain.
    pub system_prompt_stable_prefix_len: Option<usize>,
    pub system_prompt_parts: Option<Vec<DynamicSystemPromptPart>>,
    pub messages: Vec<CustomMessage>,
    /// Messages whose handler asked for `BeforePrompt` placement, in handler order.
    pub before_prompt_messages: Vec<CustomMessage>,
    pub system_prompt: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputSource {
    Interactive,
    Rpc,
    Extension,
    /// A message another sender delivered through external admission while the agent waited on a blocking
    /// question; it reaches `input` handlers only for interception (`handled`), and a `transform` result is
    /// ignored for it (senpi#3786).
    SessionControl,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamingBehavior {
    Steer,
    FollowUp,
}
#[derive(Clone, Debug)]
pub struct InputEvent {
    pub input_id: String,
    pub text: String,
    pub images: Option<Vec<ImageContent>>,
    pub source: InputSource,
    pub streaming_behavior: Option<StreamingBehavior>,
}
/// Options of `set_active_tools_with_options` (senpi `setActiveTools(names, { respectDefaultTools })`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetActiveToolsOptions {
    pub respect_default_tools: bool,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExtensionHandlerOptions {
    pub preview_safe: bool,
    /// senpi `{ policySafe: true }` (senpi#7944) of a `before_agent_start` or `model_select` handler: the text it
    /// returns comes from the engine and its own fixed copy, never from files, memory, user configuration or other
    /// per-user context. Without the `extensions.prompt` grant only the text of such handlers is kept; every
    /// handler still runs.
    pub policy_safe: bool,
    pub mutates_messages: Option<bool>,
    /// Exact tool names a `tool_call` or `tool_result` handler serves (senpi `ToolHookOptions.tools`).
    /// `None` observes every call; calls to other tools skip the handler without building its context or
    /// lifecycle events. Targets are names, not patterns.
    pub tools: Option<&'static [&'static str]>,
}
#[derive(Clone, Debug, PartialEq)]
pub enum InputEventResult {
    Continue,
    Transform {
        text: String,
        images: Option<Vec<ImageContent>>,
    },
    Handled,
}
#[derive(Clone, Debug)]
pub struct ToolCallEvent {
    pub tool_call_id: String,
    pub tool_name: String,
    pub input: JsonValue,
    /// Set when another tool (a codemode script) issued this call: senpi
    /// `ToolCallEventBase.parentToolCallId`.
    pub parent_tool_call_id: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolCallEventResult {
    pub block: Option<bool>,
    pub reason: Option<String>,
    pub terminate: Option<bool>,
}
#[derive(Clone, Debug)]
pub struct ToolResultEvent {
    pub tool_call_id: String,
    /// The call whose result this is when it is not the call itself: a nested `executeTool` result carries the
    /// calling id (`<calling id>/<n>`), and a reported result carries it too (`<calling id>/reported-<n>`). `None` for
    /// the result of the call the model issued (senpi#7232).
    pub parent_tool_call_id: Option<String>,
    pub tool_name: String,
    pub input: JsonValue,
    pub content: Vec<ToolContent>,
    pub details: Option<JsonValue>,
    pub is_error: bool,
    pub usage: Option<Usage>,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolResultEventResult {
    pub content: Option<Vec<ToolContent>>,
    pub details: Option<JsonValue>,
    pub is_error: Option<bool>,
    pub usage: Option<Usage>,
}
#[derive(Clone, Debug)]
pub struct ModelSelectEvent {
    pub model: Model,
    pub previous_model: Option<Model>,
    pub source: ModelSelectSource,
    pub system_prompt: String,
    pub system_prompt_options: BuildSystemPromptOptions,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelSelectSource {
    Set,
    Cycle,
    Restore,
    Fallback,
    FallbackRevert,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelSelectEventResult {
    pub system_prompt: Option<Option<String>>,
    pub system_prompt_name: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustDecision {
    Yes,
    No,
    Undecided,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectTrustEventResult {
    pub trusted: TrustDecision,
    pub remember: Option<bool>,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionBeforeEventResult {
    pub cancel: Option<bool>,
    pub reason: Option<String>,
    pub skip_conversation_restore: Option<bool>,
    pub compaction: Option<CompactionResult>,
    pub rejection_cause: Option<CompactionRejectionCause>,
    pub summary: Option<JsonValue>,
    pub custom_instructions: Option<String>,
    pub replace_instructions: Option<bool>,
    pub label: Option<String>,
}
pub type SessionBeforeSwitchResult = SessionBeforeEventResult;
pub type SessionBeforeForkResult = SessionBeforeEventResult;
pub type SessionBeforeReloadResult = SessionBeforeEventResult;
pub type SessionBeforeCompactResult = SessionBeforeEventResult;
pub type SessionBeforeTreeResult = SessionBeforeEventResult;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionReason {
    Manual,
    Threshold,
    Overflow,
    PrePrompt,
    Branch,
    Extension,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionRejectionCause {
    CancelledByExtension,
    ExternalOwner,
    WouldOverflow,
    CircuitBreaker,
    PerTurnCap,
    StaleRevision,
    TransientFailure,
}
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionResult {
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    pub details: Option<JsonValue>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionPreparation {
    pub settings: CompactionSettings,
    pub messages_to_summarize: Vec<AgentMessage>,
    pub turn_prefix_messages: Vec<AgentMessage>,
    pub tokens_before: u64,
    pub first_kept_entry_id: String,
    pub previous_summary: Option<String>,
    /// Structured log from the newest compaction, if valid.
    pub previous_chunk_log: Option<JsonValue>,
    /// Opening request anchor.
    pub anchor: Option<String>,
}
/// The compaction strategy resolved from settings (senpi#9268).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompactionStrategy {
    #[default]
    Rewrite,
    AppendOnly,
}
/// Complete preparation data for session_before_compact, exposed additively so
/// existing event and preparation constructors remain source-compatible.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionPreparationDetails {
    pub preparation: CompactionPreparation,
    pub source_messages: Option<Vec<AgentMessage>>,
    pub turn_prefix_source_messages: Option<Vec<AgentMessage>>,
    pub is_split_turn: bool,
    pub file_ops: CompactionFileOperations,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactionFileOperations {
    pub read: Vec<String>,
    pub written: Vec<String>,
    pub edited: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionSettings {
    pub enabled: bool,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedCompactionSettings {
    pub enabled: bool,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
    pub speculative_enabled: bool,
    pub speculative_fraction: f64,
    pub speculative_cooldown_ms: f64,
    pub restoration_enabled: bool,
    pub restoration_max_items: f64,
    pub restoration_max_tokens_per_item: f64,
    pub restoration_max_total_tokens: f64,
    pub restoration_context_ratio: f64,
    pub idle_compaction_enabled: bool,
    pub strategy: CompactionStrategy,
    pub summary_cap_ratio: f64,
    pub idle_compaction_after_ms: f64,
    pub idle_compaction_min_tokens: f64,
    pub grace_band_enabled: bool,
    pub tool_admission_enabled: bool,
    pub reminder_enabled: bool,
    pub reserve_scaling_enabled: bool,
    pub speculative_lead_tokens: Option<f64>,
    pub summarization_max_duration_ms: Option<f64>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionReason {
    Startup,
    Reload,
    New,
    Resume,
    Fork,
    Quit,
}
#[derive(Clone, Debug)]
pub struct SessionStartEvent {
    /// Diagnostic startup: built-in MCP attach and cache prewarm are skipped; every other handler runs; no
    /// turn starts.
    pub sizes_only: bool,
    pub reason: SessionReason,
    pub initial_model_provenance: Option<String>,
    pub previous_session_file: Option<String>,
    /// Whether a human is attending this session (`None` = unknown).
    pub attended: Option<bool>,
}
/// What one `session_stop` handler stopped (senpi#7084). Stopping nothing is the default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionStopOwnerAnswer {
    /// Human-readable lines naming what this owner stopped; the report prints them.
    pub stopped: Vec<String>,
    /// Why this owner could not stop something; a non-empty list marks the whole stop as failed.
    pub failed: Vec<String>,
}

/// One `session_stop` handler's answer (senpi#7084): what it stopped, or why it could not.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStopOwnerReport {
    /// The extension path that owns the stopped work.
    pub owner: String,
    /// Human-readable lines naming what this owner stopped.
    pub stopped: Vec<String>,
    /// Why this owner could not stop something; a non-empty list marks the whole stop as failed.
    pub failed: Vec<String>,
}

/// What a full stop stopped, owner by owner (senpi#7084).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct SessionStopReport {
    pub owners: Vec<SessionStopOwnerReport>,
}

impl SessionStopReport {
    /// Whether an owner left work it could not stop.
    pub fn failed(&self) -> bool {
        self.owners.iter().any(|owner| !owner.failed.is_empty())
    }
}

/// `session_stop` (senpi#7084): what one stop asked for and what each owner answered.
#[derive(Clone, Debug)]
pub struct SessionStopEvent {
    /// Who asked: a person through `/stop all`, or the `stop_session` tool.
    pub source: String,
    /// Aborts a handler still working when the stop's budget runs out.
    pub signal: Option<AbortSignal>,
}

#[derive(Clone, Debug)]
pub struct SessionShutdownEvent {
    pub reason: SessionReason,
    pub target_session_file: Option<String>,
    pub signal: Option<AbortSignal>,
    /// `true` when the session was closed gracefully (the `close_session` command) rather than quit, replaced or reloaded.
    pub closed: bool,
}
#[derive(Clone, Debug)]
pub struct ResourcesDiscoverEvent {
    pub cwd: PathBuf,
    pub reason: SessionReason,
    pub scoped_entries: bool,
}
/// Fired by manual compaction (`/compact`, RPC, `ctx.compact()`) when native preparation finds nothing to
/// summarize, so `session_before_compact` cannot fire. An extension that owns compaction returns a `compaction`
/// to serve the request; with no result the native "Already compacted" / "Nothing to compact" refusal stands.
/// Additive: `session_before_compact` is unchanged (senpi#3354).
#[derive(Clone, Debug)]
pub struct SessionCompactRequestedEvent {
    /// `"manual"` for `/compact` and RPC, `"extension"` for an extension's `ctx.compact()` (senpi#3354).
    pub reason: &'static str,
    /// The compaction request this event serves; `compaction_start` and `compaction_end` carry the same id.
    pub request_id: String,
    /// Why native preparation produced nothing: `"already-compacted"` or `"too-small"`.
    pub native_outcome: &'static str,
    pub branch_entries: Vec<SessionEntry>,
    pub custom_instructions: Option<String>,
    /// Aborted when the compaction is aborted or superseded; an owner stops its own summarization on it.
    pub signal: AbortSignal,
}

#[derive(Clone, Debug)]
pub struct SessionBeforeCompactEvent {
    pub reason: CompactionReason,
    pub will_retry: bool,
    pub request_id: String,
    pub preparation: CompactionPreparation,
    pub branch_entries: Vec<SessionEntry>,
    pub custom_instructions: Option<String>,
    pub signal: AbortSignal,
}
#[derive(Clone, Debug)]
pub enum SessionCompactEvent {
    Accepted {
        reason: CompactionReason,
        request_id: String,
        compaction_entry: SessionEntry,
        from_extension: bool,
        will_retry: bool,
    },
    Rejected {
        reason: CompactionReason,
        request_id: String,
        rejection_cause: CompactionRejectionCause,
    },
}

/// Every event accepted by types.ts has a native discriminant. JSON is retained only for
/// payloads whose upstream contracts are open records or owned by a subsequent session port.
/// senpi `ContextEvent.source`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContextEventSource {
    #[default]
    Agent,
    Projection,
}

/// Computes the entry stamps of the messages a Context event started with.
pub type ContextEntryIdSource = Arc<dyn Fn(&[AgentMessage]) -> Vec<Option<String>> + Send + Sync>;

/// senpi's request-local `SESSION_CONTEXT_ENTRY_ID` stamps of a Context event, computed on the
/// first read instead of at dispatch.
///
/// A handler that replaces the messages drops the stamp of every position whose message changed;
/// until a read, the superseded message lists are kept, and the first read replays those steps
/// over the stamps of the original messages. A read therefore sees the stamps an eager stamp
/// would have at that point.
///
/// The original messages are the ones pinned by [`ContextEntryIds::set_original`] at dispatch.
/// A handler may also edit the messages in place, which records no replacement; without a pin
/// the first superseded list (or, with no replacement, the current messages) stands in for the
/// original, so the dispatcher pins it whenever a handler may mutate the messages.
// PERF-DIVERGENCE(senpi agent-session.ts): upstream stamps each message in O(1) through a WeakMap;
// the native stamp rebuilds the session context, so it is computed only when a handler reads it.
#[derive(Clone, Default)]
pub struct ContextEntryIds {
    source: Option<ContextEntryIdSource>,
    original: Option<Arc<Vec<AgentMessage>>>,
    superseded: Vec<Vec<AgentMessage>>,
    resolved: std::sync::OnceLock<Vec<Option<String>>>,
}

impl ContextEntryIds {
    /// Stamps computed by `source` from the event's original messages on the first read.
    pub fn lazy(source: ContextEntryIdSource) -> Self {
        Self {
            source: Some(source),
            ..Self::default()
        }
    }

    /// Fixed stamps, index-aligned with the event's original messages; missing positions are
    /// unstamped.
    pub fn new(entry_ids: Vec<Option<String>>) -> Self {
        Self::lazy(Arc::new(move |_: &[AgentMessage]| entry_ids.clone()))
    }

    /// Pins the messages the event was dispatched with, so the stamps are computed over them even
    /// after a handler edited the messages in place.
    pub fn set_original(&mut self, original: Arc<Vec<AgentMessage>>) {
        self.original = Some(original);
    }

    /// The stamps aligned with `messages`, which must be the event's current messages.
    pub fn get(&self, messages: &[AgentMessage]) -> &[Option<String>] {
        self.resolved.get_or_init(|| {
            let original = self
                .original
                .as_deref()
                .or_else(|| self.superseded.first())
                .map_or(messages, Vec::as_slice);
            let mut entry_ids = self
                .source
                .as_ref()
                .map_or_else(Vec::new, |source| source(original));
            entry_ids.resize(original.len(), None);
            for (index, previous) in self.superseded.iter().enumerate() {
                let next = self
                    .superseded
                    .get(index + 1)
                    .map_or(messages, Vec::as_slice);
                entry_ids = realign_context_entry_ids(previous, &entry_ids, next);
            }
            entry_ids
        })
    }

    /// Records that a handler replaced `previous` with `next`. The replaced lists are kept only
    /// while a source still has to be replayed over them.
    pub fn replace(&mut self, previous: Vec<AgentMessage>, next: &[AgentMessage]) {
        match self.resolved.get_mut() {
            Some(entry_ids) => {
                *entry_ids = realign_context_entry_ids(&previous, entry_ids, next);
                self.superseded = Vec::new();
            }
            None if self.source.is_some() => self.superseded.push(previous),
            None => {}
        }
    }
}

impl fmt::Debug for ContextEntryIds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContextEntryIds")
            .field("has_source", &self.source.is_some())
            .field("has_original", &self.original.is_some())
            .field("superseded", &self.superseded.len())
            .field("resolved", &self.resolved.get())
            .finish()
    }
}

/// A stamp survives a replacement only where the message at its position is unchanged.
fn realign_context_entry_ids(
    previous: &[AgentMessage],
    entry_ids: &[Option<String>],
    next: &[AgentMessage],
) -> Vec<Option<String>> {
    next.iter()
        .enumerate()
        .map(|(index, message)| {
            entry_ids
                .get(index)
                .cloned()
                .flatten()
                .filter(|_| previous.get(index) == Some(message))
        })
        .collect()
}

/// senpi `AutoRetryStartEvent.kind`: the provider named a rate or usage limit, or another failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoRetryWaitKind {
    RateLimit,
    Retry,
}

/// senpi `AgentSettledEvent.fallbackExhausted` (senpi#3709): a run settled after its fallback ladder ran out on a
/// limit. `resume_at` (epoch ms) is the soonest future reset the run named, or the latest past reset when every
/// collected reset had passed; `None` when no reset was collected. Outage-only exhaustion is not reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FallbackExhausted {
    pub resume_at: Option<i64>,
}
#[derive(Clone, Debug)]
pub enum ExtensionEvent {
    ProjectTrust {
        cwd: PathBuf,
    },
    ResourcesDiscover(ResourcesDiscoverEvent),
    SessionStart(SessionStartEvent),
    SessionInfoChanged {
        name: Option<String>,
    },
    SessionParked,
    SessionResumed,
    SessionBeforeSwitch {
        reason: SessionReason,
        target_session_file: Option<String>,
    },
    /// An announced new/resume switch left the session that received the before event in place.
    SessionSwitchFailed {
        reason: SessionReason,
        target_session_file: Option<String>,
        cancelled: bool,
        error_message: Option<String>,
    },
    SessionBeforeFork {
        entry_id: String,
        position: ForkPosition,
    },
    SessionBeforeReload,
    SessionBeforeCompact(SessionBeforeCompactEvent),
    SessionCompactRequested(SessionCompactRequestedEvent),
    SessionCompact(SessionCompactEvent),
    SessionCompactFailed {
        reason: CompactionReason,
        error_message: Option<String>,
        aborted: bool,
        will_retry: bool,
        from_extension: bool,
    },
    SessionShutdown(SessionShutdownEvent),
    /// `session_stop` (senpi#7084): every owner ends its work for good; the answers are the dispatch's
    /// outcome, not part of the event.
    SessionStop(SessionStopEvent),
    /// An abort outside a running turn (retry backoff, compaction, queued continuation). A user
    /// abort leaves `abort_source`/`abort_cause` absent; a host shutdown carries system provenance.
    SessionAbort {
        abort_source: Option<AbortSource>,
        abort_cause: Option<HostShutdownCause>,
    },
    SessionMoveExport {
        move_id: String,
        dir: PathBuf,
        signal: AbortSignal,
    },
    SessionMoveImport {
        move_id: String,
        dir: PathBuf,
        redelivered: bool,
        signal: AbortSignal,
    },
    SessionHoldChanged {
        change: String,
        pause_seq: u64,
        holds: Vec<JsonValue>,
    },
    SessionExtensionsRemoved {
        reason: SessionReason,
        removed: Vec<ExtensionIdentity>,
    },
    SessionBeforeTree {
        preparation: TreePreparation,
        signal: AbortSignal,
    },
    SessionTree {
        new_leaf_id: Option<String>,
        old_leaf_id: Option<String>,
        summary_entry: Option<SessionEntry>,
        from_extension: Option<bool>,
    },
    /// `entry_ids` is senpi's request-local `SESSION_CONTEXT_ENTRY_ID` stamp as a typed side
    /// channel: `entry_ids.get(messages)` is index-aligned with `messages`, `Some(id)` for a message
    /// projected from that session entry. It is never written into message JSON.
    Context {
        messages: Vec<AgentMessage>,
        entry_ids: ContextEntryIds,
        /// senpi `ContextEvent.source`: a prepared projection may not advance live agent state.
        source: ContextEventSource,
    },
    /// Fired before a provider request is sent. Can replace the payload, or refuse the request by
    /// returning a `ProviderRequestRefusedError` failure: the request is not sent and the call fails
    /// with that error.
    BeforeProviderRequest {
        payload: JsonValue,
        model: Option<Model>,
        headers: Option<BTreeMap<String, Option<String>>>,
    },
    BeforeProviderHeaders {
        headers: BTreeMap<String, Option<String>>,
    },
    AfterProviderResponse {
        status: u16,
        headers: BTreeMap<String, String>,
    },
    BeforeAgentStart(BeforeAgentStartEvent),
    AgentStart,
    AgentEnd {
        messages: Vec<AgentMessage>,
        aborted: Option<bool>,
        will_retry: Option<bool>,
        abort_source: Option<AbortSource>,
    },
    /// `fallbackExhausted` is present when every fallback rung of the run failed and at least one failure
    /// was limit-shaped (senpi#3709).
    AgentSettled {
        fallback_exhausted: Option<FallbackExhausted>,
    },
    /// The run waits before it tries the provider again (senpi#8791): how long, which attempt, and whether the
    /// provider named a rate or usage limit (`rate_limit`) or another failure (`retry`). Never the provider's words.
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        kind: AutoRetryWaitKind,
    },
    /// The wait an `auto_retry_start` announced is over: the retry ran (`success`) or was given up.
    AutoRetryEnd {
        success: bool,
        attempt: u32,
    },
    UiPromptStart {
        kind: UiPromptKind,
        title: Option<String>,
    },
    UiPromptEnd {
        kind: UiPromptKind,
        title: Option<String>,
    },
    TurnStart {
        turn_index: u64,
        timestamp: u64,
    },
    TurnEnd {
        turn_index: u64,
        message: AgentMessage,
        tool_results: Vec<maho_ai::types::ToolResultMessage>,
    },
    MessageStart {
        message: AgentMessage,
    },
    MessageUpdate {
        message: AgentMessage,
        assistant_message_event: JsonValue,
    },
    MessageEnd {
        message: AgentMessage,
    },
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: JsonValue,
        parent_tool_call_id: Option<String>,
    },
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        args: JsonValue,
        partial_result: JsonValue,
        parent_tool_call_id: Option<String>,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: JsonValue,
        is_error: bool,
        parent_tool_call_id: Option<String>,
    },
    ModelSelect(ModelSelectEvent),
    SystemPromptChange {
        system_prompt: String,
        previous_system_prompt: String,
        system_prompt_name: Option<String>,
        model: Model,
        previous_model: Option<Model>,
    },
    ThinkingLevelSelect {
        level: ModelThinkingLevel,
        previous_level: ModelThinkingLevel,
    },
    ToolCall(ToolCallEvent),
    ToolResult(ToolResultEvent),
    UserBash {
        command: String,
        exclude_from_context: bool,
        cwd: PathBuf,
    },
    Input(InputEvent),
    InputDisposition {
        input_id: String,
        disposition: InputDisposition,
    },
    ProviderStreamEvent {
        provider: String,
        api: String,
        model: String,
        data: JsonValue,
    },
    /// senpi `provider_login_start` (senpi#4438): awaited before a registered provider's OAuth login
    /// runs, so an extension that pins an external CLI binary can prepare it. `signal` is the login's
    /// abort signal and `progress` feeds the login UI's single progress line.
    ProviderLoginStart(ProviderLoginStartEvent),
    AgentBeforeSettle {
        entries: Vec<JsonValue>,
        should_continue: bool,
        context: JsonValue,
    },
    /// senpi `SessionControlWakeEvent`: `reason` is the batch's highest-priority reason, `reasons`
    /// every reason it covers; `delivery_ids` are the deliveries a `wake` command named.
    SessionControlWake {
        reason: String,
        reasons: Vec<String>,
        delivery_ids: Option<Vec<String>>,
    },
    ToolActivated {
        tool_names: Vec<String>,
    },
    /// senpi `ExternalMessageAdmittedEvent` (senpi#7610): a delivery another session sent was admitted into this
    /// runtime (started, queued, steered or held), emitted at admission, before any turn takes it. Once per delivery
    /// id, never for a refused delivery. It carries only the delivery's id and the text the model will read.
    ExternalMessageAdmitted {
        delivery_id: String,
        text: String,
    },
    /// Sources released by real input or an explicit Resume; handlers revalidate current state.
    HeldWakesReleased {
        sources: BTreeMap<String, u32>,
    },
}
impl ExtensionEvent {
    pub const fn kind(&self) -> EventKind {
        match self {
            Self::ProjectTrust { .. } => EventKind::ProjectTrust,
            Self::ResourcesDiscover(_) => EventKind::ResourcesDiscover,
            Self::SessionStart(_) => EventKind::SessionStart,
            Self::SessionInfoChanged { .. } => EventKind::SessionInfoChanged,
            Self::SessionParked => EventKind::SessionParked,
            Self::SessionResumed => EventKind::SessionResumed,
            Self::SessionBeforeSwitch { .. } => EventKind::SessionBeforeSwitch,
            Self::SessionSwitchFailed { .. } => EventKind::SessionSwitchFailed,
            Self::SessionBeforeFork { .. } => EventKind::SessionBeforeFork,
            Self::SessionBeforeReload => EventKind::SessionBeforeReload,
            Self::SessionBeforeCompact(_) => EventKind::SessionBeforeCompact,
            Self::SessionCompactRequested(_) => EventKind::SessionCompactRequested,
            Self::SessionCompact(_) => EventKind::SessionCompact,
            Self::SessionCompactFailed { .. } => EventKind::SessionCompactFailed,
            Self::SessionShutdown(_) => EventKind::SessionShutdown,
            Self::SessionStop(_) => EventKind::SessionStop,
            Self::SessionAbort { .. } => EventKind::SessionAbort,
            Self::SessionMoveExport { .. } => EventKind::SessionMoveExport,
            Self::SessionMoveImport { .. } => EventKind::SessionMoveImport,
            Self::SessionHoldChanged { .. } => EventKind::SessionHoldChanged,
            Self::SessionExtensionsRemoved { .. } => EventKind::SessionExtensionsRemoved,
            Self::SessionBeforeTree { .. } => EventKind::SessionBeforeTree,
            Self::SessionTree { .. } => EventKind::SessionTree,
            Self::Context { .. } => EventKind::Context,
            Self::BeforeProviderRequest { .. } => EventKind::BeforeProviderRequest,
            Self::BeforeProviderHeaders { .. } => EventKind::BeforeProviderHeaders,
            Self::AfterProviderResponse { .. } => EventKind::AfterProviderResponse,
            Self::BeforeAgentStart(_) => EventKind::BeforeAgentStart,
            Self::AgentStart => EventKind::AgentStart,
            Self::AgentEnd { .. } => EventKind::AgentEnd,
            Self::AgentSettled { .. } => EventKind::AgentSettled,
            Self::AutoRetryStart { .. } => EventKind::AutoRetryStart,
            Self::AutoRetryEnd { .. } => EventKind::AutoRetryEnd,
            Self::UiPromptStart { .. } => EventKind::UiPromptStart,
            Self::UiPromptEnd { .. } => EventKind::UiPromptEnd,
            Self::TurnStart { .. } => EventKind::TurnStart,
            Self::TurnEnd { .. } => EventKind::TurnEnd,
            Self::MessageStart { .. } => EventKind::MessageStart,
            Self::MessageUpdate { .. } => EventKind::MessageUpdate,
            Self::MessageEnd { .. } => EventKind::MessageEnd,
            Self::ToolExecutionStart { .. } => EventKind::ToolExecutionStart,
            Self::ToolExecutionUpdate { .. } => EventKind::ToolExecutionUpdate,
            Self::ToolExecutionEnd { .. } => EventKind::ToolExecutionEnd,
            Self::ModelSelect(_) => EventKind::ModelSelect,
            Self::SystemPromptChange { .. } => EventKind::SystemPromptChange,
            Self::ThinkingLevelSelect { .. } => EventKind::ThinkingLevelSelect,
            Self::ToolCall(_) => EventKind::ToolCall,
            Self::ToolResult(_) => EventKind::ToolResult,
            Self::UserBash { .. } => EventKind::UserBash,
            Self::Input(_) => EventKind::Input,
            Self::InputDisposition { .. } => EventKind::InputDisposition,
            Self::ProviderStreamEvent { .. } => EventKind::ProviderStreamEvent,
            Self::ProviderLoginStart(_) => EventKind::ProviderLoginStart,
            Self::AgentBeforeSettle { .. } => EventKind::AgentBeforeSettle,
            Self::SessionControlWake { .. } => EventKind::SessionControlWake,
            Self::ExternalMessageAdmitted { .. } => EventKind::ExternalMessageAdmitted,
            Self::ToolActivated { .. } => EventKind::ToolActivated,
            Self::HeldWakesReleased { .. } => EventKind::HeldWakesReleased,
        }
    }
}
#[derive(Clone)]
pub struct ProviderLoginProgress(Arc<dyn Fn(&str) + Send + Sync>);
impl ProviderLoginProgress {
    pub fn new(callback: Arc<dyn Fn(&str) + Send + Sync>) -> Self {
        Self(callback)
    }
    pub fn report(&self, message: &str) {
        (self.0)(message);
    }
}
impl fmt::Debug for ProviderLoginProgress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ProviderLoginProgress")
    }
}
#[derive(Clone, Debug)]
pub struct ProviderLoginStartEvent {
    pub provider: String,
    pub signal: maho_ai::utils::abort::AbortSignal,
    pub progress: ProviderLoginProgress,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkPosition {
    Before,
    At,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbortSource {
    User,
    System,
    Provider,
}

/// senpi `HostShutdownCause` (`{ kind: "host_shutdown" }`): the RPC host stopped between turns,
/// interrupting idle compaction or queued work. Extensions use it to avoid marking the
/// interruption as a user Stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostShutdownCause {
    HostShutdown,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiPromptKind {
    Select,
    Confirm,
    Input,
    Editor,
    Custom,
    Question,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiPromptReason {
    UiPrompt,
}
impl UiPromptReason {
    pub const fn as_str(self) -> &'static str {
        "ui_prompt"
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemPromptChangeSource {
    ModelSelect,
}
impl SystemPromptChangeSource {
    pub const fn as_str(self) -> &'static str {
        "model_select"
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiPromptStartEvent {
    pub reason: UiPromptReason,
    pub kind: UiPromptKind,
    pub title: Option<String>,
}
pub type UiPromptEndEvent = UiPromptStartEvent;
#[derive(Clone, Debug, PartialEq)]
pub struct SystemPromptChangeEvent {
    pub system_prompt: String,
    pub previous_system_prompt: String,
    pub system_prompt_name: Option<String>,
    pub model: Model,
    pub previous_model: Option<Model>,
    pub source: SystemPromptChangeSource,
}
impl ExtensionEvent {
    pub fn ui_prompt_start_event(&self) -> Option<UiPromptStartEvent> {
        match self {
            Self::UiPromptStart { kind, title } => Some(UiPromptStartEvent {
                reason: UiPromptReason::UiPrompt,
                kind: *kind,
                title: title.clone(),
            }),
            _ => None,
        }
    }
    pub fn ui_prompt_end_event(&self) -> Option<UiPromptEndEvent> {
        match self {
            Self::UiPromptEnd { kind, title } => Some(UiPromptEndEvent {
                reason: UiPromptReason::UiPrompt,
                kind: *kind,
                title: title.clone(),
            }),
            _ => None,
        }
    }
    pub fn system_prompt_change_event(&self) -> Option<SystemPromptChangeEvent> {
        match self {
            Self::SystemPromptChange {
                system_prompt,
                previous_system_prompt,
                system_prompt_name,
                model,
                previous_model,
            } => Some(SystemPromptChangeEvent {
                system_prompt: system_prompt.clone(),
                previous_system_prompt: previous_system_prompt.clone(),
                system_prompt_name: system_prompt_name.clone(),
                model: model.clone(),
                previous_model: previous_model.clone(),
                source: SystemPromptChangeSource::ModelSelect,
            }),
            _ => None,
        }
    }
    pub const fn ui_prompt_reason(&self) -> Option<UiPromptReason> {
        match self {
            Self::UiPromptStart { .. } | Self::UiPromptEnd { .. } => Some(UiPromptReason::UiPrompt),
            _ => None,
        }
    }
    pub const fn system_prompt_change_source(&self) -> Option<SystemPromptChangeSource> {
        match self {
            Self::SystemPromptChange { .. } => Some(SystemPromptChangeSource::ModelSelect),
            _ => None,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputDisposition {
    Handled,
    Queued,
    Started,
    Rejected,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionIdentity {
    pub path: String,
    pub resolved_path: String,
}
#[derive(Clone, Debug)]
pub struct TreePreparation {
    pub target_id: String,
    pub old_leaf_id: Option<String>,
    pub common_ancestor_id: Option<String>,
    pub entries_to_summarize: Vec<SessionEntry>,
    pub user_wants_summary: bool,
    pub custom_instructions: Option<String>,
    pub replace_instructions: Option<bool>,
    pub label: Option<String>,
}
pub enum EventResult {
    None,
    Boundary(BoundaryResult),
    ProjectTrust(ProjectTrustEventResult),
    ResourcesDiscover(ResourcesDiscoverResult),
    SessionBefore(SessionBeforeEventResult),
    Context {
        messages: Option<Vec<AgentMessage>>,
    },
    ProviderPayload(JsonValue),
    BeforeAgentStart(BeforeAgentStartEventResult),
    /// `BeforeAgentStart` whose `message` carries `placement` (senpi `message.placement`); a separate
    /// variant so existing struct-literal results keep compiling.
    BeforeAgentStartPlaced(BeforeAgentStartEventResult, BeforeAgentStartPlacement),
    ModelSelect(ModelSelectEventResult),
    MessageEnd {
        message: Option<AgentMessage>,
    },
    ToolCall(ToolCallEventResult),
    ToolResult(ToolResultEventResult),
    UserBash {
        operations: Option<Arc<dyn maho_tools::bash::BashOperations>>,
        result: Option<maho_tools::bash_executor::BashResult>,
    },
    Input(InputEventResult),
    /// A `session_stop` handler's answer (senpi#7084): the work it stopped and the part it could not stop
    /// (`SessionStopOwnerAnswer::failed`, listed under its owner in the report). A handler that stops nothing
    /// returns `None`; one that errors, hangs or overruns the budget is reported by the host as that owner's failure.
    SessionStop(SessionStopOwnerAnswer),
}
pub type ExtensionHandler = Arc<
    dyn for<'a> Fn(&'a mut ExtensionEvent, &'a ExtensionContext) -> ExtensionFuture<'a, EventResult>
        + Send
        + Sync,
>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct McpServerDeclaration {
    pub transport: Option<McpTransport>,
    pub url: Option<String>,
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub env: Option<BTreeMap<String, String>>,
    pub cwd: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    pub auth: Option<McpAuth>,
    pub bearer_token_env: Option<String>,
    pub oauth: Option<McpOAuth>,
    pub enabled: Option<bool>,
    pub lifecycle: Option<McpLifecycle>,
    pub idle_timeout_min: Option<f64>,
    pub request_timeout_ms: Option<f64>,
    pub connect_timeout_ms: Option<f64>,
    pub startup_timeout_ms: Option<f64>,
    pub include_tools: Option<Vec<String>>,
    pub exclude_tools: Option<Vec<String>>,
    pub direct_tools: Option<McpDirectTools>,
    pub exposure: Option<McpExposure>,
    pub log_level: Option<McpLogLevel>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpTransport {
    Stdio,
    Http,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpAuth {
    Bearer,
    OAuth,
    Disabled,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpLifecycle {
    Lazy,
    Eager,
    KeepAlive,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpExposure {
    Auto,
    Direct,
    Search,
    Proxy,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpLogLevel {
    Debug,
    Info,
    Notice,
    Warning,
    Error,
    Critical,
    Alert,
    Emergency,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpDirectTools {
    Enabled(bool),
    Names(Vec<String>),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthFlow {
    Code,
    ClientCredentials,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpOAuth {
    pub client_id: Option<String>,
    pub callback_port: Option<u16>,
    pub scopes: Option<Vec<String>>,
    pub client_metadata_url: Option<String>,
    /// `oauth.authServerMetadataUrl`: an authorization server metadata document used instead of discovery.
    pub auth_server_metadata_url: Option<String>,
    pub flow: Option<OAuthFlow>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct RegisteredMcpServerDeclaration {
    pub name: String,
    pub config: McpServerDeclaration,
    pub extension_path: String,
    pub registration_cwd: PathBuf,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlagValue {
    Boolean(bool),
    String(String),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlagType {
    Boolean { default: Option<bool> },
    String { default: Option<String> },
}
#[derive(Clone, Debug)]
pub struct ExtensionFlag {
    pub name: String,
    pub description: Option<String>,
    pub kind: FlagType,
    pub extension_path: String,
    /// Accepted on the command line but never listed: no `--help` entry, no completion, no
    /// conflict diagnostic, no held-session refusal. The value still reaches the extension.
    pub hidden: bool,
}
pub type CommandHandler =
    Arc<dyn for<'a> Fn(&'a str, &'a ExtensionContext) -> ExtensionFuture<'a, ()> + Send + Sync>;
pub type CommandArgumentCompletions = Arc<
    dyn for<'a> Fn(
            &'a str,
        )
            -> ExtensionFuture<'a, Option<Vec<maho_tui::autocomplete::AutocompleteItem>>>
        + Send
        + Sync,
>;
pub type CommandContextHandler = Arc<
    dyn for<'a> Fn(&'a str, &'a ExtensionCommandContext) -> ExtensionFuture<'a, ()> + Send + Sync,
>;
#[derive(Clone, Debug, Default)]
pub struct ExtensionTreeNavigationOptions {
    pub summarize: Option<bool>,
    pub custom_instructions: Option<String>,
    pub replace_instructions: Option<bool>,
    pub label: Option<String>,
    pub expected_leaf_id: Option<String>,
}
#[derive(Clone, Debug, Default)]
pub struct EditMessageOptions {
    pub summarize: Option<bool>,
    pub custom_instructions: Option<String>,
    pub expected_leaf_id: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionNavigationResult {
    pub cancelled: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditMessageResult {
    pub cancelled: bool,
    pub unchanged: Option<bool>,
    pub entry_id: Option<String>,
}
pub type WithSession =
    Arc<dyn for<'a> Fn(&'a ReplacedSessionContext) -> ExtensionFuture<'a, ()> + Send + Sync>;
pub type SessionSetup =
    Arc<dyn for<'a> Fn(&'a dyn SessionManager) -> ExtensionFuture<'a, ()> + Send + Sync>;
#[derive(Clone, Default)]
pub struct NewSessionOptions {
    pub parent_session: Option<String>,
    pub setup: Option<SessionSetup>,
    pub with_session: Option<WithSession>,
}
#[derive(Clone, Default)]
pub struct ForkOptions {
    pub position: Option<ForkPosition>,
    pub with_session: Option<WithSession>,
}
#[derive(Clone, Default)]
pub struct SwitchSessionOptions {
    pub with_session: Option<WithSession>,
}
pub trait ExtensionCommandContextActions: Send + Sync {
    fn wait_for_idle(&self) -> ExtensionFuture<'_, ()>;
    fn new_session(
        &self,
        options: NewSessionOptions,
    ) -> ExtensionFuture<'_, SessionNavigationResult>;
    fn fork<'a>(
        &'a self,
        entry_id: &'a str,
        options: ForkOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult>;
    fn navigate_tree<'a>(
        &'a self,
        target_id: &'a str,
        options: ExtensionTreeNavigationOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult>;
    fn edit_assistant_message<'a>(
        &'a self,
        entry_id: &'a str,
        text: &'a str,
        options: EditMessageOptions,
    ) -> ExtensionFuture<'a, EditMessageResult>;
    fn edit_user_message<'a>(
        &'a self,
        entry_id: &'a str,
        text: &'a str,
        options: EditMessageOptions,
    ) -> ExtensionFuture<'a, EditMessageResult>;
    fn switch_session<'a>(
        &'a self,
        path: &'a str,
        options: SwitchSessionOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult>;
    fn reload(&self) -> ExtensionFuture<'_, ()>;
    /// Re-reads only the model catalog and answers whether it was re-read in place. The default falls
    /// back to a full [`Self::reload`].
    fn reload_models(&self) -> ExtensionFuture<'_, bool> {
        Box::pin(async move { self.reload().await.map(|()| false) })
    }
}
#[derive(Clone)]
pub struct ExtensionCommandContext {
    pub context: ExtensionContext,
    pub actions: Arc<dyn ExtensionCommandContextActions>,
    pub runtime: ExtensionRuntime,
}
impl std::ops::Deref for ExtensionCommandContext {
    type Target = ExtensionContext;
    fn deref(&self) -> &Self::Target {
        &self.context
    }
}
impl ExtensionCommandContext {
    pub async fn wait_for_idle(&self) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        self.actions.wait_for_idle().await?;
        self.runtime.assert_active()
    }
    pub async fn new_session(
        &self,
        options: NewSessionOptions,
    ) -> Result<SessionNavigationResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        self.actions.new_session(options).await
    }
    pub async fn fork(
        &self,
        entry_id: &str,
        options: ForkOptions,
    ) -> Result<SessionNavigationResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        self.actions.fork(entry_id, options).await
    }
    pub async fn navigate_tree(
        &self,
        target_id: &str,
        options: ExtensionTreeNavigationOptions,
    ) -> Result<SessionNavigationResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        let result = self.actions.navigate_tree(target_id, options).await?;
        self.runtime.assert_active()?;
        Ok(result)
    }
    pub async fn edit_assistant_message(
        &self,
        entry_id: &str,
        text: &str,
        options: EditMessageOptions,
    ) -> Result<EditMessageResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        let result = self
            .actions
            .edit_assistant_message(entry_id, text, options)
            .await?;
        self.runtime.assert_active()?;
        Ok(result)
    }
    pub async fn edit_user_message(
        &self,
        entry_id: &str,
        text: &str,
        options: EditMessageOptions,
    ) -> Result<EditMessageResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        let result = self
            .actions
            .edit_user_message(entry_id, text, options)
            .await?;
        self.runtime.assert_active()?;
        Ok(result)
    }
    pub async fn switch_session(
        &self,
        path: &str,
        options: SwitchSessionOptions,
    ) -> Result<SessionNavigationResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        self.actions.switch_session(path, options).await
    }
    pub async fn reload(&self) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        self.actions.reload().await
    }
    pub async fn reload_models(&self) -> Result<bool, ExtensionFailure> {
        self.runtime.assert_active()?;
        self.actions.reload_models().await
    }
}
#[derive(Clone)]
pub struct ReplacedSessionContext {
    pub context: ExtensionCommandContext,
    pub message_actions: Arc<dyn ExtensionActions>,
}
impl std::ops::Deref for ReplacedSessionContext {
    type Target = ExtensionCommandContext;
    fn deref(&self) -> &Self::Target {
        &self.context
    }
}
impl ReplacedSessionContext {
    pub async fn send_message(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        self.context.runtime.assert_active()?;
        self.message_actions.send_message(message, options)
    }
    pub async fn send_user_message(
        &self,
        content: UserMessageContent,
        options: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        self.context.runtime.assert_active()?;
        self.message_actions.send_user_message(content, options)
    }
}
#[derive(Clone)]
pub struct RegisteredCommand {
    pub name: String,
    pub source_info: SourceInfo,
    pub description: Option<String>,
    pub argument_hint: Option<String>,
    pub handler: CommandHandler,
}
#[derive(Clone)]
pub struct ResolvedCommand {
    pub command: RegisteredCommand,
    pub invocation_name: String,
}
#[derive(Clone)]
pub struct RegisteredTool {
    pub definition: ToolDefinition,
    pub source_info: SourceInfo,
}
#[derive(Clone, Debug)]
pub struct ToolInfo {
    pub name: String,
    pub label: String,
    pub description: String,
    pub parameters: JsonValue,
    pub prompt_guidelines: Option<Vec<String>>,
    pub source_info: SourceInfo,
    pub exposure: ToolExposure,
    pub search_text: Option<String>,
    pub search_keywords: Vec<String>,
    pub search_group: Option<String>,
    pub allow_lazy_activation: bool,
    pub kernel_prelude: Option<maho_tools::KernelPrelude>,
    /// True while the session routes the tool through `eval` only (senpi#6886): it is withheld from the model's
    /// direct tool list and reached as `tool.<name>(...)` inside a cell. False when nothing withholds it.
    pub eval_only: bool,
}
pub fn normalize_tool_exposure(tool: &ToolDefinition, source_info: SourceInfo) -> ToolInfo {
    let exposure = tool.exposure.unwrap_or(ToolExposure::Direct);
    ToolInfo {
        name: tool.name.clone(),
        label: tool.label.clone(),
        description: tool.description.clone(),
        parameters: tool.parameters.clone(),
        prompt_guidelines: tool.prompt_guidelines.clone(),
        source_info,
        exposure,
        search_text: if exposure == ToolExposure::Search {
            tool.search_text.clone()
        } else {
            None
        },
        search_keywords: tool.search_keywords.clone().unwrap_or_default(),
        search_group: tool.search_group.clone(),
        allow_lazy_activation: tool.allow_lazy_activation != Some(false),
        kernel_prelude: tool.kernel_prelude.clone(),
        eval_only: false,
    }
}
/// senpi `ToolSearchCatalogEntry.source` (senpi#9784): where a discoverable tool comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolSearchCatalogSource {
    Mcp,
    Extension,
}
/// senpi `ToolSearchCatalogEntry` (senpi#9784): a read-only snapshot of a discoverable entry in the session's
/// `tool_search` catalog.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSearchCatalogEntry {
    pub name: String,
    pub label: String,
    pub source: ToolSearchCatalogSource,
    pub group: String,
    pub owner_label: String,
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}
#[derive(Clone, Debug, Default)]
pub struct MessageRenderOptions {
    pub expanded: bool,
    pub output_pad: usize,
}
#[derive(Clone, Debug, Default)]
pub struct EntryRenderOptions {
    pub expanded: bool,
}
pub type MessageRenderer = Arc<
    dyn Fn(&CustomMessage, &MessageRenderOptions, &Theme) -> Option<Box<dyn Component>>
        + Send
        + Sync,
>;
pub type EntryRenderer = Arc<
    dyn Fn(&SessionEntry, &EntryRenderOptions, &Theme) -> Option<Box<dyn Component>> + Send + Sync,
>;
pub type EntryReplaces = Arc<dyn Fn(&SessionEntry, &SessionEntry) -> bool + Send + Sync>;
#[derive(Clone, Default)]
pub struct EntryRendererOptions {
    pub replaces: Option<EntryReplaces>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SessionKind {
    #[default]
    Interactive,
    Worker,
}
pub type SessionContext = BTreeMap<String, String>;
pub const EMPTY_SESSION_CONTEXT: SessionContext = BTreeMap::new();
pub const DEFAULT_EXTENSION_SESSION_PROFILE: ExtensionSessionProfile = ExtensionSessionProfile {
    shared_host_enabled: false,
    session_kind: SessionKind::Interactive,
    session_context: EMPTY_SESSION_CONTEXT,
};
#[derive(Clone, Debug, Default)]
pub struct ExtensionSessionProfile {
    pub shared_host_enabled: bool,
    pub session_kind: SessionKind,
    pub session_context: BTreeMap<String, String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliverAs {
    Steer,
    FollowUp,
    NextTurn,
    /// A delivery written without ever starting or adding a turn (senpi#7964).
    Notice,
}
#[derive(Clone, Debug, Default)]
pub struct SendMessageOptions {
    pub trigger_turn: bool,
    pub deliver_as: Option<DeliverAs>,
}

type MessageDeliveryCallback = Box<dyn FnOnce(Result<(), String>) + Send + 'static>;

#[derive(Default)]
struct MessageDeliveryState {
    outcome: Option<Result<(), String>>,
    callback: Option<MessageDeliveryCallback>,
}

/// Settles once when a `send_message` call is durably recorded in the session transcript or fails
/// (admission rejection, abort, queue clear, reload, or disposal). A dropped receipt resolves as
/// failed so a lost task or runtime can never leave a producer waiting forever.
#[derive(Clone, Default)]
pub struct MessageDeliveryReceipt {
    inner: Arc<Mutex<MessageDeliveryState>>,
}

impl MessageDeliveryReceipt {
    pub fn pending() -> Self {
        Self::default()
    }

    pub fn delivered() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MessageDeliveryState {
                outcome: Some(Ok(())),
                callback: None,
            })),
        }
    }

    pub fn failed(reason: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(MessageDeliveryState {
                outcome: Some(Err(reason.into())),
                callback: None,
            })),
        }
    }

    pub fn resolve_delivered(&self) {
        self.settle(Ok(()));
    }

    pub fn resolve_failed(&self, reason: impl Into<String>) {
        self.settle(Err(reason.into()));
    }

    pub fn outcome(&self) -> Option<Result<(), String>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .outcome
            .clone()
    }

    pub fn on_settled(&self, callback: impl FnOnce(Result<(), String>) + Send + 'static) {
        let mut callback = Some(callback);
        let settled = {
            let mut state = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match state.outcome.clone() {
                Some(outcome) => Some(outcome),
                None => {
                    let previous = state.callback.take();
                    let next = callback.take();
                    state.callback = Some(Box::new(move |outcome: Result<(), String>| {
                        if let Some(previous) = previous {
                            previous(outcome.clone());
                        }
                        if let Some(next) = next {
                            next(outcome);
                        }
                    }));
                    None
                }
            }
        };
        if let Some(outcome) = settled
            && let Some(callback) = callback
        {
            callback(outcome);
        }
    }

    fn settle(&self, outcome: Result<(), String>) {
        let callback = {
            let mut state = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.outcome.is_some() {
                return;
            }
            state.outcome = Some(outcome.clone());
            state.callback.take()
        };
        if let Some(callback) = callback {
            callback(outcome);
        }
    }
}

/// Drops with `"custom message delivery dropped before settlement"` unless `disarm` was called.
pub struct MessageDeliveryGuard {
    receipt: Option<MessageDeliveryReceipt>,
    reason: &'static str,
}

impl MessageDeliveryGuard {
    pub fn new(receipt: MessageDeliveryReceipt, reason: &'static str) -> Self {
        Self {
            receipt: Some(receipt),
            reason,
        }
    }

    pub fn disarm(&mut self) {
        self.receipt = None;
    }
}

impl Drop for MessageDeliveryGuard {
    fn drop(&mut self) {
        if let Some(receipt) = self.receipt.take() {
            receipt.resolve_failed(self.reason);
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct SendUserMessageOptions {
    pub deliver_as: Option<StreamingBehavior>,
    pub expand_prompt_templates: bool,
    /// If the message is queued, it goes ahead of the input already waiting, as an answer the agent asked for does
    /// (senpi#3785).
    pub ahead: bool,
    /// Optional JSON-serializable metadata persisted on the delivered user message
    /// (senpi#3888: an ask-user answer's origin).
    pub details: Option<JsonValue>,
}
#[derive(Clone, Debug)]
pub enum UserMessageContent {
    Text(String),
    Blocks(Vec<ToolContent>),
}
#[derive(Clone, Debug)]
pub struct SendMessageItem {
    pub item_id: String,
    pub producer: String,
    pub run_ref: Option<JsonValue>,
    pub content: Option<Vec<ToolContent>>,
    pub details: Option<JsonValue>,
}
#[derive(Clone, Debug)]
pub struct SendMessageReceipt {
    pub item_id: String,
    pub disposition: String,
    pub notice_id: Option<String>,
    pub entry_id: String,
}

pub trait ExtensionActions: Send + Sync {
    fn lifecycle(&self) -> Result<Arc<dyn crate::LifecycleApi>, ExtensionFailure> {
        Err(ExtensionFailure::new(
            "Extension lifecycle is not bound to a session",
        ))
    }
    fn send_itemized_message(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
        _items: Vec<SendMessageItem>,
    ) -> ExtensionFuture<'_, Option<Vec<SendMessageReceipt>>> {
        Box::pin(async move {
            self.send_message(message, options)?;
            Ok(None)
        })
    }
    fn arm_tool_barrier(&self, _spec: JsonValue) -> Result<(), ExtensionFailure> {
        Err(ExtensionFailure::new(
            "This runtime has no tool barrier (senpi#3717).",
        ))
    }
    fn release_tool_barrier(&self, _id: &str) -> Result<bool, ExtensionFailure> {
        Ok(false)
    }
    fn relocation_offered(&self) -> Result<bool, ExtensionFailure> {
        Ok(false)
    }
    fn relocation_targets(&self) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err(ExtensionFailure::new("Session relocation is not bound")) })
    }
    fn request_relocation(&self, _request: JsonValue) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err(ExtensionFailure::new("Session relocation is not bound")) })
    }

    fn send_message(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<(), ExtensionFailure>;
    /// Starts the turn that carries on the one a stream rule interrupted. It is that turn's own
    /// continuation, not an outside update, so a hold the turn already ran under does not keep it.
    fn continue_interrupted_turn(&self, message: CustomMessage) -> Result<(), ExtensionFailure> {
        self.send_message(
            message,
            SendMessageOptions {
                trigger_turn: true,
                deliver_as: None,
            },
        )
    }
    fn send_user_message(
        &self,
        content: UserMessageContent,
        options: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure>;
    fn append_entry(
        &self,
        custom_type: &str,
        data: Option<JsonValue>,
    ) -> Result<(), ExtensionFailure>;
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure>;
    /// Whether a tool by this name exists. Callers that only need presence must ask this instead
    /// of scanning `get_all_tools`, which materializes every definition (a per-turn cost measured at
    /// part of the post-Enter freeze on large sessions).
    fn has_tool(&self, name: &str) -> Result<bool, ExtensionFailure> {
        Ok(self.get_all_tools()?.iter().any(|tool| tool.name == name))
    }
    /// The session's tool exclusion entries (`--exclude-tools`: names and `prefix*` patterns). A
    /// session overrides it and a wrapper must forward it: delegated children inherit this list.
    fn excluded_tool_names(&self) -> Result<Vec<String>, ExtensionFailure> {
        Ok(Vec::new())
    }
    /// `send_user_message` with the origin captured at call admission.
    fn send_user_message_with_origin(
        &self,
        content: UserMessageContent,
        options: SendUserMessageOptions,
        _input_origin: InputOrigin,
    ) -> Result<(), ExtensionFailure> {
        self.send_user_message(content, options)
    }
    /// Host upload redactor; `None` when the host has none (nothing may then be uploaded).
    fn redact_for_upload(
        &self,
        _text: &str,
        _extra_literals: &[String],
    ) -> Option<UploadRedaction> {
        None
    }
    /// The running host version, when the host reports one.
    fn host_version(&self) -> Option<String> {
        None
    }
    fn get_subscription_limits(&self) -> Vec<AccountLimits> {
        Vec::new()
    }
    fn on_subscription_limits(
        &self,
        _listener: SubscriptionLimitsListener,
    ) -> Option<UiUnsubscribe> {
        None
    }
    /// `send_message` with a delivery receipt that settles only once the message is appended or dropped.
    fn send_message_with_receipt(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<MessageDeliveryReceipt, ExtensionFailure> {
        self.send_message(message, options)?;
        Ok(MessageDeliveryReceipt::delivered())
    }
}

/// Work a running tool did outside the tool pipeline, reported as the result of a call that never ran
/// (senpi#7232).
#[derive(Clone, Debug, PartialEq)]
pub struct ReportedToolResult {
    /// The tool the result stands for, for example `write`.
    pub tool_name: String,
    /// The arguments such a call would have carried; `tool_result` handlers read them as the event's input.
    pub input: JsonValue,
    pub content: Vec<ToolContent>,
    pub details: Option<JsonValue>,
    pub is_error: bool,
}

/// One `tool_result` handler that did not complete for a reported result (senpi#7232).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportedToolResultFailure {
    pub extension_path: String,
    pub error: String,
}

/// What `report_tool_result` ran and what the handlers answered (senpi#7232).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReportedToolResultOutcome {
    /// The id the event carried: `<calling id>/reported-<n>`.
    pub tool_call_id: String,
    /// What the handlers changed; `None` when none changed anything.
    pub result: Option<ToolResultEventResult>,
    /// Handlers that threw, timed out or were interrupted; the others still ran.
    pub failures: Vec<ReportedToolResultFailure>,
}

#[derive(Clone, Default)]
pub struct ExecuteToolOptions {
    pub signal: Option<maho_ai::utils::abort::AbortSignal>,
    pub on_update: Option<maho_agent::types::AgentToolUpdateCallback>,
    pub activate_inactive_tool: Option<bool>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecuteToolErrorCode {
    UnknownTool,
    InactiveTool,
    InvalidParams,
    Blocked,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecuteToolError {
    pub code: ExecuteToolErrorCode,
    pub tool_name: String,
    pub message: String,
    pub active_tools: Vec<String>,
}
impl fmt::Display for ExecuteToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ExecuteToolError {}
pub type ExecuteToolFuture<'a> = Pin<
    Box<
        dyn Future<Output = Result<maho_agent::types::AgentToolResult, ExecuteToolError>>
            + Send
            + 'a,
    >,
>;
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlashCommandInfo {
    pub name: String,
    pub description: Option<String>,
    pub argument_hint: Option<String>,
    pub source_info: Option<SourceInfo>,
}
#[derive(Clone, Debug, Default)]
pub struct ExecOptions {
    pub signal: Option<AbortSignal>,
    pub timeout_ms: Option<u64>,
    pub cwd: Option<PathBuf>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
    pub killed: bool,
}

/// Additive session actions keep the original ExtensionActions implementors source-compatible.
/// Hosts bind these separately; an unbound capability fails explicitly, never silently succeeds.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelocationTarget {
    pub name: String,
    pub online: bool,
    pub capacity: Option<String>,
    pub about_to_sleep: Option<bool>,
}
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum RelocationTargetsResult {
    Listed { targets: Vec<RelocationTarget> },
    Unavailable { reason: String, detail: String },
    Refused { reason: String, detail: String },
}
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum RelocationRequestResult {
    Scheduled {
        target: String,
        #[serde(rename = "moveId")]
        move_id: String,
    },
    Unavailable {
        reason: String,
        detail: String,
    },
    Refused {
        reason: String,
        detail: String,
    },
}
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RelocationRequest {
    pub target: String,
    pub reason: String,
}
pub trait ExtensionSessionActions: Send + Sync {
    fn relocation_offered(&self) -> bool {
        false
    }
    fn relocation_targets(
        &self,
        _signal: AbortSignal,
    ) -> ExtensionFuture<'_, RelocationTargetsResult> {
        Box::pin(async {
            Ok(RelocationTargetsResult::Unavailable {
                reason: "not_offered".into(),
                detail: "no app connected to this session offers moving it to another computer"
                    .into(),
            })
        })
    }
    fn request_relocation(
        &self,
        _request: RelocationRequest,
        _signal: AbortSignal,
    ) -> ExtensionFuture<'_, RelocationRequestResult> {
        Box::pin(async {
            Ok(RelocationRequestResult::Unavailable {
                reason: "not_offered".into(),
                detail: "no app connected to this session offers moving it to another computer"
                    .into(),
            })
        })
    }
    fn set_session_name(&self, name: &str) -> Result<(), ExtensionFailure>;
    fn get_session_name(&self) -> Result<Option<String>, ExtensionFailure>;
    fn set_label(&self, entry_id: &str, label: Option<&str>) -> Result<(), ExtensionFailure>;
    fn execute_tool<'a>(
        &'a self,
        name: &'a str,
        params: JsonValue,
        options: ExecuteToolOptions,
    ) -> ExecuteToolFuture<'a>;
    fn get_active_tools(&self) -> Result<Vec<String>, ExtensionFailure>;
    fn set_active_tools(&self, names: Vec<String>) -> Result<(), ExtensionFailure>;
    /// With `respect_default_tools` the host applies its tool-selection policy: a built-in tool that is neither
    /// already active nor in the session's default selection is not enabled.
    ///
    /// The default implementation ignores the option and behaves as `set_active_tools`: it is for hosts that have
    /// no tool-selection policy (the test doubles). The production `AgentSession` host overrides it and applies the
    /// policy, so a host that does have one must override this method too.
    fn set_active_tools_with_options(
        &self,
        names: Vec<String>,
        _options: SetActiveToolsOptions,
    ) -> Result<(), ExtensionFailure> {
        self.set_active_tools(names)
    }
    fn refresh_tools(&self) -> Result<(), ExtensionFailure>;
    fn install_registered_tool(&self, _tool: RegisteredTool) -> Result<(), ExtensionFailure> {
        self.refresh_tools()
    }
    /// Installs several registrations at once; a session overrides it to settle the active set once for the
    /// batch.
    fn install_registered_tools(&self, tools: Vec<RegisteredTool>) -> Result<(), ExtensionFailure> {
        for tool in tools {
            self.install_registered_tool(tool)?;
        }
        Ok(())
    }
    fn register_removed_tool_hint(&self, name: &str, hint: &str) -> Result<(), ExtensionFailure>;
    fn register_lazy_tool_activator(
        &self,
        activator: LazyToolActivator,
    ) -> Result<(), ExtensionFailure>;
    /// Lets the session consume a rejected native tool-search request (upstream
    /// `getToolSearchService().takeNativeInjectionFailure()`). Hosts without retry ignore it.
    fn register_native_tool_search_injection_failure_source(
        &self,
        _source: NativeToolSearchInjectionFailureSource,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_commands(&self) -> Result<Vec<SlashCommandInfo>, ExtensionFailure>;
    fn set_model(&self, model: Model) -> ExtensionFuture<'_, bool>;
    fn get_thinking_level(&self) -> Result<ThinkingLevel, ExtensionFailure>;
    fn set_thinking_level(&self, level: ThinkingLevel) -> Result<(), ExtensionFailure>;
    fn set_session_model(&self, model: Model) -> ExtensionFuture<'_, bool>;
    fn set_session_thinking_level(&self, level: ThinkingLevel) -> Result<(), ExtensionFailure>;
    /// Off-aware session level: the effective level INCLUDING `off`.
    ///
    /// `ThinkingLevel` (provider effort) cannot express `off`, so a host that must implement
    /// `/reasoning off` reads and writes `ModelThinkingLevel` here instead of guessing
    /// `Off -> Minimal`. Defaults fail explicitly so existing implementors stay source-compatible.
    fn get_model_thinking_level(&self) -> Result<ModelThinkingLevel, ExtensionFailure> {
        Err(ExtensionFailure::new(
            "Model thinking level is not supported by this session",
        ))
    }
    /// Set the session level and persist it as the model's durable thinking level.
    fn set_model_thinking_level(&self, _level: ModelThinkingLevel) -> Result<(), ExtensionFailure> {
        Err(ExtensionFailure::new(
            "Model thinking level is not supported by this session",
        ))
    }
    /// Set the session level only, leaving the durable model level untouched.
    fn set_session_model_thinking_level(
        &self,
        _level: ModelThinkingLevel,
    ) -> Result<(), ExtensionFailure> {
        Err(ExtensionFailure::new(
            "Model thinking level is not supported by this session",
        ))
    }
    fn set_session_fast_mode(&self, enabled: bool) -> Result<(), ExtensionFailure>;
    fn exec<'a>(
        &'a self,
        command: &'a str,
        args: &'a [String],
        cwd: &'a Path,
        options: ExecOptions,
    ) -> ExtensionFuture<'a, ExecResult>;
}

/// Typed companion to the upstream `config-watch:register` in-process protocol.
/// The JSON event bus cannot carry a callable, so in-process registrations carry
/// their `validate` callback here and are delivered to typed listeners.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigWatchTargetKind {
    File,
    Dir,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigWatchTargetSpec {
    pub path: PathBuf,
    pub kind: ConfigWatchTargetKind,
    pub filter_globs: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigWatchValidation {
    Ok,
    Rejected { errors: Vec<String> },
}
pub type ConfigWatchValidator =
    Arc<dyn Fn(Vec<PathBuf>) -> ExtensionFuture<'static, ConfigWatchValidation> + Send + Sync>;
#[derive(Clone)]
pub struct RegisteredConfigWatch {
    pub id: String,
    pub display_name: String,
    pub targets: Vec<ConfigWatchTargetSpec>,
    pub validate: ConfigWatchValidator,
}
/// Typed delivery listener: receives the owning extension path plus each registration.
pub type ConfigWatchRegistrationListener = Arc<dyn Fn(&str, &RegisteredConfigWatch) + Send + Sync>;
/// One-shot receiver passed through `EXTENSION_RPC_SUBSCRIBED_CHANNEL` (senpi#7212).
pub type ExtensionRpcReplaySender = Arc<dyn Fn(&str, &JsonValue) + Send + Sync>;
/// Shared slot emitted on `EXTENSION_RPC_SUBSCRIBED_CHANNEL`; cleared once replay returns.
pub type ExtensionRpcReplaySlot = Arc<Mutex<Option<ExtensionRpcReplaySender>>>;
/// Emitted on subscription with a reply slot for sending state to just the new listener (senpi#7212).
pub const EXTENSION_RPC_SUBSCRIBED_CHANNEL: &str = "senpi:extension-rpc-subscribed";

/// Upstream wire channel for the JSON (callable-free) registration payload.
pub const CONFIG_WATCH_REGISTER_CHANNEL: &str = "config-watch:register";
/// Serializes a typed registration into the upstream `config-watch:register` wire shape.
pub fn config_watch_registration_json(registration: &RegisteredConfigWatch) -> JsonValue {
    let targets: Vec<JsonValue> = registration
        .targets
        .iter()
        .map(|target| {
            JsonValue::Object(
                [
                    (
                        String::from("path"),
                        JsonValue::String(target.path.to_string_lossy().into_owned()),
                    ),
                    (
                        String::from("kind"),
                        JsonValue::String(
                            (match target.kind {
                                ConfigWatchTargetKind::File => "file",
                                ConfigWatchTargetKind::Dir => "dir",
                            })
                            .into(),
                        ),
                    ),
                    (
                        String::from("filterGlobs"),
                        JsonValue::Array(
                            target
                                .filter_globs
                                .iter()
                                .cloned()
                                .map(JsonValue::String)
                                .collect(),
                        ),
                    ),
                ]
                .into_iter()
                .collect(),
            )
        })
        .collect();
    JsonValue::Object(
        [
            (
                String::from("id"),
                JsonValue::String(registration.id.clone()),
            ),
            (
                String::from("displayName"),
                JsonValue::String(registration.display_name.clone()),
            ),
            (String::from("targets"), JsonValue::Array(targets)),
        ]
        .into_iter()
        .collect(),
    )
}

pub type BusHandler = Arc<dyn Fn(&JsonValue) + Send + Sync>;
type NativeBusHandler = Arc<dyn Fn(&(dyn std::any::Any + Send + Sync)) + Send + Sync>;
#[derive(Clone, Default)]
struct BusState {
    next_id: u64,
    handlers: BTreeMap<String, Vec<(u64, BusHandler)>>,
    native_handlers: BTreeMap<String, Vec<(u64, NativeBusHandler)>>,
    config_watches: Vec<(u64, String, RegisteredConfigWatch)>,
}
#[derive(Clone, Default)]
pub struct EventBus {
    state: Arc<Mutex<BusState>>,
    registration_stale: Arc<std::sync::atomic::AtomicBool>,
    runtime: Option<ExtensionRuntime>,
    registration_subscriptions: Arc<Mutex<Vec<u64>>>,
}
pub struct BusSubscription {
    state: Arc<Mutex<BusState>>,
    channel: String,
    id: u64,
}
impl Drop for BusSubscription {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(handlers) = state.handlers.get_mut(&self.channel) {
            handlers.retain(|(id, _)| *id != self.id);
        }
        if let Some(handlers) = state.native_handlers.get_mut(&self.channel) {
            handlers.retain(|(id, _)| *id != self.id);
        }
    }
}
impl EventBus {
    pub fn registration_scope(&self) -> Self {
        Self {
            state: self.state.clone(),
            registration_stale: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            runtime: self.runtime.clone(),
            registration_subscriptions: Arc::default(),
        }
    }
    pub fn bind_runtime(&mut self, runtime: ExtensionRuntime) {
        self.runtime = Some(runtime);
    }
    /// Fails once this bus's registration scope failed or its bound runtime was invalidated by a
    /// reload or session replacement.
    pub fn assert_active(&self) -> Result<(), ExtensionFailure> {
        if self
            .registration_stale
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(ExtensionFailure::new("Extension factory failed to load"));
        }
        self.runtime
            .as_ref()
            .map_or(Ok(()), ExtensionRuntime::assert_active)
    }
    fn assert_active_or_panic(&self) {
        if let Err(error) = self.assert_active() {
            std::panic::panic_any(error);
        }
    }
    pub fn invalidate_registration(&self) {
        self.registration_stale
            .store(true, std::sync::atomic::Ordering::Release);
        let owned = std::mem::take(
            &mut *self
                .registration_subscriptions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for handlers in state.handlers.values_mut() {
            handlers.retain(|(id, _)| !owned.contains(id));
        }
        for handlers in state.native_handlers.values_mut() {
            handlers.retain(|(id, _)| !owned.contains(id));
        }
        state
            .config_watches
            .retain(|(id, _, _)| !owned.contains(id));
    }
    pub fn registration_checkpoint(&self) -> EventBusCheckpoint {
        EventBusCheckpoint(
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
    }
    pub fn rollback_registration(&self, checkpoint: EventBusCheckpoint) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next_id = state.next_id;
        *state = checkpoint.0;
        state.next_id = next_id;
    }
    pub fn on(&self, channel: &str, handler: BusHandler) -> BusSubscription {
        self.assert_active_or_panic();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state
            .handlers
            .entry(channel.into())
            .or_default()
            .push((id, handler));
        self.registration_subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(id);
        BusSubscription {
            state: Arc::clone(&self.state),
            channel: channel.into(),
            id,
        }
    }
    pub fn emit(&self, channel: &str, data: &JsonValue) {
        self.assert_active_or_panic();
        self.deliver(channel, data);
    }
    /// [`Self::emit`] for background work that can outlive its runtime: a stale bus drops the
    /// publication and returns the stale-runtime failure instead of panicking.
    pub fn try_emit(&self, channel: &str, data: &JsonValue) -> Result<(), ExtensionFailure> {
        self.assert_active()?;
        self.deliver(channel, data);
        Ok(())
    }
    fn deliver(&self, channel: &str, data: &JsonValue) {
        if channel == "config-watch:unregister"
            && let Some(id) = data.get("id").and_then(JsonValue::as_str)
        {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .config_watches
                .retain(|(_, _, registration)| registration.id != id);
        }
        let handlers = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .handlers
            .get(channel)
            .cloned()
            .unwrap_or_default();
        for (_, handler) in handlers {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(data))).is_err() {
                eprintln!("Event handler error ({channel}): native handler panicked");
            }
        }
    }
    /// Subscribe to native payloads without serializing contexts or callback objects.
    pub fn on_native<T: Send + Sync + 'static>(
        &self,
        channel: &str,
        handler: Arc<dyn Fn(&T) + Send + Sync>,
    ) -> BusSubscription {
        self.assert_active_or_panic();
        let erased: NativeBusHandler = Arc::new(move |data| {
            if let Some(data) = data.downcast_ref::<T>() {
                handler(data);
            }
        });
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state
            .native_handlers
            .entry(channel.into())
            .or_default()
            .push((id, erased));
        self.registration_subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(id);
        BusSubscription {
            state: Arc::clone(&self.state),
            channel: channel.into(),
            id,
        }
    }
    /// Publish the same borrowed native object to every matching subscriber.
    pub fn emit_native<T: Send + Sync + 'static>(&self, channel: &str, data: &T) {
        self.assert_active_or_panic();
        self.deliver_native(channel, data);
    }
    /// [`Self::emit_native`] for background work that can outlive its runtime: a stale bus drops
    /// the publication and returns the stale-runtime failure instead of panicking.
    pub fn try_emit_native<T: Send + Sync + 'static>(
        &self,
        channel: &str,
        data: &T,
    ) -> Result<(), ExtensionFailure> {
        self.assert_active()?;
        self.deliver_native(channel, data);
        Ok(())
    }
    fn deliver_native<T: Send + Sync + 'static>(&self, channel: &str, data: &T) {
        let handlers = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .native_handlers
            .get(channel)
            .cloned()
            .unwrap_or_default();
        for (_, handler) in handlers {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(data))).is_err() {
                eprintln!("Event handler error ({channel}): native handler panicked");
            }
        }
    }
    /// Retain callable registrations in the same checkpointed, scoped bus state.
    pub fn publish_config_watch(&self, path: &str, registration: RegisteredConfigWatch) {
        self.assert_active_or_panic();
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let id = state.next_id;
            state.next_id = state.next_id.wrapping_add(1);
            state
                .config_watches
                .retain(|(_, owner, existing)| owner != path || existing.id != registration.id);
            state
                .config_watches
                .push((id, path.into(), registration.clone()));
            self.registration_subscriptions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(id);
        }
        self.emit_native(
            CONFIG_WATCH_REGISTER_CHANNEL,
            &(path.to_owned(), registration.clone()),
        );
        self.emit(
            CONFIG_WATCH_REGISTER_CHANNEL,
            &config_watch_registration_json(&registration),
        );
    }
    pub fn config_watch_registrations(&self) -> Vec<(String, RegisteredConfigWatch)> {
        self.assert_active_or_panic();
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .config_watches
            .iter()
            .map(|(_, path, registration)| (path.clone(), registration.clone()))
            .collect()
    }
    /// How many handlers a channel has right now.
    pub fn handler_count(&self, channel: &str) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .handlers
            .get(channel)
            .map_or(0, Vec::len)
    }

    pub fn clear(&self) {
        if self
            .registration_stale
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.handlers.clear();
        state.native_handlers.clear();
        state.config_watches.clear();
    }
}
pub struct EventBusCheckpoint(BusState);

/// Native factories are passed by the CLI as an explicit Vec<Box<dyn Extension>>.
pub trait Extension: Send + Sync {
    fn register(&self, api: &mut ExtensionApi);
}
#[derive(Clone)]
pub struct LoadedExtension {
    pub identity: ExtensionIdentity,
    /// senpi `Extension.hidden` (extensions/types.ts:2573): omitted from the startup Extensions list.
    pub hidden: bool,
    pub source_info: SourceInfo,
    pub registration_cwd: PathBuf,
    pub handlers: BTreeMap<EventKind, Vec<ExtensionHandler>>,
    pub handler_options: BTreeMap<EventKind, Vec<ExtensionHandlerOptions>>,
    pub tools: Vec<RegisteredTool>,
    pub commands: Vec<RegisteredCommand>,
    pub flags: Vec<ExtensionFlag>,
    pub message_renderers: BTreeMap<String, MessageRenderer>,
    pub entry_renderers: BTreeMap<String, EntryRenderer>,
    pub entry_renderer_options: BTreeMap<String, EntryRendererOptions>,
    pub mcp_servers: Vec<RegisteredMcpServerDeclaration>,
    pub removed_tool_hints: BTreeMap<String, String>,
    pub filesystem_policies: Vec<FilesystemPolicy>,
    pub shortcuts: BTreeMap<String, ExtensionShortcut>,
    pub lazy_tool_activators: Vec<LazyToolActivator>,
    pub native_tool_search_injection_failure_sources: Vec<NativeToolSearchInjectionFailureSource>,
    pub markdown_transformer: Option<MarkdownTransformer>,
    pub rpc_handlers: BTreeMap<String, ExtensionRpcRequestHandler>,
    /// The handlers registered as observable reads, by name, with the scope they answer over (senpi#7107
    /// `LoadedExtension.rpcObserveScopes`). A name here is also in `rpc_handlers`: `observe` only widens
    /// which callers may reach it.
    pub rpc_observe_scopes: BTreeMap<String, ExtensionRpcObserveScope>,
    pub command_context_handlers: BTreeMap<String, CommandContextHandler>,
    pub command_argument_completions: BTreeMap<String, CommandArgumentCompletions>,
    pub tool_renderers: BTreeMap<String, Arc<dyn std::any::Any + Send + Sync>>,
    pub erased_tool_renderers: BTreeMap<String, Arc<dyn ErasedToolRenderers>>,
    pub config_watch_registrations: Vec<RegisteredConfigWatch>,
    pub fast_mode_action: Option<FastModeAction>,
    /// Child modules registered through `register_child_module`, keyed by registration id.
    pub child_modules: BTreeMap<String, RegisteredChildModule>,
    /// Standalone kernel globals registered through `register_eval_binding` (senpi#9082).
    pub eval_bindings: Vec<crate::eval_bindings::EvalBinding>,
}
impl LoadedExtension {
    pub fn new(path: &str, cwd: PathBuf, source_info: SourceInfo) -> Self {
        Self {
            identity: ExtensionIdentity {
                path: path.into(),
                resolved_path: path.into(),
            },
            hidden: false,
            source_info,
            registration_cwd: cwd,
            handlers: BTreeMap::new(),
            handler_options: BTreeMap::new(),
            tools: Vec::new(),
            commands: Vec::new(),
            flags: Vec::new(),
            message_renderers: BTreeMap::new(),
            entry_renderers: BTreeMap::new(),
            entry_renderer_options: BTreeMap::new(),
            mcp_servers: Vec::new(),
            removed_tool_hints: BTreeMap::new(),
            filesystem_policies: Vec::new(),
            shortcuts: BTreeMap::new(),
            lazy_tool_activators: Vec::new(),
            native_tool_search_injection_failure_sources: Vec::new(),
            markdown_transformer: None,
            rpc_handlers: BTreeMap::new(),
            rpc_observe_scopes: BTreeMap::new(),
            command_context_handlers: BTreeMap::new(),
            command_argument_completions: BTreeMap::new(),
            tool_renderers: BTreeMap::new(),
            erased_tool_renderers: BTreeMap::new(),
            config_watch_registrations: Vec::new(),
            fast_mode_action: None,
            child_modules: BTreeMap::new(),
            eval_bindings: Vec::new(),
        }
    }
}
#[derive(Clone, Default)]
struct RuntimeState {
    flags: BTreeMap<String, FlagValue>,
    memory_reporters: BTreeMap<String, BTreeMap<String, MemoryReporter>>,
    actions: Option<Arc<dyn ExtensionActions>>,
    stale: Option<String>,
    provider_actions: Option<Arc<dyn ExtensionProviderActions>>,
    pending_providers: Vec<(ProviderRegistration, String)>,
    read_classifiers: Vec<(u64, ReadClassifier)>,
    next_classifier_id: u64,
    session_actions: Option<Arc<dyn ExtensionSessionActions>>,
    provider_errors: Vec<ExtensionError>,
    registered_providers: BTreeMap<String, String>,
    live_handlers: BTreeMap<(String, EventKind), Vec<ExtensionHandler>>,
    live_handler_options: BTreeMap<(String, EventKind), Vec<ExtensionHandlerOptions>>,
    live_commands: BTreeMap<String, LiveCommandRegistrations>,
    live_command_argument_completions:
        BTreeMap<String, BTreeMap<String, CommandArgumentCompletions>>,
    live_shortcuts: BTreeMap<String, BTreeMap<String, ExtensionShortcut>>,
    live_markdown_transformers: BTreeMap<String, MarkdownTransformer>,
    live_rpc_handlers: BTreeMap<String, BTreeMap<String, ExtensionRpcRequestHandler>>,
    live_rpc_observe_scopes: BTreeMap<String, BTreeMap<String, ExtensionRpcObserveScope>>,
    live_flags: BTreeMap<String, Vec<ExtensionFlag>>,
    live_tools: BTreeMap<String, Vec<RegisteredTool>>,
    live_mcp_servers: BTreeMap<String, Vec<RegisteredMcpServerDeclaration>>,
    live_message_renderers: BTreeMap<String, BTreeMap<String, MessageRenderer>>,
    live_entry_renderers: BTreeMap<String, LiveEntryRenderers>,
    live_filesystem_policies: BTreeMap<String, Vec<FilesystemPolicy>>,
    live_tool_renderers: BTreeMap<String, BTreeMap<String, Arc<dyn std::any::Any + Send + Sync>>>,
    live_erased_tool_renderers: BTreeMap<String, BTreeMap<String, Arc<dyn ErasedToolRenderers>>>,
    /// Bumped on every change to `live_tools` / `live_tool_renderers` / `live_erased_tool_renderers`,
    /// so a caller can rebuild a tool or renderer snapshot only when the registry actually moved.
    tool_generation: u64,
    extension_tool_executors: BTreeMap<(String, String), ExtensionToolExecutor>,
    eval_handle_host: Option<SharedEvalHandleHost>,
    /// `registerSecretResolver` registrations (senpi#7945), resolved through `ctx.resolve_secret_for_fill`.
    secret_resolvers: crate::secret_fill::SecretResolvers,
    /// senpi `getToolSearchCatalog` (senpi#9784): the read-only `tool_search` catalog reader the built-in
    /// `tool-search` extension bound for this extension load, with the registration scope that bound it so
    /// another extension's failed load or unload never clears it.
    tool_search_catalog: Option<(u64, ToolSearchCatalogReader)>,
    next_catalog_owner_id: u64,
    eval_bindings: crate::eval_bindings::EvalBindingRegistry,
    /// The bound runner's session, which a binding call must name. Weak: the runner owns it.
    session: Option<std::sync::Weak<dyn SessionManager>>,
}
pub type LiveCommandRegistrations = (
    Vec<RegisteredCommand>,
    BTreeMap<String, CommandContextHandler>,
);
pub type LiveEntryRenderers = BTreeMap<String, (EntryRenderer, Option<EntryRendererOptions>)>;
pub type ProviderLoginStartHook =
    Arc<dyn Fn(ProviderLoginStartEvent) -> ExtensionFuture<'static, ()> + Send + Sync>;
pub type ProviderLoginStartHookWeak =
    std::sync::Weak<dyn Fn(ProviderLoginStartEvent) -> ExtensionFuture<'static, ()> + Send + Sync>;
/// senpi `ExtensionRuntimeState.getToolSearchCatalog`: the read-only `tool_search` catalog reader. The
/// runtime hands it its bound actions at call time, so the reader holds no reference back to the runtime.
pub type ToolSearchCatalogReader =
    Arc<dyn Fn(Option<&dyn ExtensionActions>) -> Vec<ToolSearchCatalogEntry> + Send + Sync>;

#[derive(Clone, Default)]
pub struct ExtensionRuntime {
    state: Arc<Mutex<RuntimeState>>,
    registration_stale: Arc<Mutex<Option<String>>>,
    registration_pending: Arc<Mutex<Option<RegistrationPending>>>,
    registration_classifiers: Arc<Mutex<Vec<u64>>>,
    /// The `tool_search` catalog owner this registration scope bound, when it bound one.
    registration_catalog_owner: Arc<Mutex<Option<u64>>>,
    person_answer_pending: Arc<std::sync::atomic::AtomicBool>,
    subscriptions: Arc<Mutex<TrackedSubscriptions>>,
    provider_login_start: Arc<Mutex<Option<ProviderLoginStartHookWeak>>>,
}
/// senpi `eventBusUnsubscribers`: host subscriptions released when the runtime retires.
#[derive(Default)]
struct TrackedSubscriptions {
    next_id: u64,
    open: BTreeMap<u64, UserActivityUnsubscribe>,
}
#[derive(Default)]
struct RegistrationPending {
    flags: BTreeMap<String, FlagValue>,
    memory_reporters: BTreeMap<String, BTreeMap<String, MemoryReporter>>,
    providers: Vec<ProviderRegistrationChange>,
    tool_executors: BTreeMap<(String, String), ExtensionToolExecutor>,
    tools: BTreeMap<String, Vec<RegisteredTool>>,
    tool_renderers: BTreeMap<String, BTreeMap<String, Arc<dyn std::any::Any + Send + Sync>>>,
    erased_tool_renderers: BTreeMap<String, BTreeMap<String, Arc<dyn ErasedToolRenderers>>>,
    eval_handle_host: Option<SharedEvalHandleHost>,
    /// Prefixes this loading extension staged (senpi#7945): registering one twice in the same load fails at once,
    /// and a load that fails leaves no resolver behind because nothing was committed.
    secret_prefixes: std::collections::BTreeSet<String>,
    secret_resolvers: Vec<crate::secret_fill::SecretResolverRegistration>,
    eval_bindings: Vec<crate::eval_bindings::EvalBinding>,
}
enum ProviderRegistrationChange {
    Register(ProviderRegistration, String),
    Unregister(String, String),
}
pub struct RuntimeRegistrationCheckpoint(RuntimeState);
impl ExtensionRuntime {
    pub fn registration_scope(&self) -> Self {
        Self {
            state: self.state.clone(),
            registration_stale: Arc::new(Mutex::new(None)),
            registration_pending: Arc::new(Mutex::new(Some(RegistrationPending::default()))),
            registration_classifiers: Arc::default(),
            registration_catalog_owner: Arc::default(),
            person_answer_pending: self.person_answer_pending.clone(),
            subscriptions: self.subscriptions.clone(),
            provider_login_start: self.provider_login_start.clone(),
        }
    }
    pub fn set_provider_login_start(&self, hook: Option<ProviderLoginStartHookWeak>) {
        *self
            .provider_login_start
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }
    /// senpi `trackEventBusSubscription`: ties a host subscription to this runtime's lifetime.
    /// [`Self::invalidate`] runs every tracked unsubscribe once; the returned hook runs it early
    /// and is a no-op afterwards. A runtime that already retired releases the subscription now.
    pub fn track_subscription(
        &self,
        unsubscribe: UserActivityUnsubscribe,
    ) -> UserActivityUnsubscribe {
        let id = {
            let mut tracked = self
                .subscriptions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Checked under the lock: `invalidate` marks the runtime stale before it drains.
            if self.assert_active().is_err() {
                drop(tracked);
                unsubscribe();
                return Box::new(|| {});
            }
            let id = tracked.next_id;
            tracked.next_id += 1;
            tracked.open.insert(id, unsubscribe);
            id
        };
        let subscriptions = Arc::downgrade(&self.subscriptions);
        Box::new(move || {
            let unsubscribe = subscriptions.upgrade().and_then(|subscriptions| {
                subscriptions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .open
                    .remove(&id)
            });
            if let Some(unsubscribe) = unsubscribe {
                unsubscribe();
            }
        })
    }
    /// Marks that a question answer is being delivered: the `send_user_message` that follows
    /// synchronously is a person's input. The mark also lapses on the next scheduler turn.
    pub fn mark_person_answer_pending(&self) {
        self.person_answer_pending
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let pending = self.person_answer_pending.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn(async move {
                pending.store(false, std::sync::atomic::Ordering::SeqCst);
            }));
        }
    }
    /// Classifies a message at admission and resets the token.
    pub fn take_input_origin(&self) -> InputOrigin {
        if self
            .person_answer_pending
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            InputOrigin::Person
        } else {
            InputOrigin::Extension
        }
    }
    pub fn commit_registration(&self) -> Result<(), ExtensionFailure> {
        self.assert_active()?;
        let pending = self
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(pending) = pending {
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.eval_bindings.validate(
                    &pending.eval_bindings,
                    &pending.tools.values().flatten(),
                    &state.live_tools.values().flatten(),
                )?;
                // Validate and insert the whole secret-resolver batch under one state lock before
                // applying any other staged state, so a concurrent conflict never half-commits (senpi#7945).
                state
                    .secret_resolvers
                    .register_batch(pending.secret_resolvers)?;
                for (name, value) in pending.flags {
                    state.flags.entry(name).or_insert(value);
                }
                for (path, reporters) in pending.memory_reporters {
                    state
                        .memory_reporters
                        .entry(path)
                        .or_default()
                        .extend(reporters);
                }
                state
                    .extension_tool_executors
                    .extend(pending.tool_executors);
                state.live_tools.extend(pending.tools);
                state.live_tool_renderers.extend(pending.tool_renderers);
                state
                    .live_erased_tool_renderers
                    .extend(pending.erased_tool_renderers);
                state.tool_generation += 1;
                if let Some(host) = pending.eval_handle_host {
                    state.eval_handle_host = Some(host);
                }
            }
            for change in pending.providers {
                match change {
                    ProviderRegistrationChange::Register(registration, path) => {
                        self.register_provider(registration, &path)?
                    }
                    ProviderRegistrationChange::Unregister(name, path) => {
                        self.unregister_provider(&name, &path)?
                    }
                }
            }
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .eval_bindings
                .publish(pending.eval_bindings);
        }
        Ok(())
    }
    fn register_flag_default(&self, name: &str, value: FlagValue) {
        let mut pending = self
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pending) = pending.as_mut() {
            pending.flags.entry(name.into()).or_insert(value);
        } else {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .flags
                .entry(name.into())
                .or_insert(value);
        }
    }
    /// Stores a reporter without invoking it, staging it until factory registration commits.
    ///
    /// # Errors
    /// Returns an error for a stale runtime or a reserved report section name.
    pub fn register_memory_reporter(
        &self,
        path: &str,
        name: &str,
        reporter: MemoryReporter,
    ) -> Result<(), ExtensionFailure> {
        self.assert_active()?;
        if RESERVED_MEMORY_REPORT_KEYS.contains(&name) {
            return Err(ExtensionFailure::new(format!(
                "Memory reporter name \"{name}\" is reserved by the memory report"
            )));
        }
        let mut pending = self
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pending) = pending.as_mut() {
            pending
                .memory_reporters
                .entry(path.into())
                .or_default()
                .insert(name.into(), reporter);
        } else {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .memory_reporters
                .entry(path.into())
                .or_default()
                .insert(name.into(), reporter);
        }
        Ok(())
    }
    /// Clones a loaded extension's callbacks; no extension code runs under the registry lock.
    pub fn memory_reporters(&self, path: &str) -> Vec<NamedMemoryReporter> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .memory_reporters
            .get(path)
            .into_iter()
            .flat_map(|reporters| reporters.iter())
            .map(|(name, reporter)| NamedMemoryReporter {
                name: name.clone(),
                reporter: Arc::clone(reporter),
            })
            .collect()
    }
    pub fn invalidate_registration(&self, message: &str) {
        self.registration_stale
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(|| message.into());
        self.registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let owned = std::mem::take(
            &mut *self
                .registration_classifiers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let owned_catalog = self
            .registration_catalog_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.read_classifiers.retain(|(id, _)| !owned.contains(id));
            if owned_catalog.is_some_and(|owner| {
                state
                    .tool_search_catalog
                    .as_ref()
                    .is_some_and(|(bound, _)| *bound == owner)
            }) {
                state.tool_search_catalog = None;
            }
        }
    }
    pub fn registration_checkpoint(&self) -> RuntimeRegistrationCheckpoint {
        RuntimeRegistrationCheckpoint(
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
    }
    pub fn rollback_registration(&self, checkpoint: RuntimeRegistrationCheckpoint) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next_id = state.next_classifier_id;
        let tool_generation = state.tool_generation;
        *state = checkpoint.0;
        state.next_classifier_id = next_id;
        state.tool_generation = tool_generation + 1;
    }
    pub fn bind_session_actions(&self, actions: Arc<dyn ExtensionSessionActions>) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_actions = Some(actions);
    }
    pub fn session_actions(&self) -> Result<Arc<dyn ExtensionSessionActions>, ExtensionFailure> {
        self.assert_active()?;
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_actions
            .clone()
            .ok_or_else(|| {
                ExtensionFailure::new(
                    "Extension session actions are unavailable during registration",
                )
            })
    }
    pub fn message_actions(&self) -> Result<Arc<dyn ExtensionActions>, ExtensionFailure> {
        self.assert_active()?;
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .actions
            .clone()
            .ok_or_else(|| {
                ExtensionFailure::new(
                    "Extension message actions are unavailable during registration",
                )
            })
    }
    pub fn eval_handle_host(&self) -> Result<Option<SharedEvalHandleHost>, ExtensionFailure> {
        self.assert_active()?;
        Ok(self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .eval_handle_host
            .clone())
    }
    /// The runtime's secret resolvers (senpi#7945): what `ctx.resolveSecretForFill` dispatches to.
    pub fn secret_resolvers(
        &self,
    ) -> Result<crate::secret_fill::SecretResolvers, ExtensionFailure> {
        self.assert_active()?;
        Ok(self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .secret_resolvers
            .clone())
    }
    /// `pi.registerSecretResolver` (senpi#7945). A loading extension stages the registration, so an extension
    /// that fails to load leaves no resolver behind. It is refused at once when the prefix is malformed, was
    /// already staged by this load, or another extension already owns it.
    pub fn register_secret_resolver(
        &self,
        path: &str,
        registration: crate::secret_fill::SecretResolverRegistration,
    ) -> Result<(), ExtensionFailure> {
        self.assert_active()?;
        {
            let mut pending = self
                .registration_pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(pending) = pending.as_mut() {
                crate::secret_fill::validate_secret_prefix(&registration.prefix)?;
                // A prefix another extension already owns is refused here, not only at commit: the commit
                // refuses it after the state it already wrote, which would leave it half-committed.
                self.state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .secret_resolvers
                    .assert_registrable(&registration)?;
                if !pending.secret_prefixes.insert(registration.prefix.clone()) {
                    return Err(crate::secret_fill::SecretResolverConflict {
                        prefix: registration.prefix.clone(),
                        owner: path.into(),
                        extension_path: path.into(),
                    }
                    .to_failure());
                }
                pending.secret_resolvers.push(registration);
                return Ok(());
            }
        }
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .secret_resolvers
            .register(registration)
    }
    /// Stages a binding for the extension `registered` is loading; it enters the catalog when the load commits.
    fn stage_eval_binding(
        &self,
        registered: &LoadedExtension,
        binding: crate::eval_bindings::EvalBinding,
    ) -> Result<(), ExtensionFailure> {
        self.assert_active()?;
        let mut pending = self
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(pending) = pending.as_mut() else {
            return Err(ExtensionFailure::new(
                "Register eval bindings during extension load.",
            ));
        };
        {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.eval_bindings.check_staged(
                &binding,
                &pending.eval_bindings,
                state.live_tools.values().flatten().chain(&registered.tools),
            )?;
        }
        pending.eval_bindings.push(binding);
        Ok(())
    }
    /// Records the session a binding call must name. The runner binds it with every context it takes.
    pub fn bind_session_manager(&self, session: &Arc<dyn SessionManager>) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session = Some(Arc::downgrade(session));
    }
    /// Keeps only the bindings of the extensions a runner was built with (senpi `evalBindings.bind`). An
    /// extension whose bindings collide loses them, and the returned errors name it.
    pub fn bind_eval_bindings(
        &self,
        owners: Vec<crate::eval_bindings::EvalBindingOwner<'_>>,
    ) -> Vec<ExtensionError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let RuntimeState {
            eval_bindings,
            live_tools,
            ..
        } = &mut *state;
        eval_bindings
            .bind(owners, live_tools)
            .into_iter()
            .map(|(path, error)| ExtensionError::from_failure(path, "load", &error.into()))
            .collect()
    }
    /// Bootstrap metadata only; dispatch callbacks never enter the kernel.
    pub fn get_eval_bindings(
        &self,
    ) -> Result<Vec<crate::eval_bindings::EvalBindingInfo>, ExtensionFailure> {
        self.assert_active()?;
        Ok(self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .eval_bindings
            .list())
    }
    /// Host bridge only: supply a live, host-validated cell scope.
    ///
    /// # Errors
    /// Refuses a retired runtime, a scope from another session and an unregistered name; an aborted scope or
    /// a runtime that retires during the call fails with the abort reason, whatever the callback answers.
    pub async fn dispatch_eval_binding(
        &self,
        name: &str,
        input: JsonValue,
        scope: crate::eval_bindings::EvalBindingScope,
    ) -> Result<JsonValue, ExtensionFailure> {
        use crate::eval_bindings::{EvalBindingError, EvalBindingErrorCode};
        self.assert_active()?;
        let session = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| {
                ExtensionFailure::new("Extension runtime is not bound to a session yet.")
            })?;
        if scope.session_id != session.session_id() {
            return Err(EvalBindingError::new(name, EvalBindingErrorCode::WrongSession).into());
        }
        drop(session);
        let call = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .eval_bindings
            .call(name)?;
        call.run(input, scope).await
    }
    pub fn provide_eval_handle_host(
        &self,
        host: SharedEvalHandleHost,
    ) -> Result<(), ExtensionFailure> {
        self.assert_active()?;
        let mut pending = self
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pending) = pending.as_mut() {
            pending.eval_handle_host = Some(host);
        } else {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .eval_handle_host = Some(host);
        }
        Ok(())
    }
    fn assert_active_or_panic(&self) {
        if let Err(error) = self.assert_active() {
            std::panic::panic_any(error);
        }
    }
    pub fn assert_active(&self) -> Result<(), ExtensionFailure> {
        if let Some(message) = &*self
            .registration_stale
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return Err(ExtensionFailure::new(message.clone()));
        }
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(message) = &state.stale {
            return Err(ExtensionFailure::new(message.clone()));
        }
        Ok(())
    }
    pub fn invalidate(&self, message: &str) {
        self.invalidate_state(message);
        *self
            .provider_login_start
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let released = std::mem::take(
            &mut self
                .subscriptions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .open,
        );
        for unsubscribe in released.into_values() {
            unsubscribe();
        }
    }
    fn invalidate_state(&self, message: &str) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.stale.get_or_insert_with(|| message.into());
        state.tool_search_catalog = None;
        state.read_classifiers.clear();
        state.memory_reporters.clear();
        state.pending_providers.clear();
        state.live_handlers.clear();
        state.live_handler_options.clear();
        state.live_commands.clear();
        state.live_command_argument_completions.clear();
        state.live_shortcuts.clear();
        state.live_markdown_transformers.clear();
        state.live_rpc_handlers.clear();
        state.live_rpc_observe_scopes.clear();
        state.live_flags.clear();
        state.live_tools.clear();
        state.live_tool_renderers.clear();
        state.live_erased_tool_renderers.clear();
        state.extension_tool_executors.clear();
        state.tool_generation += 1;
        let eval_bindings = std::mem::take(&mut state.eval_bindings);
        state.session = None;
        state.eval_handle_host = None;
        // A reload rebinds the runner, so resolvers registered by the retired generation leave with it.
        state.secret_resolvers = crate::secret_fill::SecretResolvers::new();
        state.live_mcp_servers.clear();
        state.live_message_renderers.clear();
        state.live_entry_renderers.clear();
        state.live_filesystem_policies.clear();
        state.actions = None;
        state.session_actions = None;
        if state.registered_providers.is_empty() {
            state.provider_actions = None;
        }
        drop(state);
        eval_bindings.retire();
    }
    pub fn weak_state_alive(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let weak = Arc::downgrade(&self.state);
        move || weak.strong_count() > 0
    }
    pub fn bind_providers(
        &self,
        actions: Arc<dyn ExtensionProviderActions>,
    ) -> Result<(), ExtensionFailure> {
        self.assert_active()?;
        let pending = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.provider_actions = Some(Arc::clone(&actions));
            std::mem::take(&mut state.pending_providers)
        };
        for (registration, path) in pending {
            let name = registration.name().to_owned();
            if let Err(error) = actions.register_provider(registration, &path) {
                self.state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .provider_errors
                    .push(ExtensionError::from_failure(
                        path,
                        "register_provider",
                        &error,
                    ));
            } else {
                self.state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .registered_providers
                    .insert(name, path);
            }
        }
        Ok(())
    }
    pub fn dispose_providers(&self) -> Result<(), ExtensionFailure> {
        let (actions, providers) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let actions = if state.stale.is_some() {
                state.provider_actions.take()
            } else {
                state.provider_actions.clone()
            };
            (actions, std::mem::take(&mut state.registered_providers))
        };
        if let Some(actions) = actions {
            for (name, path) in providers {
                actions.unregister_provider(&name, &path)?;
            }
        }
        Ok(())
    }
    pub fn take_provider_errors(&self) -> Vec<ExtensionError> {
        std::mem::take(
            &mut self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .provider_errors,
        )
    }
    pub fn has_live_handlers(&self, path: &str, kind: EventKind) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_handlers
            .get(&(path.into(), kind))
            .is_some_and(|handlers| !handlers.is_empty())
    }
    pub fn live_handlers(&self, path: &str, kind: EventKind) -> Option<Vec<ExtensionHandler>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_handlers
            .get(&(path.into(), kind))
            .cloned()
    }
    pub fn live_handlers_with_options(
        &self,
        path: &str,
        kind: EventKind,
    ) -> Option<(Vec<ExtensionHandler>, Vec<ExtensionHandlerOptions>)> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some((
            state.live_handlers.get(&(path.into(), kind))?.clone(),
            state
                .live_handler_options
                .get(&(path.into(), kind))?
                .clone(),
        ))
    }
    pub fn live_commands(&self, path: &str) -> Option<LiveCommandRegistrations> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_commands
            .get(path)
            .cloned()
    }
    pub fn live_shortcuts(&self, path: &str) -> Option<BTreeMap<String, ExtensionShortcut>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_shortcuts
            .get(path)
            .cloned()
    }
    pub fn live_markdown_transformer(&self, path: &str) -> Option<MarkdownTransformer> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_markdown_transformers
            .get(path)
            .cloned()
    }
    pub fn live_rpc_handlers(
        &self,
        path: &str,
    ) -> Option<BTreeMap<String, ExtensionRpcRequestHandler>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_rpc_handlers
            .get(path)
            .cloned()
    }
    /// The observe scopes a live extension published, by handler name (senpi#7107); `None` when the
    /// extension published no live registrations.
    pub fn live_rpc_observe_scopes(
        &self,
        path: &str,
    ) -> Option<BTreeMap<String, ExtensionRpcObserveScope>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_rpc_observe_scopes
            .get(path)
            .cloned()
    }
    pub fn live_flags(&self, path: &str) -> Option<Vec<ExtensionFlag>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_flags
            .get(path)
            .cloned()
    }
    pub fn live_tools(&self, path: &str) -> Option<Vec<RegisteredTool>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_tools
            .get(path)
            .cloned()
    }
    /// Whether the live tool list for `path` has a tool named `name`, checked under the lock without
    /// cloning the list; `None` when no live list is published for `path` (same as `live_tools`).
    pub fn live_tools_contain(&self, path: &str, name: &str) -> Option<bool> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_tools
            .get(path)
            .map(|tools| tools.iter().any(|tool| tool.definition.name == name))
    }
    /// Changes whenever the live tool or tool-renderer registrations change.
    pub fn tool_generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tool_generation
    }
    pub fn live_tool_definition(&self, name: &str) -> Option<ToolDefinition> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for tools in state.live_tools.values() {
            if let Some(tool) = tools.iter().rev().find(|t| t.definition.name == name) {
                return Some(tool.definition.clone());
            }
        }
        None
    }
    pub fn live_mcp_servers(&self, path: &str) -> Option<Vec<RegisteredMcpServerDeclaration>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_mcp_servers
            .get(path)
            .cloned()
    }
    pub fn live_filesystem_policies(&self, path: &str) -> Option<Vec<FilesystemPolicy>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_filesystem_policies
            .get(path)
            .cloned()
    }
    pub fn live_command_argument_completions(
        &self,
        path: &str,
    ) -> Option<BTreeMap<String, CommandArgumentCompletions>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_command_argument_completions
            .get(path)
            .cloned()
    }
    pub fn live_message_renderers(&self, path: &str) -> Option<BTreeMap<String, MessageRenderer>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_message_renderers
            .get(path)
            .cloned()
    }
    pub fn live_entry_renderers(&self, path: &str) -> Option<LiveEntryRenderers> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_entry_renderers
            .get(path)
            .cloned()
    }
    pub fn live_tool_renderer(
        &self,
        path: &str,
        name: &str,
    ) -> Option<Option<Arc<dyn std::any::Any + Send + Sync>>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_tool_renderers
            .get(path)
            .map(|renderers| renderers.get(name).cloned())
    }
    pub fn live_erased_tool_renderer(
        &self,
        path: &str,
        name: &str,
    ) -> Option<Option<Arc<dyn ErasedToolRenderers>>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_erased_tool_renderers
            .get(path)
            .map(|renderers| renderers.get(name).cloned())
    }
    pub fn extension_tool_executor(&self, path: &str, name: &str) -> Option<ExtensionToolExecutor> {
        let execute = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extension_tool_executors
            .get(&(path.into(), name.into()))
            .cloned()?;
        let runtime = self.clone();
        Some(Arc::new(move |id, params, signal, update, context| {
            let execute = execute.clone();
            let runtime = runtime.clone();
            Box::pin(async move {
                runtime.assert_active()?;
                let result = execute(id, params, signal, update, context).await?;
                runtime.assert_active()?;
                Ok(result)
            })
        }))
    }
    pub fn register_provider(
        &self,
        mut registration: ProviderRegistration,
        path: &str,
    ) -> Result<(), ExtensionFailure> {
        self.assert_active()?;
        // senpi#4438 `withProviderLoginStart`: a registered provider's OAuth login announces itself
        // before it runs. A loading extension stages the registration and is wrapped at commit,
        // where `registration_pending` is gone, so the wrapper is applied exactly once.
        let is_pending = self
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        if !is_pending {
            let login_start = self.provider_login_start.clone();
            let emit: crate::provider_login_start::ProviderLoginStartEmitter =
                Arc::new(move |event| {
                    let dispatcher = login_start
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_ref()
                        .and_then(std::sync::Weak::upgrade);
                    Box::pin(async move {
                        if let Some(dispatcher) = dispatcher {
                            dispatcher(event).await?;
                        }
                        Ok(())
                    })
                });
            match &mut registration {
                ProviderRegistration::Config { name, config } => {
                    if let Some(oauth) = config.oauth.take() {
                        config.oauth =
                            Some(crate::provider_login_start::with_provider_login_start(
                                name, oauth, emit,
                            ));
                    }
                }
                ProviderRegistration::ConfigOptions { name, options } => {
                    if let Some(oauth) = options.config.oauth.take() {
                        options.config.oauth =
                            Some(crate::provider_login_start::with_provider_login_start(
                                name, oauth, emit,
                            ));
                    }
                }
                ProviderRegistration::Native(_) => {}
            }
        }
        let config = match &registration {
            ProviderRegistration::Config { name, config } => Some((name, config.as_ref())),
            ProviderRegistration::ConfigOptions { name, options } => Some((name, &options.config)),
            ProviderRegistration::Native(_) => None,
        };
        if let Some((name, config)) = config {
            if config.stream_simple.is_some() && config.api.is_none() {
                return Err(ExtensionFailure::new(format!(
                    "Provider {name}: \"api\" is required when registering streamSimple."
                )));
            }
            if config
                .extra_body
                .as_ref()
                .is_some_and(|body| !body.is_object())
            {
                return Err(ExtensionFailure::new(format!(
                    "Provider {name}: extraBody must be an object"
                )));
            }
            for model in config.models.iter().flatten() {
                if model
                    .extra_body
                    .as_ref()
                    .is_some_and(|body| !body.is_object())
                {
                    return Err(ExtensionFailure::new(format!(
                        "Provider {name}, model {}: extraBody must be an object",
                        model.id
                    )));
                }
            }
        }
        {
            let mut pending = self
                .registration_pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(pending) = pending.as_mut() {
                pending.providers.push(ProviderRegistrationChange::Register(
                    registration,
                    path.into(),
                ));
                return Ok(());
            }
        }
        let actions = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &state.provider_actions {
                Some(actions) => Arc::clone(actions),
                None => {
                    state.pending_providers.push((registration, path.into()));
                    return Ok(());
                }
            }
        };
        let name = registration.name().to_owned();
        actions.register_provider(registration, path)?;
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .registered_providers
            .insert(name, path.into());
        Ok(())
    }
    pub fn unregister_provider(&self, name: &str, path: &str) -> Result<(), ExtensionFailure> {
        self.assert_active()?;
        {
            let mut pending = self
                .registration_pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(pending) = pending.as_mut() {
                pending
                    .providers
                    .push(ProviderRegistrationChange::Unregister(
                        name.into(),
                        path.into(),
                    ));
                return Ok(());
            }
        }
        let actions = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .pending_providers
                .retain(|(registration, _)| registration.name() != name);
            state.provider_actions.clone()
        };
        if let Some(actions) = actions {
            actions.unregister_provider(name, path)?;
        }
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .registered_providers
            .remove(name);
        Ok(())
    }
    pub fn classify_read(&self, path: &Path, cwd: &Path) -> Option<CompactReadClassification> {
        let classifiers = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read_classifiers
            .clone();
        for (_, classifier) in classifiers {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| classifier(path, cwd))) {
                Ok(Some(classification)) => return Some(classification),
                Ok(None) => {}
                Err(_) => eprintln!("Read classifier failed: native classifier panicked"),
            }
        }
        None
    }
    pub fn bind(&self, actions: Arc<dyn ExtensionActions>) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .actions = Some(actions);
    }
    /// senpi `bindToolSearchCatalogForExtensionLoad` (senpi#9784): bind the read-only `tool_search` catalog
    /// reader onto the runtime owned by this extension load.
    pub fn bind_tool_search_catalog(&self, read_catalog: ToolSearchCatalogReader) {
        if self
            .registration_stale
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return;
        }
        let mut owner_slot = self
            .registration_catalog_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stale.is_some() {
            return;
        }
        let owner = state.next_catalog_owner_id;
        state.next_catalog_owner_id = owner.wrapping_add(1);
        state.tool_search_catalog = Some((owner, read_catalog));
        *owner_slot = Some(owner);
    }
    /// senpi `getToolSearchCatalog` (senpi#9784): a read-only snapshot of the discoverable entries in the
    /// session's `tool_search` catalog, or `[]` when it is inactive.
    pub fn tool_search_catalog(&self) -> Result<Vec<ToolSearchCatalogEntry>, ExtensionFailure> {
        self.assert_active()?;
        let (reader, actions) = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                state
                    .tool_search_catalog
                    .as_ref()
                    .map(|(_, reader)| Arc::clone(reader)),
                state.actions.clone(),
            )
        };
        Ok(reader
            .map(|read| read(actions.as_deref()))
            .unwrap_or_default())
    }
    fn actions(&self) -> Result<Arc<dyn ExtensionActions>, ExtensionFailure> {
        self.assert_active()?;
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .actions
            .clone()
            .ok_or_else(|| {
                ExtensionFailure::new("Extension actions are unavailable during registration")
            })
    }
    /// The bound session's tool exclusion entries; none before a session is bound. Fails once the
    /// runtime is retired.
    pub fn excluded_tool_names(&self) -> Result<Vec<String>, ExtensionFailure> {
        self.assert_active()?;
        let actions = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .actions
            .clone();
        actions.map_or_else(|| Ok(Vec::new()), |actions| actions.excluded_tool_names())
    }
    pub fn get_flag(&self, name: &str) -> Option<FlagValue> {
        self.assert_active_or_panic();
        let existing = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flags
            .get(name)
            .cloned();
        existing.or_else(|| {
            self.registration_pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(|pending| pending.flags.get(name).cloned())
        })
    }
    pub fn set_flag(&self, name: &str, value: FlagValue) {
        self.assert_active_or_panic();
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flags
            .insert(name.into(), value);
    }
    /// Snapshot of `runtime.flagValues`: every committed flag value (registered defaults and CLI overrides).
    pub fn flag_values(&self) -> BTreeMap<String, FlagValue> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flags
            .clone()
    }
}
pub struct ExtensionApi {
    pub cwd: PathBuf,
    pub profile: ExtensionSessionProfile,
    pub events: EventBus,
    pub runtime: ExtensionRuntime,
    pub registered: LoadedExtension,
}
impl ExtensionApi {
    pub fn new(
        registered: LoadedExtension,
        profile: ExtensionSessionProfile,
        mut events: EventBus,
        runtime: ExtensionRuntime,
    ) -> Self {
        events.bind_runtime(runtime.clone());
        Self {
            cwd: registered.registration_cwd.clone(),
            profile,
            events,
            runtime,
            registered,
        }
    }
    pub fn provide_eval_handle_host(&self, host: SharedEvalHandleHost) {
        if let Err(error) = self.runtime.provide_eval_handle_host(host) {
            std::panic::panic_any(error);
        }
    }
    /// `pi.registerSecretResolver` (senpi#7945): the resolver for one secret reference prefix, so a browser
    /// library in the eval kernel can fill a field by reference without the value reaching the model.
    ///
    /// # Errors
    /// Refuses a malformed prefix and a prefix another extension already owns. A loading extension stages
    /// the registration, so an extension that fails to load leaves no resolver behind.
    pub fn register_secret_resolver(
        &mut self,
        registration: crate::secret_fill::SecretResolverRegistration,
    ) -> Result<(), ExtensionFailure> {
        self.runtime
            .register_secret_resolver(&self.registered.identity.path, registration)
    }
    /// Registers one standalone kernel global during factory load, without publishing a tool (senpi#9082).
    /// A refused binding fails the load, as the upstream throw does.
    pub fn register_eval_binding(&mut self, binding: crate::eval_bindings::EvalBinding) {
        if let Err(error) = self.try_register_eval_binding(binding) {
            std::panic::panic_any(error);
        }
    }
    /// # Errors
    /// Refuses a name that is not a bare identifier, a reserved kernel global, a name another binding or a tool
    /// (or its declared kernel exports) owns, and a registration after the extension loaded.
    pub fn try_register_eval_binding(
        &mut self,
        binding: crate::eval_bindings::EvalBinding,
    ) -> Result<(), ExtensionFailure> {
        self.runtime
            .stage_eval_binding(&self.registered, binding.clone())?;
        self.registered.eval_bindings.push(binding);
        Ok(())
    }
    /// See [`ExtensionRuntime::get_eval_bindings`].
    pub fn get_eval_bindings(
        &self,
    ) -> Result<Vec<crate::eval_bindings::EvalBindingInfo>, ExtensionFailure> {
        self.runtime.get_eval_bindings()
    }
    /// See [`ExtensionRuntime::dispatch_eval_binding`].
    pub async fn dispatch_eval_binding(
        &self,
        name: &str,
        input: JsonValue,
        scope: crate::eval_bindings::EvalBindingScope,
    ) -> Result<JsonValue, ExtensionFailure> {
        self.runtime.dispatch_eval_binding(name, input, scope).await
    }
    /// Adds figures read only when a memory report is requested.
    ///
    /// # Errors
    /// Returns an error for a stale registration or a reserved report section name.
    pub fn register_memory_reporter(
        &self,
        name: &str,
        reporter: MemoryReporter,
    ) -> Result<(), ExtensionFailure> {
        self.runtime
            .register_memory_reporter(&self.registered.identity.path, name, reporter)
    }
    pub fn on(&mut self, event: EventKind, handler: ExtensionHandler) {
        self.on_with_options(event, handler, ExtensionHandlerOptions::default());
    }
    pub fn on_with_options(
        &mut self,
        event: EventKind,
        handler: ExtensionHandler,
        options: ExtensionHandlerOptions,
    ) {
        self.runtime.assert_active_or_panic();
        if let Some(tools) = options.tools {
            assert!(
                matches!(event, EventKind::ToolCall | EventKind::ToolResult)
                    && !tools.is_empty()
                    && tools.iter().all(|name| !name.trim().is_empty()),
                "Extension \"{}\": tools must be a non-empty list of tool names on tool_call or tool_result.",
                self.registered.identity.path
            );
        }
        let handlers = self.registered.handlers.entry(event).or_default();
        handlers.push(handler);
        self.registered
            .handler_options
            .entry(event)
            .or_default()
            .push(options);
        if self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            let mut state = self
                .runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.live_handlers.insert(
                (self.registered.identity.path.clone(), event),
                handlers.clone(),
            );
            state.live_handler_options.insert(
                (self.registered.identity.path.clone(), event),
                self.registered
                    .handler_options
                    .get(&event)
                    .cloned()
                    .unwrap_or_default(),
            );
        }
    }
    pub fn register_provider(
        &self,
        name: &str,
        config: ProviderConfig,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.register_provider(
            ProviderRegistration::Config {
                name: name.into(),
                config: Box::new(config),
            },
            &self.registered.identity.path,
        )
    }
    pub fn register_provider_with_options(
        &self,
        name: &str,
        options: ProviderConfigOptions,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.register_provider(
            ProviderRegistration::ConfigOptions {
                name: name.into(),
                options: Box::new(options),
            },
            &self.registered.identity.path,
        )
    }
    pub fn register_provider_object(
        &self,
        name: &str,
        mut config: ProviderObjectConfig,
    ) -> Result<(), ExtensionFailure> {
        if let Some(body) = config.extra_body {
            config.config.extra_body = Some(JsonValue::Object(body.into_iter().collect()));
        }
        if let Some(models) = &mut config.config.models {
            for model in models {
                if let Some(body) = config.model_extra_bodies.remove(&model.id) {
                    model.extra_body = Some(JsonValue::Object(body.into_iter().collect()));
                }
            }
        }
        self.register_provider(name, config.config)
    }
    pub fn register_native_provider(
        &self,
        provider: Arc<dyn maho_ai::models::Provider>,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.register_provider(
            ProviderRegistration::Native(provider),
            &self.registered.identity.path,
        )
    }
    pub fn unregister_provider(&self, name: &str) -> Result<(), ExtensionFailure> {
        self.runtime
            .unregister_provider(name, &self.registered.identity.path)
    }
    pub fn register_shortcut(
        &mut self,
        shortcut: &str,
        description: Option<String>,
        handler: ShortcutHandler,
    ) {
        self.runtime.assert_active_or_panic();
        self.registered.shortcuts.insert(
            shortcut.into(),
            ExtensionShortcut {
                shortcut: shortcut.into(),
                description,
                handler,
                extension_path: self.registered.identity.path.clone(),
            },
        );
        if self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            self.runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_shortcuts
                .insert(
                    self.registered.identity.path.clone(),
                    self.registered.shortcuts.clone(),
                );
        }
    }
    pub fn register_lazy_tool_activator(&mut self, activator: LazyToolActivator) {
        self.runtime.assert_active_or_panic();
        let actions = self
            .runtime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_actions
            .clone();
        if let Some(actions) = actions
            && let Err(error) = actions.register_lazy_tool_activator(Arc::clone(&activator))
        {
            std::panic::panic_any(error);
        }
        self.registered.lazy_tool_activators.push(activator);
    }
    pub fn register_native_tool_search_injection_failure_source(
        &mut self,
        source: NativeToolSearchInjectionFailureSource,
    ) {
        self.runtime.assert_active_or_panic();
        let actions = self
            .runtime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_actions
            .clone();
        if let Some(actions) = actions
            && let Err(error) =
                actions.register_native_tool_search_injection_failure_source(Arc::clone(&source))
        {
            std::panic::panic_any(error);
        }
        self.registered
            .native_tool_search_injection_failure_sources
            .push(source);
    }
    pub fn register_markdown_transformer(&mut self, transformer: MarkdownTransformer) {
        self.runtime.assert_active_or_panic();
        self.registered.markdown_transformer = Some(transformer.clone());
        if self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            self.runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_markdown_transformers
                .insert(self.registered.identity.path.clone(), transformer);
        }
    }
    pub fn register_read_classifier(
        &self,
        classifier: ReadClassifier,
    ) -> Result<ReadClassifierSubscription, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut state = self
            .runtime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = state.next_classifier_id;
        state.next_classifier_id = id.wrapping_add(1);
        state.read_classifiers.push((id, classifier));
        self.runtime
            .registration_classifiers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(id);
        Ok(ReadClassifierSubscription {
            state: Arc::clone(&self.runtime.state),
            id,
        })
    }
    pub fn rpc_handle(
        &mut self,
        name: &str,
        handler: ExtensionRpcRequestHandler,
    ) -> Result<(), ExtensionFailure> {
        self.rpc_handle_with_observe(name, handler, None)
    }
    /// `pi.rpc.handle(name, handler, { observe })` (senpi#7107): a handler registered with an observe scope
    /// is also reachable by `read_extension_state`, a session-less read that calls it with no request context.
    pub fn rpc_handle_with_observe(
        &mut self,
        name: &str,
        handler: ExtensionRpcRequestHandler,
        observe: Option<ExtensionRpcObserveScope>,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        let name = name.trim();
        if name.is_empty() {
            return Err(ExtensionFailure::new(
                "RPC extension request name must not be empty",
            ));
        }
        if self.registered.rpc_handlers.contains_key(name) {
            return Err(ExtensionFailure::new(format!(
                "RPC extension request handler already registered: {name}"
            )));
        }
        self.registered.rpc_handlers.insert(name.into(), handler);
        if let Some(scope) = observe {
            self.registered
                .rpc_observe_scopes
                .insert(name.into(), scope);
        }
        if self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            let mut state = self
                .runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .live_rpc_handlers
                .entry(self.registered.identity.path.clone())
                .or_default()
                .extend(self.registered.rpc_handlers.clone());
            // The scopes publish alongside, whether or not this call set one: an earlier observable handler of
            // this extension must not lose its scope when a later plain `rpc_handle` lands.
            state
                .live_rpc_observe_scopes
                .entry(self.registered.identity.path.clone())
                .or_default()
                .extend(self.registered.rpc_observe_scopes.clone());
        }
        Ok(())
    }
    pub fn register_fast_mode_action(
        &mut self,
        action: FastModeAction,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        if self.registered.fast_mode_action.is_some() {
            return Err(ExtensionFailure::new("Fast mode action already registered"));
        }
        self.registered.fast_mode_action = Some(action);
        Ok(())
    }
    pub fn rpc_emit(&self, name: &str, data: &JsonValue) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        let name = name.trim();
        if name.is_empty() {
            return Err(ExtensionFailure::new(
                "RPC extension event name must not be empty",
            ));
        }
        let event = JsonValue::Object(
            [
                (String::from("name"), JsonValue::String(name.into())),
                (String::from("data"), data.clone()),
            ]
            .into_iter()
            .collect(),
        );
        self.events.emit("senpi:extension-rpc-event", &event);
        Ok(())
    }
    pub fn register_tool(&mut self, definition: ToolDefinition) {
        if let Err(error) = self.try_register_tool(definition) {
            std::panic::panic_any(error);
        }
    }
    pub fn register_tool_with_extension_context(
        &mut self,
        definition: ToolDefinition,
        execute: ExtensionToolExecutor,
    ) -> Result<(), ExtensionFailure> {
        let name = definition.name.clone();
        self.try_register_tool(definition)?;
        let path = if self.registered.source_info.path.is_empty() {
            self.registered.identity.path.clone()
        } else {
            self.registered.source_info.path.clone()
        };
        let key = (path, name);
        let mut pending = self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pending) = pending.as_mut() {
            pending.tool_executors.insert(key, execute);
        } else {
            self.runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extension_tool_executors
                .insert(key, execute);
        }
        Ok(())
    }
    pub fn register_typed_tool<
        TArgs: serde::de::DeserializeOwned + Send + 'static,
        TDetails: serde::Serialize + Send + 'static,
    >(
        &mut self,
        definition: ToolDefinition,
        execute: TypedExtensionToolExecutor<TArgs, TDetails>,
    ) -> Result<(), ExtensionFailure> {
        self.register_tool_with_extension_context(
            definition,
            Arc::new(move |id, params, signal, update, context| {
                let execute = execute.clone();
                Box::pin(async move {
                    let params = serde_json::from_value(params)
                        .map_err(|error| ExtensionFailure::new(error.to_string()))?;
                    let update = update.map(|update| {
                        Arc::new(move |result: TypedAgentToolResult<TDetails>| {
                            update(result.into_agent_result()?);
                            Ok(())
                        }) as TypedToolUpdateCallback<TDetails>
                    });
                    execute(id, params, signal, update, context)
                        .await?
                        .into_agent_result()
                })
            }),
        )
    }
    pub fn register_tool_with_renderers<
        TState: Default + Send + 'static,
        TArgs: Clone + serde::de::DeserializeOwned + Send + 'static,
    >(
        &mut self,
        definition: ToolDefinition,
        renderers: ToolRenderers<TState, TArgs>,
    ) -> Result<(), ExtensionFailure> {
        let name = definition.name.clone();
        self.try_register_tool(definition)?;
        let renderers = Arc::new(renderers);
        self.registered.erased_tool_renderers.insert(
            name.clone(),
            erase_tool_renderers(Arc::clone(&renderers), self.cwd.clone()),
        );
        self.registered.tool_renderers.insert(name, renderers);
        self.publish_tools();
        Ok(())
    }
    pub fn register_tool_with_extension_context_and_renderers<
        TState: Default + Send + 'static,
        TArgs: Clone + serde::de::DeserializeOwned + Send + 'static,
    >(
        &mut self,
        definition: ToolDefinition,
        execute: ExtensionToolExecutor,
        renderers: ToolRenderers<TState, TArgs>,
    ) -> Result<(), ExtensionFailure> {
        let name = definition.name.clone();
        self.register_tool_with_extension_context(definition, execute)?;
        let renderers = Arc::new(renderers);
        self.registered.erased_tool_renderers.insert(
            name.clone(),
            erase_tool_renderers(Arc::clone(&renderers), self.cwd.clone()),
        );
        self.registered.tool_renderers.insert(name, renderers);
        self.publish_tools();
        Ok(())
    }
    pub fn try_register_tool(
        &mut self,
        definition: ToolDefinition,
    ) -> Result<(), ExtensionFailure> {
        let tool = self.validate_registered_tool(definition)?;
        self.install_staged_tools(vec![tool.clone()])?;
        self.record_registered_tool(tool);
        self.publish_tools();
        Ok(())
    }
    /// `registerTool` for each definition in order, with one session install and one publication for the whole
    /// batch: installing tool by tool re-resolved the active set and rebuilt the system prompt once per tool
    /// (lat-input/mcp-batch-register). A definition that fails validation ends the batch after the ones before it
    /// are installed and published, as the same sequence of single registrations would; when no definition is
    /// valid, or the session install fails, nothing of the batch is recorded, installed or published.
    pub fn try_register_tools_with_renderers<
        TState: Default + Send + 'static,
        TArgs: Clone + serde::de::DeserializeOwned + Send + 'static,
    >(
        &mut self,
        tools: Vec<(ToolDefinition, Option<ToolRenderers<TState, TArgs>>)>,
    ) -> Result<(), ExtensionFailure> {
        let mut staged = Vec::with_capacity(tools.len());
        let mut failure = None;
        for (definition, renderers) in tools {
            match self.validate_registered_tool(definition) {
                Ok(tool) => staged.push((tool, renderers)),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        if staged.is_empty() {
            return failure.map_or(Ok(()), Err);
        }
        self.install_staged_tools(staged.iter().map(|(tool, _)| tool.clone()).collect())?;
        for (tool, renderers) in staged {
            let name = tool.definition.name.clone();
            self.record_registered_tool(tool);
            if let Some(renderers) = renderers {
                let renderers = Arc::new(renderers);
                self.registered.erased_tool_renderers.insert(
                    name.clone(),
                    erase_tool_renderers(Arc::clone(&renderers), self.cwd.clone()),
                );
                self.registered.tool_renderers.insert(name, renderers);
            }
        }
        self.publish_tools();
        failure.map_or(Ok(()), Err)
    }
    /// Hands staged tools to the bound session, if any.
    fn install_staged_tools(&self, tools: Vec<RegisteredTool>) -> Result<(), ExtensionFailure> {
        let actions = self
            .runtime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_actions
            .clone();
        match actions {
            Some(actions) => actions.install_registered_tools(tools),
            None => Ok(()),
        }
    }
    /// Validates `definition` against this extension and resolves its source; changes nothing.
    fn validate_registered_tool(
        &self,
        definition: ToolDefinition,
    ) -> Result<RegisteredTool, ExtensionFailure> {
        self.runtime.assert_active()?;
        if definition.name == "tool_search" && self.registered.source_info.source != "builtin" {
            return Err(ExtensionFailure::new(
                "Tool name \"tool_search\" is reserved for the builtin tool-search extension.",
            ));
        }
        if !definition.parameters.is_object() {
            return Err(ExtensionFailure::new(format!(
                "Tool \"{}\" registered by extension \"{}\" must define an object parameter schema.",
                definition.name, self.registered.identity.path
            )));
        }
        self.runtime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .eval_bindings
            .check_tool(&self.registered.eval_bindings, &definition)?;
        let mut source_info = self.registered.source_info.clone();
        if source_info.path.is_empty() {
            source_info.path = self.registered.identity.path.clone();
        }
        Ok(RegisteredTool {
            definition,
            source_info,
        })
    }
    /// Records an installed tool in this extension's tool list, replacing the executor and renderers a previous
    /// registration of the same name left.
    fn record_registered_tool(&mut self, tool: RegisteredTool) {
        let key = (tool.source_info.path.clone(), tool.definition.name.clone());
        let mut pending = self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pending) = pending.as_mut() {
            pending.tool_executors.remove(&key);
        } else {
            self.runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extension_tool_executors
                .remove(&key);
        }
        drop(pending);
        self.registered.tool_renderers.remove(&tool.definition.name);
        self.registered
            .erased_tool_renderers
            .remove(&tool.definition.name);
        if let Some(existing) = self
            .registered
            .tools
            .iter_mut()
            .find(|t| t.definition.name == tool.definition.name)
        {
            *existing = tool;
        } else {
            self.registered.tools.push(tool);
        }
    }
    fn publish_tools(&self) {
        let mut pending = self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pending) = pending.as_mut() {
            pending.tools.insert(
                self.registered.identity.path.clone(),
                self.registered.tools.clone(),
            );
            pending.tool_renderers.insert(
                self.registered.identity.path.clone(),
                self.registered.tool_renderers.clone(),
            );
            pending.erased_tool_renderers.insert(
                self.registered.identity.path.clone(),
                self.registered.erased_tool_renderers.clone(),
            );
        } else {
            let mut state = self
                .runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.live_tools.insert(
                self.registered.identity.path.clone(),
                self.registered.tools.clone(),
            );
            state.live_tool_renderers.insert(
                self.registered.identity.path.clone(),
                self.registered.tool_renderers.clone(),
            );
            state.live_erased_tool_renderers.insert(
                self.registered.identity.path.clone(),
                self.registered.erased_tool_renderers.clone(),
            );
            state.tool_generation += 1;
        }
    }
    pub fn register_command(
        &mut self,
        name: &str,
        description: Option<String>,
        argument_hint: Option<String>,
        handler: CommandHandler,
    ) {
        self.runtime.assert_active_or_panic();
        self.registered.command_context_handlers.remove(name);
        self.registered.command_argument_completions.remove(name);
        let command = RegisteredCommand {
            name: name.into(),
            source_info: self.registered.source_info.clone(),
            description,
            argument_hint,
            handler,
        };
        if let Some(existing) = self.registered.commands.iter_mut().find(|c| c.name == name) {
            *existing = command;
        } else {
            self.registered.commands.push(command);
        }
        self.publish_commands();
    }
    fn publish_commands(&self) {
        if self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            let mut state = self
                .runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.live_commands.insert(
                self.registered.identity.path.clone(),
                (
                    self.registered.commands.clone(),
                    self.registered.command_context_handlers.clone(),
                ),
            );
            state.live_command_argument_completions.insert(
                self.registered.identity.path.clone(),
                self.registered.command_argument_completions.clone(),
            );
        }
    }
    pub fn register_command_with_completions(
        &mut self,
        name: &str,
        description: Option<String>,
        argument_hint: Option<String>,
        handler: CommandHandler,
        completions: CommandArgumentCompletions,
    ) {
        self.register_command(name, description, argument_hint, handler);
        self.registered
            .command_argument_completions
            .insert(name.into(), completions);
        self.publish_commands();
    }
    /// Registers a command carrying BOTH a command-context handler and argument completions in one
    /// call: `register_command_with_context` and `register_command_with_completions` each clear the
    /// other half via `register_command`, so this installs both without clearing either.
    pub fn register_command_with_context_and_completions(
        &mut self,
        name: &str,
        description: Option<String>,
        argument_hint: Option<String>,
        handler: CommandContextHandler,
        completions: CommandArgumentCompletions,
    ) {
        self.register_command(
            name,
            description,
            argument_hint,
            Arc::new(|_, _| {
                Box::pin(async {
                    Err(ExtensionFailure::new(
                        "Command requires a command-capable context",
                    ))
                })
            }),
        );
        self.registered
            .command_context_handlers
            .insert(name.into(), handler);
        self.registered
            .command_argument_completions
            .insert(name.into(), completions);
        self.publish_commands();
    }
    pub fn register_command_with_context(
        &mut self,
        name: &str,
        description: Option<String>,
        argument_hint: Option<String>,
        handler: CommandContextHandler,
    ) {
        self.register_command(
            name,
            description,
            argument_hint,
            Arc::new(|_, _| {
                Box::pin(async {
                    Err(ExtensionFailure::new(
                        "Command requires a command-capable context",
                    ))
                })
            }),
        );
        self.registered
            .command_context_handlers
            .insert(name.into(), handler);
        self.publish_commands();
    }
    pub fn register_config_watch(&mut self, registration: RegisteredConfigWatch) {
        self.runtime.assert_active_or_panic();
        if let Some(existing) = self
            .registered
            .config_watch_registrations
            .iter_mut()
            .find(|existing| existing.id == registration.id)
        {
            *existing = registration.clone();
        } else {
            self.registered
                .config_watch_registrations
                .push(registration.clone());
        }
        self.events
            .publish_config_watch(&self.registered.identity.path, registration);
    }
    pub fn on_config_watch_registration(
        &self,
        listener: ConfigWatchRegistrationListener,
    ) -> BusSubscription {
        self.events.on_native::<(String, RegisteredConfigWatch)>(
            CONFIG_WATCH_REGISTER_CHANNEL,
            Arc::new(move |(path, registration)| listener(path, registration)),
        )
    }
    pub fn register_flag(&mut self, name: &str, kind: FlagType, description: Option<String>) {
        self.register_flag_with_hidden(name, kind, description, false);
    }
    /// Registers a flag that is accepted on the command line but omitted from every user-facing
    /// surface. Used by extensions whose whole command line presence is meant to be unlisted.
    pub fn register_flag_hidden(
        &mut self,
        name: &str,
        kind: FlagType,
        description: Option<String>,
    ) {
        self.register_flag_with_hidden(name, kind, description, true);
    }
    fn register_flag_with_hidden(
        &mut self,
        name: &str,
        kind: FlagType,
        description: Option<String>,
        hidden: bool,
    ) {
        self.runtime.assert_active_or_panic();
        let default = match &kind {
            FlagType::Boolean { default } => default.map(FlagValue::Boolean),
            FlagType::String { default } => default.clone().map(FlagValue::String),
        };
        if let Some(value) = default {
            self.runtime.register_flag_default(name, value);
        }
        let flag = ExtensionFlag {
            name: name.into(),
            description,
            kind,
            extension_path: self.registered.identity.path.clone(),
            hidden,
        };
        if let Some(existing) = self.registered.flags.iter_mut().find(|f| f.name == name) {
            *existing = flag;
        } else {
            self.registered.flags.push(flag);
        }
        if self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            self.runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_flags
                .insert(
                    self.registered.identity.path.clone(),
                    self.registered.flags.clone(),
                );
        }
    }
    pub fn get_flag(&self, name: &str) -> Option<FlagValue> {
        self.runtime.assert_active_or_panic();
        if self.registered.flags.iter().any(|flag| flag.name == name) {
            self.runtime.get_flag(name)
        } else {
            None
        }
    }
    pub fn set_flag(&self, name: &str, value: FlagValue) {
        self.runtime.set_flag(name, value);
    }
    pub fn register_message_renderer(&mut self, custom_type: &str, renderer: MessageRenderer) {
        self.runtime.assert_active_or_panic();
        self.registered
            .message_renderers
            .insert(custom_type.into(), renderer);
        if self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            self.runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_message_renderers
                .insert(
                    self.registered.identity.path.clone(),
                    self.registered.message_renderers.clone(),
                );
        }
    }
    pub fn register_entry_renderer(
        &mut self,
        custom_type: &str,
        renderer: EntryRenderer,
        options: EntryRendererOptions,
    ) {
        self.register_entry_renderer_optional(custom_type, renderer, Some(options));
    }
    pub fn register_entry_renderer_optional(
        &mut self,
        custom_type: &str,
        renderer: EntryRenderer,
        options: Option<EntryRendererOptions>,
    ) {
        self.runtime.assert_active_or_panic();
        self.registered
            .entry_renderers
            .insert(custom_type.into(), renderer);
        if let Some(options) = options {
            self.registered
                .entry_renderer_options
                .insert(custom_type.into(), options);
        } else {
            self.registered.entry_renderer_options.remove(custom_type);
        }
        if self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            let renderers = self
                .registered
                .entry_renderers
                .iter()
                .map(|(name, renderer)| {
                    (
                        name.clone(),
                        (
                            renderer.clone(),
                            self.registered.entry_renderer_options.get(name).cloned(),
                        ),
                    )
                })
                .collect();
            self.runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_entry_renderers
                .insert(self.registered.identity.path.clone(), renderers);
        }
    }
    pub fn register_mcp_server(&mut self, name: &str, config: McpServerDeclaration) {
        if let Err(error) = self.try_register_mcp_server(name, config) {
            std::panic::panic_any(error);
        }
    }
    pub fn try_register_mcp_server(
        &mut self,
        name: &str,
        config: McpServerDeclaration,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        for (field, value) in [
            ("idleTimeoutMin", config.idle_timeout_min),
            ("requestTimeoutMs", config.request_timeout_ms),
            ("connectTimeoutMs", config.connect_timeout_ms),
            ("startupTimeoutMs", config.startup_timeout_ms),
        ] {
            if value.is_some_and(|value| !value.is_finite()) {
                return Err(ExtensionFailure::new(format!(
                    "Invalid MCP server declaration \"{name}\": {field}: must be number"
                )));
            }
        }
        if config.enabled != Some(false) {
            let transport = config.transport.unwrap_or_else(|| {
                if config.url.as_ref().is_some_and(|url| !url.is_empty()) {
                    McpTransport::Http
                } else {
                    McpTransport::Stdio
                }
            });
            let (field, endpoint, kind) = match transport {
                McpTransport::Stdio => ("command", config.command.as_deref(), "stdio"),
                McpTransport::Http => ("url", config.url.as_deref(), "http"),
            };
            if endpoint.is_none_or(|endpoint| endpoint.trim().is_empty()) {
                return Err(ExtensionFailure::new(format!(
                    "Invalid MCP server declaration \"{name}\": mcpServers.{name}.{field}: Required for enabled {kind} server"
                )));
            }
        }
        let declaration = RegisteredMcpServerDeclaration {
            name: name.into(),
            config,
            extension_path: self.registered.identity.path.clone(),
            registration_cwd: self.cwd.clone(),
        };
        if let Some(existing) = self
            .registered
            .mcp_servers
            .iter_mut()
            .find(|s| s.name == name)
        {
            *existing = declaration;
        } else {
            self.registered.mcp_servers.push(declaration);
        }
        if self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            self.runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_mcp_servers
                .insert(
                    self.registered.identity.path.clone(),
                    self.registered.mcp_servers.clone(),
                );
        }
        Ok(())
    }
    pub fn register_removed_tool_hint(&mut self, name: &str, hint: &str) {
        self.runtime.assert_active_or_panic();
        let actions = self
            .runtime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_actions
            .clone();
        if let Some(actions) = actions
            && let Err(error) = actions.register_removed_tool_hint(name, hint)
        {
            std::panic::panic_any(error);
        }
        self.registered
            .removed_tool_hints
            .insert(name.into(), hint.into());
    }
    pub fn register_filesystem_policy(&mut self, policy: FilesystemPolicy) {
        self.runtime.assert_active_or_panic();
        self.registered.filesystem_policies.push(policy);
        if self
            .runtime
            .registration_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            self.runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_filesystem_policies
                .insert(
                    self.registered.identity.path.clone(),
                    self.registered.filesystem_policies.clone(),
                );
        }
    }
    pub fn lifecycle(&self) -> crate::LazyLifecycleApi {
        let runtime = self.runtime.clone();
        crate::create_lifecycle_api(move || runtime.actions()?.lifecycle())
    }
    pub async fn send_itemized_message(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
        items: Vec<SendMessageItem>,
    ) -> Result<Option<Vec<SendMessageReceipt>>, ExtensionFailure> {
        self.runtime
            .actions()?
            .send_itemized_message(message, options, items)
            .await
    }
    pub fn arm_tool_barrier(&self, spec: JsonValue) -> Result<(), ExtensionFailure> {
        self.runtime.actions()?.arm_tool_barrier(spec)
    }
    pub fn release_tool_barrier(&self, id: &str) -> Result<bool, ExtensionFailure> {
        self.runtime.actions()?.release_tool_barrier(id)
    }
    pub fn relocation_offered(&self) -> Result<bool, ExtensionFailure> {
        self.runtime.actions()?.relocation_offered()
    }
    pub async fn relocation_targets(&self) -> Result<JsonValue, ExtensionFailure> {
        self.runtime.actions()?.relocation_targets().await
    }
    pub async fn request_relocation(
        &self,
        request: JsonValue,
    ) -> Result<JsonValue, ExtensionFailure> {
        self.runtime.actions()?.request_relocation(request).await
    }
    pub fn send_message(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.actions()?.send_message(message, options)
    }
    /// See [`ExtensionActions::continue_interrupted_turn`].
    pub fn continue_interrupted_turn(
        &self,
        message: CustomMessage,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.actions()?.continue_interrupted_turn(message)
    }
    pub fn send_message_with_receipt(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<MessageDeliveryReceipt, ExtensionFailure> {
        self.runtime
            .actions()?
            .send_message_with_receipt(message, options)
    }
    pub fn send_user_message(
        &self,
        content: UserMessageContent,
        options: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        let origin = self.runtime.take_input_origin();
        self.runtime
            .actions()?
            .send_user_message_with_origin(content, options, origin)
    }
    /// Registers a file-backed child module under `registration.id`.
    ///
    /// # Errors
    /// Fails for a stale registration or an invalid registration.
    pub fn register_child_module(
        &mut self,
        registration: ChildModuleRegistration,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        validate_child_module_registration(&registration)?;
        let id = registration.id.clone();
        self.registered.child_modules.insert(
            id,
            RegisteredChildModule {
                registration,
                source_info: self.registered.source_info.clone(),
            },
        );
        Ok(())
    }
    /// Redacts `text` for upload with the host's redactor; `None` when the host has none.
    ///
    /// # Errors
    /// Fails for a stale registration or when actions are not bound.
    pub fn redact_for_upload(
        &self,
        text: &str,
        extra_literals: &[String],
    ) -> Result<Option<UploadRedaction>, ExtensionFailure> {
        Ok(self
            .runtime
            .actions()?
            .redact_for_upload(text, extra_literals))
    }
    pub fn host_version(&self) -> Result<Option<String>, ExtensionFailure> {
        Ok(self.runtime.actions()?.host_version())
    }
    pub fn get_subscription_limits(&self) -> Result<Vec<AccountLimits>, ExtensionFailure> {
        Ok(self.runtime.actions()?.get_subscription_limits())
    }
    pub fn on_subscription_limits(
        &self,
        listener: SubscriptionLimitsListener,
    ) -> Result<Option<UiUnsubscribe>, ExtensionFailure> {
        Ok(self.runtime.actions()?.on_subscription_limits(listener))
    }
    pub fn append_entry(
        &self,
        custom_type: &str,
        data: Option<JsonValue>,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.actions()?.append_entry(custom_type, data)
    }
    pub fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        self.runtime.actions()?.get_all_tools()
    }
    /// senpi `pi.getToolSearchCatalog()` (senpi#9784): a read-only snapshot of the discoverable entries in the
    /// session's `tool_search` catalog, or `[]` when it is inactive.
    pub fn get_tool_search_catalog(&self) -> Result<Vec<ToolSearchCatalogEntry>, ExtensionFailure> {
        self.runtime.tool_search_catalog()
    }

    pub fn has_tool(&self, name: &str) -> Result<bool, ExtensionFailure> {
        self.runtime.actions()?.has_tool(name)
    }
    pub fn set_session_name(&self, name: &str) -> Result<(), ExtensionFailure> {
        self.runtime.session_actions()?.set_session_name(name)
    }
    pub fn get_session_name(&self) -> Result<Option<String>, ExtensionFailure> {
        self.runtime.session_actions()?.get_session_name()
    }
    pub fn set_label(&self, entry_id: &str, label: Option<&str>) -> Result<(), ExtensionFailure> {
        self.runtime.session_actions()?.set_label(entry_id, label)
    }
    pub fn get_active_tools(&self) -> Result<Vec<String>, ExtensionFailure> {
        self.runtime.session_actions()?.get_active_tools()
    }
    pub fn set_active_tools(&self, names: Vec<String>) -> Result<(), ExtensionFailure> {
        self.runtime.session_actions()?.set_active_tools(names)
    }
    pub fn set_active_tools_with_options(
        &self,
        names: Vec<String>,
        options: SetActiveToolsOptions,
    ) -> Result<(), ExtensionFailure> {
        self.runtime
            .session_actions()?
            .set_active_tools_with_options(names, options)
    }
    pub fn refresh_tools(&self) -> Result<(), ExtensionFailure> {
        self.runtime.session_actions()?.refresh_tools()
    }
    pub fn get_commands(&self) -> Result<Vec<SlashCommandInfo>, ExtensionFailure> {
        self.runtime.session_actions()?.get_commands()
    }
    pub async fn set_model(&self, model: Model) -> Result<bool, ExtensionFailure> {
        let result = self.runtime.session_actions()?.set_model(model).await?;
        self.runtime.assert_active()?;
        Ok(result)
    }
    pub fn get_thinking_level(&self) -> Result<ThinkingLevel, ExtensionFailure> {
        self.runtime.session_actions()?.get_thinking_level()
    }
    pub fn set_thinking_level(&self, level: ThinkingLevel) -> Result<(), ExtensionFailure> {
        self.runtime.session_actions()?.set_thinking_level(level)
    }
    pub async fn set_session_model(&self, model: Model) -> Result<bool, ExtensionFailure> {
        let result = self
            .runtime
            .session_actions()?
            .set_session_model(model)
            .await?;
        self.runtime.assert_active()?;
        Ok(result)
    }
    pub fn set_session_thinking_level(&self, level: ThinkingLevel) -> Result<(), ExtensionFailure> {
        self.runtime
            .session_actions()?
            .set_session_thinking_level(level)
    }
    pub fn get_model_thinking_level(&self) -> Result<ModelThinkingLevel, ExtensionFailure> {
        self.runtime.session_actions()?.get_model_thinking_level()
    }
    pub fn set_model_thinking_level(
        &self,
        level: ModelThinkingLevel,
    ) -> Result<(), ExtensionFailure> {
        self.runtime
            .session_actions()?
            .set_model_thinking_level(level)
    }
    pub fn set_session_model_thinking_level(
        &self,
        level: ModelThinkingLevel,
    ) -> Result<(), ExtensionFailure> {
        self.runtime
            .session_actions()?
            .set_session_model_thinking_level(level)
    }
    pub fn set_session_fast_mode(&self, enabled: bool) -> Result<(), ExtensionFailure> {
        self.runtime
            .session_actions()?
            .set_session_fast_mode(enabled)
    }
    pub async fn execute_tool(
        &self,
        name: &str,
        params: JsonValue,
        options: ExecuteToolOptions,
    ) -> Result<maho_agent::types::AgentToolResult, ExecuteToolError> {
        let actions = self
            .runtime
            .session_actions()
            .map_err(|error| ExecuteToolError {
                code: ExecuteToolErrorCode::Blocked,
                tool_name: name.into(),
                message: error.message,
                active_tools: Vec::new(),
            })?;
        let result = actions.execute_tool(name, params, options).await?;
        self.runtime
            .assert_active()
            .map_err(|error| ExecuteToolError {
                code: ExecuteToolErrorCode::Blocked,
                tool_name: name.into(),
                message: error.message,
                active_tools: Vec::new(),
            })?;
        Ok(result)
    }
    pub async fn exec(
        &self,
        command: &str,
        args: &[String],
        options: ExecOptions,
    ) -> Result<ExecResult, ExtensionFailure> {
        let result = self
            .runtime
            .session_actions()?
            .exec(command, args, &self.cwd, options)
            .await?;
        self.runtime.assert_active()?;
        Ok(result)
    }
}

pub const RUNTIME_EXTENSION_PATH: &str = "<runtime>";
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionError {
    pub extension_path: String,
    pub event: String,
    pub error: String,
    /// Kept for programmatic listeners and the debug log; hosts never render it (senpi#4990).
    pub stack: Option<String>,
    /// Present when the failure carried the user-facing contract (see `UserFacingError`).
    pub user_facing: Option<crate::user_facing_error::UserFacingErrorInfo>,
}

/// Additional session-owned events from agent-session.ts:312-494. Agent lifecycle events
/// retain the real agent union; open records stay data, with no dependency on maho-core.
#[derive(Clone, Debug)]
// `Agent(AgentEvent)` is the largest variant; boxing it would touch every event matcher.
#[allow(clippy::large_enum_variant)]
pub enum AgentSessionEvent {
    Agent(AgentEvent),
    AgentEnd {
        messages: Vec<AgentMessage>,
        aborted: bool,
        will_retry: bool,
        abort_source: Option<AbortSource>,
    },
    MessageUpdate {
        message: AgentMessage,
        assistant_message_event: JsonValue,
    },
    AgentSettled,
    AgentIdle,
    SessionAbort {
        abort_source: Option<AbortSource>,
        abort_cause: Option<HostShutdownCause>,
    },
    ResumeCompactionRequired {
        projection: JsonValue,
        notice: String,
    },
    ResumeContextReduced {
        tokens_before: u64,
        tokens_after: u64,
        dropped_entries: usize,
        notice: String,
    },
    ContinuationError {
        error_message: String,
    },
    /// The active provider request received no bytes since `silent_since` (epoch ms), or resumed
    /// (`None`) (senpi#4608).
    ProviderWait {
        silent_since: Option<i64>,
    },
    SkillInvocation {
        skills: Vec<SkillInvocation>,
    },
    CommandInvocation {
        command: JsonValue,
    },
    QueueUpdate {
        steering: Vec<String>,
        follow_up: Vec<String>,
        ordered: Vec<QueuedInput>,
    },
    CompactionStart {
        reason: CompactionReason,
        request_id: Option<String>,
    },
    CompactionProgress {
        reason: CompactionReason,
        delta: Option<String>,
        text: Option<String>,
    },
    EntryAppended {
        entry: SessionEntry,
    },
    SessionInfoChanged {
        name: Option<String>,
    },
    ToolHookStatus(ToolHookLifecycleEvent),
    SystemPromptChange {
        system_prompt: String,
        previous_system_prompt: String,
        system_prompt_name: Option<String>,
        model: Model,
        previous_model: Option<Model>,
    },
    ThinkingLevelChanged {
        level: ThinkingLevel,
        thinking_selection: Option<maho_ai::types::ThinkingSelection>,
    },
    HighReasoningWarning {
        model_id: String,
        provider: String,
        thinking_level: ThinkingLevel,
    },
    SettingsSourceSelected {
        selection: JsonValue,
    },
    ModelChanged {
        model: Model,
        thinking_level: ThinkingLevel,
        source: ModelSelectSource,
        /// The durable effect id of the RPC selection that caused this change, if any (senpi#8714).
        effect_id: Option<String>,
    },
    ModelChangeRejected {
        model: Model,
        reason: String,
        detail: String,
        budget: Option<ModelBudget>,
    },
    ModelChangeSkipped {
        model: Model,
        budget: ModelBudget,
        direction: String,
    },
    ModelChangePending {
        model: Model,
        budget: ModelBudget,
        notice: String,
    },
    /// A held model switch could not land or was superseded (senpi#8714).
    ModelChangeCancelled {
        effect_id: Option<String>,
        reason: String,
        detail: Option<String>,
    },
    ServiceTierChanged {
        tier: Option<ServiceTier>,
        fast_mode: bool,
    },
    SessionSettingsChanged {
        steering_mode: String,
        follow_up_mode: String,
        auto_compaction_enabled: bool,
    },
    CompactionEnd {
        reason: CompactionReason,
        result: Option<CompactionResult>,
        aborted: bool,
        will_retry: bool,
        request_id: Option<String>,
        accepted: Option<bool>,
        rejection_cause: Option<CompactionRejectionCause>,
        error_message: Option<String>,
    },
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    AutoRetryEnd {
        success: bool,
        attempt: u32,
        final_error: Option<String>,
    },
    RetryFallbackApplied {
        from: String,
        to: String,
        chain_key: String,
        reason: String,
        /// `turn`: the fallback ends with this turn; `session`: an opted-in revert policy keeps it (senpi#7989).
        scope: String,
        /// Set when a usage limit caused the switch: `Model` binds one model, `Account` the whole provider.
        limit: Option<maho_ai::types::UsageLimitScope>,
    },
    RetryFallbackSucceeded {
        model: String,
        chain_key: String,
    },
    RetryFallbackReverted {
        from: String,
        to: String,
        /// `fallback-unusable`: the fallback could not serve (billing or an account limit), so the session returned
        /// early.
        cause: Option<String>,
    },
    RetryFallbackExhausted {
        chain_key: String,
        last_error: String,
    },
    /// senpi `retry_fallback_unavailable` (senpi#8758): a usage limit or spent account ended the turn and no
    /// fallback chain governs the model (none configured, an empty chain, or `modelFallback` off), so every later
    /// turn fails the same way until the limit resets or the model changes. `reset_at` is the epoch ms the provider
    /// named, when it named one.
    RetryFallbackUnavailable {
        model: String,
        error: String,
        reset_at: Option<u64>,
    },
    ServerFallbackAborted {
        from: String,
        to: String,
        chain_configured: bool,
    },
    AuthLoginUrl {
        provider: String,
        url: String,
    },
    AuthLoginEnd {
        provider: String,
        success: bool,
        error: Option<String>,
    },
    SummarizationRetryScheduled {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    SummarizationRetryAttemptStart {
        source: String,
        reason: Option<CompactionReason>,
    },
    SummarizationRetryFinished,
    RetryProbeScheduled {
        selector: String,
        at_ms: u64,
        probe_index: u8,
    },
    RetryProbeResult {
        selector: String,
        ok: bool,
        error_message: Option<String>,
    },
    /// senpi `model_config_error` (senpi#4282): the route does not serve the model, so it is never retried or
    /// fallen back; reported once per session and model. `error_excerpt` is at most 500 characters.
    ModelConfigError {
        model: String,
        provider: String,
        error_excerpt: String,
    },
    /// senpi `session_recovered` (senpi#4295): a torn session-file tail was set aside. Replayed to later subscribers
    /// until the next prompt, so the person is told once wherever they look. `cause` is `disk_full`,
    /// `write_failed`, `file_missing` or `unknown`. `file_missing` means the session file vanished while the session
    /// ran (mhc only): nothing was cut, `backup_path` is the session file and `dropped_bytes` is 0.
    SessionRecovered {
        cause: String,
        backup_path: String,
        dropped_bytes: u64,
        notice: String,
    },
    /// senpi `session_tool_child`: `state` is "spawned" | "exited" | "respawned"; `pid` is -1 when the child has none.
    SessionToolChild {
        state: String,
        generation: u64,
        pid: i64,
    },
    /// senpi `offload_module_stuck` (`StuckModuleNotice`).
    OffloadModuleStuck {
        module_path: String,
        export: String,
        deadline_ms: u64,
        files: Vec<String>,
        notice: String,
    },
    /// senpi `turn_deadline_stop` (senpi#8804): the turn's inactivity lease or max runtime fired and its stop
    /// began, so a client stops showing the run as working; the run settles after it. `kind` is "inactivity" or
    /// "max_runtime" (senpi `TurnDeadline.kind`).
    TurnDeadlineStop {
        kind: String,
        limit_ms: u64,
        elapsed_ms: u64,
    },
    BashExecutionUpdate {
        id: Option<String>,
        delta: String,
    },
    SessionPaused {
        pause_seq: u64,
        kind: String,
        at: String,
        notice_count: usize,
        persisted: bool,
    },
    SessionResumed {
        pause_seq: u64,
        cause: String,
        at: String,
    },
    SessionNotice {
        notice_ids: Vec<String>,
        notice_count: usize,
        disposition: String,
    },
}
#[derive(Clone, Debug)]
pub struct SkillInvocation {
    pub name: String,
    pub path: String,
    pub syntax: String,
}
#[derive(Clone, Debug)]
pub struct QueuedInput {
    pub text: String,
    pub mode: StreamingBehavior,
    pub enqueue_order: u64,
    /// senpi `queuedId`: the id `dequeue_message` / `edit_queued_message` name (`q_<n>`).
    pub queued_id: String,
    /// senpi `revision`: 1 when queued, +1 on every edit (senpi#3459).
    pub revision: u64,
    pub client_message_id: Option<String>,
}
#[derive(Clone, Debug)]
pub struct ModelBudget {
    pub context_window: u64,
    pub live_context_tokens: u64,
    pub required_tokens: u64,
    pub shortfall_tokens: u64,
    pub safety_margin_profile: Option<String>,
    pub kept_first_message_tokens: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolHookName {
    PreToolUse,
    PostToolUse,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolHookStatus {
    Completed,
    Blocked,
    Failed,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolHookPhase {
    Start,
    Update,
    End {
        completed_at: u64,
        status: ToolHookStatus,
        error_message: Option<String>,
    },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolHookLifecycleEvent {
    pub hook_run_id: String,
    pub hook_name: ToolHookName,
    pub tool_name: String,
    pub tool_call_id: String,
    pub extension_path: String,
    pub status_message: String,
    pub started_at: u64,
    pub phase: ToolHookPhase,
}

#[cfg(test)]
mod memory_reporter_tests {
    use super::*;

    fn api(runtime: ExtensionRuntime) -> ExtensionApi {
        ExtensionApi::new(
            LoadedExtension::new("<memory-test>", PathBuf::new(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            runtime,
        )
    }

    #[test]
    fn reporter_registration_is_lazy_and_committed_before_publication() {
        // Given
        let runtime = ExtensionRuntime::default();
        let api = api(runtime.registration_scope());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        api.register_memory_reporter(
            "cache",
            Arc::new(move || {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                [("bytes".into(), 42)].into()
            }),
        )
        .expect("register");
        assert!(runtime.memory_reporters("<memory-test>").is_empty());
        // When
        api.runtime.commit_registration().expect("commit");
        // Then
        let reporters = runtime.memory_reporters("<memory-test>");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(reporters.len(), 1);
        assert_eq!(reporters[0].name, "cache");
        assert_eq!((reporters[0].reporter)()["bytes"], 42);
    }

    #[test]
    fn failed_factory_reporters_never_publish() {
        // Given
        let runtime = ExtensionRuntime::default();
        let api = api(runtime.registration_scope());
        api.register_memory_reporter("cache", Arc::new(BTreeMap::new))
            .expect("register");
        // When
        api.runtime.invalidate_registration("factory failed");
        // Then
        assert!(runtime.memory_reporters("<memory-test>").is_empty());
        assert!(api.runtime.commit_registration().is_err());
        assert!(
            api.register_memory_reporter("late", Arc::new(BTreeMap::new))
                .is_err()
        );
    }

    #[test]
    fn reserved_names_cannot_be_registered() {
        // Given
        let runtime = ExtensionRuntime::default();
        let api = api(runtime.clone());
        // When
        let rejected: Vec<_> = RESERVED_MEMORY_REPORT_KEYS
            .iter()
            .map(|name| {
                api.register_memory_reporter(name, Arc::new(BTreeMap::new))
                    .is_err()
            })
            .collect();
        // Then
        assert!(rejected.into_iter().all(|rejected| rejected));
        assert!(runtime.memory_reporters("<memory-test>").is_empty());
    }

    #[test]
    fn late_registration_replaces_same_extension_reporter_without_holding_read_lock() {
        // Given
        let runtime = ExtensionRuntime::default();
        let api = api(runtime.registration_scope());
        api.register_memory_reporter("cache", Arc::new(|| [("bytes".into(), 99)].into()))
            .expect("register");
        api.runtime.commit_registration().expect("commit");
        let reentrant = runtime.clone();
        // When
        api.register_memory_reporter(
            "cache",
            Arc::new(move || {
                let count = reentrant.memory_reporters("<memory-test>").len();
                [("bytes".into(), count)].into()
            }),
        )
        .expect("replace");
        // Then
        let reporters = runtime.memory_reporters("<memory-test>");
        assert_eq!(reporters.len(), 1);
        assert_eq!((reporters[0].reporter)()["bytes"], 1);
    }

    #[test]
    fn invalidation_releases_reporter_captures() {
        // Given
        let runtime = ExtensionRuntime::default();
        let api = api(runtime.clone());
        let captured = Arc::new(());
        let weak = Arc::downgrade(&captured);
        api.register_memory_reporter(
            "cache",
            Arc::new(move || {
                let _capture = &captured;
                BTreeMap::new()
            }),
        )
        .expect("register");
        // When
        runtime.invalidate("reloaded");
        // Then
        assert!(weak.upgrade().is_none());
        assert!(runtime.memory_reporters("<memory-test>").is_empty());
    }

    /// senpi#9784: another extension's failed load or unload must not clear the `tool_search` catalog
    /// its owner bound; only the owner's own invalidation clears it.
    #[test]
    fn a_failed_registration_keeps_another_extensions_tool_search_catalog() {
        let runtime = ExtensionRuntime::default();
        let owner = api_for_path("tool-search", runtime.registration_scope());
        owner.runtime.bind_tool_search_catalog(Arc::new(|_| {
            vec![ToolSearchCatalogEntry {
                name: "read_docs".into(),
                label: "Read docs".into(),
                source: ToolSearchCatalogSource::Extension,
                group: "docs".into(),
                owner_label: "builtin:docs".into(),
                aliases: vec![],
                description: None,
            }]
        }));
        owner.runtime.commit_registration().expect("commit owner");
        let other = api_for_path("other", runtime.registration_scope());
        other.runtime.invalidate_registration("factory failed");
        assert_eq!(
            runtime.tool_search_catalog().expect("catalog").len(),
            1,
            "another extension's failure leaves the bound catalog"
        );
        owner.runtime.invalidate_registration("unloaded");
        assert!(runtime.tool_search_catalog().expect("catalog").is_empty());
        // A binding into an already stale runtime is ignored.
        let stale = api_for_path("stale", runtime.registration_scope());
        stale.runtime.invalidate_registration("factory failed");
        stale
            .runtime
            .bind_tool_search_catalog(Arc::new(|_| Vec::<ToolSearchCatalogEntry>::new()));
        assert!(
            runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tool_search_catalog
                .is_none()
        );
        // A whole-generation retire still clears the catalog unconditionally and refuses rebinding.
        let next = api_for_path("tool-search", runtime.registration_scope());
        next.runtime
            .bind_tool_search_catalog(Arc::new(|_| Vec::<ToolSearchCatalogEntry>::new()));
        runtime.invalidate("reloaded");
        runtime.bind_tool_search_catalog(Arc::new(|_| Vec::<ToolSearchCatalogEntry>::new()));
        assert!(
            runtime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tool_search_catalog
                .is_none()
        );
    }

    fn api_for_path(path: &str, runtime: ExtensionRuntime) -> ExtensionApi {
        ExtensionApi::new(
            LoadedExtension::new(path, PathBuf::new(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            runtime,
        )
    }

    // A prefix another extension already owns is refused while staging, not only at commit: a commit-time
    // refusal would come after the state it already wrote.
    #[test]
    fn a_cross_extension_prefix_conflict_is_refused_while_staging() {
        use crate::secret_fill::{
            SecretResolverAnswer, SecretResolverRegistration, validate_secret_prefix,
        };

        let runtime = ExtensionRuntime::default();
        let mut first = api_for_path("first", runtime.registration_scope());
        first
            .register_secret_resolver(SecretResolverRegistration {
                prefix: "test://code/".into(),
                resolve: Arc::new(|_| {
                    Box::pin(async { Ok(SecretResolverAnswer::Value("493817".into())) })
                }),
                extension_path: "first".into(),
            })
            .expect("stage first");
        first.runtime.commit_registration().expect("commit first");

        let mut second = api_for_path("second", runtime.registration_scope());
        let refused = second.register_secret_resolver(SecretResolverRegistration {
            prefix: "test://code/".into(),
            resolve: Arc::new(|_| {
                Box::pin(async { Ok(SecretResolverAnswer::Value("000000".into())) })
            }),
            extension_path: "second".into(),
        });
        assert!(refused.is_err(), "the owner is checked at staging time");
        assert!(validate_secret_prefix("test://code/").is_ok());
    }

    // A reload retires the generation that registered the resolvers, so its prefixes are free again.
    #[test]
    fn reload_clears_registered_secret_resolvers() {
        use crate::secret_fill::{SecretResolverAnswer, SecretResolverRegistration};

        let runtime = ExtensionRuntime::default();
        let mut api = api(runtime.registration_scope());
        api.register_secret_resolver(SecretResolverRegistration {
            prefix: "test://code/".into(),
            resolve: Arc::new(|_| {
                Box::pin(async { Ok(SecretResolverAnswer::Value("493817".into())) })
            }),
            extension_path: "<memory-test>".into(),
        })
        .expect("stage");
        api.runtime.commit_registration().expect("commit");
        assert!(
            runtime
                .secret_resolvers()
                .expect("active")
                .owns_prefix("test://code/")
        );

        runtime.invalidate("reloaded");
        // After a reload the retired generation's resolvers are gone: the state no longer owns the prefix.
        // `secret_resolvers()` needs an active generation, so read the retired state directly.
        let cleared = runtime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .secret_resolvers
            .owns_prefix("test://code/");
        assert!(!cleared, "the prefix must be cleared on reload");
    }

    // A commit-time secret-resolver conflict rolls back the whole staged batch: neither flags nor
    // earlier resolvers in the batch are committed.
    #[test]
    fn commit_registration_conflict_leaves_staged_flags_and_resolvers_uncommitted() {
        use crate::secret_fill::{SecretResolverAnswer, SecretResolverRegistration};

        let runtime = ExtensionRuntime::default();
        let mut first = api_for_path("first", runtime.registration_scope());
        let mut second = api_for_path("second", runtime.registration_scope());
        first
            .register_secret_resolver(SecretResolverRegistration {
                prefix: "test://shared/".into(),
                resolve: Arc::new(|_| {
                    Box::pin(async { Ok(SecretResolverAnswer::Value("111111".into())) })
                }),
                extension_path: "first".into(),
            })
            .expect("stage first");
        second.register_flag(
            "staged-flag",
            FlagType::Boolean {
                default: Some(true),
            },
            None,
        );
        second
            .register_secret_resolver(SecretResolverRegistration {
                prefix: "test://unique/".into(),
                resolve: Arc::new(|_| {
                    Box::pin(async { Ok(SecretResolverAnswer::Value("222222".into())) })
                }),
                extension_path: "second".into(),
            })
            .expect("stage second unique");
        second
            .register_secret_resolver(SecretResolverRegistration {
                prefix: "test://shared/".into(),
                resolve: Arc::new(|_| {
                    Box::pin(async { Ok(SecretResolverAnswer::Value("333333".into())) })
                }),
                extension_path: "second".into(),
            })
            .expect("stage second shared before first commits");

        first.runtime.commit_registration().expect("commit first");
        assert!(second.runtime.commit_registration().is_err());
        assert!(
            !runtime
                .secret_resolvers()
                .expect("active")
                .owns_prefix("test://unique/"),
            "earlier resolver in the conflicting batch must not be committed"
        );
        assert!(
            runtime.get_flag("staged-flag").is_none(),
            "staged flag must not be committed when resolver batch conflicts"
        );
    }
}

// senpi extensions/types.ts data shapes the index.ts barrel names that had no Rust counterpart
// (census ledger-crates-maho-ext-api rows 01-03). Handler aliases and per-tool event narrowings stay
// TS-only; see parity.d/9720.md.

/// senpi `AgentActivityOutcome`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentActivityOutcome {
    Completed,
    Aborted,
    Error,
}

/// senpi `CustomEntryDraft`, `CustomMessageEntryDraft`, `ContextEditEntryDraft` and
/// `CompactionEntryDraft`, joined as senpi `SessionBoundaryDraft` on their `type` tag.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionBoundaryDraft {
    Custom {
        #[serde(rename = "customType")]
        custom_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<JsonValue>,
    },
    CustomMessage {
        #[serde(rename = "customType")]
        custom_type: String,
        /// `string | (TextContent | ImageContent)[]`.
        content: JsonValue,
        display: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<JsonValue>,
    },
    ContextEdit {
        #[serde(rename = "targetId")]
        target_id: String,
        /// `{ content } | null`.
        replacement: Option<JsonValue>,
    },
    Compaction {
        summary: String,
        /// None creates a self-retaining compaction that keeps no preceding entries.
        #[serde(rename = "firstKeptEntryId")]
        first_kept_entry_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<JsonValue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
}

/// senpi `BoundaryContextPreview`.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundaryContextPreview {
    pub context_entries: Vec<JsonValue>,
    pub context_messages: Vec<JsonValue>,
    pub llm_messages: Vec<JsonValue>,
    pub pending_messages: Vec<JsonValue>,
    pub can_continue: bool,
}

/// senpi `BoundaryState`, the payload of `agent_before_settle`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BoundaryState {
    pub entries: Vec<SessionBoundaryDraft>,
    #[serde(rename = "continue")]
    pub should_continue: bool,
    pub context: BoundaryContextPreview,
    pub outcome: AgentActivityOutcome,
}

/// senpi `BoundaryResult`.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BoundaryResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<SessionBoundaryDraft>>,
    #[serde(rename = "continue", default, skip_serializing_if = "Option::is_none")]
    pub should_continue: Option<bool>,
}

/// senpi `ToolAnnotations`: MCP-style behavior hints a tool declares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// senpi `KernelPreludeContribution`: the required subset of [`KernelPrelude`].
pub type KernelPreludeContribution = KernelPrelude;
/// senpi `ProjectTrustEventDecision`.
pub type ProjectTrustEventDecision = TrustDecision;
/// senpi `ExecuteToolResult<TDetails>`.
pub type ExecuteToolResult = AgentToolResult;
/// senpi `ExecuteToolUpdateCallback`.
pub type ExecuteToolUpdateCallback = AgentToolUpdateCallback;
/// senpi runner.ts `ExtensionToolHookName`, `ExtensionToolHookLifecycleStatus`,
/// `ExtensionToolHookLifecycleEvent` and `ExtensionToolHookLifecycleObserver`.
pub type ExtensionToolHookName = ToolHookName;
pub type ExtensionToolHookLifecycleStatus = ToolHookStatus;
pub type ExtensionToolHookLifecycleEvent = ToolHookLifecycleEvent;
pub type ExtensionToolHookLifecycleObserver = Arc<dyn Fn(&ToolHookLifecycleEvent) + Send + Sync>;

#[cfg(test)]
mod boundary_draft_tests {
    use super::*;

    #[test]
    fn boundary_drafts_and_state_keep_the_senpi_wire_shape() {
        let drafts: Vec<SessionBoundaryDraft> = serde_json::from_value(serde_json::json!([
            { "type": "custom", "customType": "note", "data": { "a": 1 } },
            { "type": "custom_message", "customType": "m", "content": "hi", "display": true },
            { "type": "context_edit", "targetId": "e1", "replacement": null },
            { "type": "compaction", "summary": "s", "firstKeptEntryId": null }
        ]))
        .expect("drafts");
        assert!(matches!(
            &drafts[2],
            SessionBoundaryDraft::ContextEdit {
                replacement: None,
                ..
            }
        ));
        assert!(matches!(
            &drafts[3],
            SessionBoundaryDraft::Compaction {
                first_kept_entry_id: None,
                ..
            }
        ));
        let state = BoundaryState {
            entries: drafts,
            should_continue: false,
            context: BoundaryContextPreview::default(),
            outcome: AgentActivityOutcome::Aborted,
        };
        let wire = serde_json::to_value(&state).expect("state");
        assert_eq!(wire["continue"], false);
        assert_eq!(wire["outcome"], "aborted");
        assert_eq!(wire["context"]["canContinue"], false);
        assert_eq!(wire["entries"][0]["customType"], "note");
        assert_eq!(
            serde_json::to_value(BoundaryResult::default()).expect("result"),
            serde_json::json!({})
        );
    }

    #[test]
    fn tool_annotations_use_camel_case_hints() {
        let annotations: ToolAnnotations = serde_json::from_value(
            serde_json::json!({ "readOnlyHint": true, "openWorldHint": false }),
        )
        .expect("annotations");
        assert_eq!(annotations.read_only_hint, Some(true));
        assert_eq!(annotations.destructive_hint, None);
        assert_eq!(
            serde_json::to_value(annotations).expect("wire"),
            serde_json::json!({ "readOnlyHint": true, "openWorldHint": false })
        );
    }
}
