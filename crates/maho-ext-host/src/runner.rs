//! Port of senpi extensions/runner.ts dispatch, using native static registration.
pub type LifecycleAttentionCallback = Arc<std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;
use maho_ext_api::*;
pub type PromptStartObserver<'a> =
    dyn Fn(&str, &str, &str, Option<&[DynamicSystemPromptPart]>) + Send + Sync + 'a;
#[path = "handler_budget.rs"]
pub mod handler_budget;
#[path = "shutdown_quit_budget.rs"]
pub mod shutdown_quit_budget;
#[path = "tool_hook_wait.rs"]
pub mod tool_hook_wait;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

struct GatedActions {
    inner: Arc<dyn ExtensionActions>,
    gate: Arc<crate::session_start_turn_gate::SessionStartTurnGate>,
}
impl ExtensionActions for GatedActions {
    fn send_message(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        if options.trigger_turn {
            let inner = Arc::clone(&self.inner);
            self.gate
                .admit(Box::new(move || inner.send_message(message, options)))
        } else {
            self.inner.send_message(message, options)
        }
    }
    fn continue_interrupted_turn(&self, message: CustomMessage) -> Result<(), ExtensionFailure> {
        let inner = Arc::clone(&self.inner);
        self.gate
            .admit(Box::new(move || inner.continue_interrupted_turn(message)))
    }
    fn send_user_message(
        &self,
        content: UserMessageContent,
        options: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        self.inner.send_user_message(content, options)
    }
    fn send_user_message_with_origin(
        &self,
        content: UserMessageContent,
        options: SendUserMessageOptions,
        origin: InputOrigin,
    ) -> Result<(), ExtensionFailure> {
        self.inner
            .send_user_message_with_origin(content, options, origin)
    }
    fn append_entry(
        &self,
        custom_type: &str,
        data: Option<JsonValue>,
    ) -> Result<(), ExtensionFailure> {
        self.inner.append_entry(custom_type, data)
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        self.inner.get_all_tools()
    }
    fn excluded_tool_names(&self) -> Result<Vec<String>, ExtensionFailure> {
        self.inner.excluded_tool_names()
    }
    fn lifecycle(&self) -> Result<Arc<dyn LifecycleApi>, ExtensionFailure> {
        self.inner.lifecycle()
    }
    fn send_itemized_message(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
        items: Vec<SendMessageItem>,
    ) -> ExtensionFuture<'_, Option<Vec<SendMessageReceipt>>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let inner = Arc::clone(&self.inner);
        let trigger_turn = options.trigger_turn;
        let start: crate::session_start_turn_gate::TurnStart = Box::new(move || {
            tokio::spawn(async move {
                let result = inner.send_itemized_message(message, options, items).await;
                let _receiver_dropped = tx.send(result);
            });
            Ok(())
        });
        let admitted = if trigger_turn {
            self.gate.admit(start)
        } else {
            start()
        };
        Box::pin(async move {
            admitted?;
            rx.await
                .map_err(|_| ExtensionFailure::new("Itemized admission was cancelled"))?
        })
    }
    fn arm_tool_barrier(&self, spec: JsonValue) -> Result<(), ExtensionFailure> {
        self.inner.arm_tool_barrier(spec)
    }
    fn release_tool_barrier(&self, id: &str) -> Result<bool, ExtensionFailure> {
        self.inner.release_tool_barrier(id)
    }
    fn relocation_offered(&self) -> Result<bool, ExtensionFailure> {
        self.inner.relocation_offered()
    }
    fn relocation_targets(&self) -> ExtensionFuture<'_, JsonValue> {
        self.inner.relocation_targets()
    }
    fn request_relocation(&self, request: JsonValue) -> ExtensionFuture<'_, JsonValue> {
        self.inner.request_relocation(request)
    }
    fn redact_for_upload(&self, text: &str, literals: &[String]) -> Option<UploadRedaction> {
        self.inner.redact_for_upload(text, literals)
    }
    fn host_version(&self) -> Option<String> {
        self.inner.host_version()
    }
    fn get_subscription_limits(&self) -> Vec<AccountLimits> {
        self.inner.get_subscription_limits()
    }
    fn on_subscription_limits(
        &self,
        listener: SubscriptionLimitsListener,
    ) -> Option<UiUnsubscribe> {
        self.inner.on_subscription_limits(listener)
    }
    fn send_message_with_receipt(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<MessageDeliveryReceipt, ExtensionFailure> {
        self.inner.send_message_with_receipt(message, options)
    }
}

pub type ErrorListener = Arc<dyn Fn(&ExtensionError) + Send + Sync>;
pub type HookObserver = Arc<dyn Fn(&ToolHookLifecycleEvent) + Send + Sync>;
pub type WarningListener = Arc<dyn Fn(&str) + Send + Sync>;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinShortcut {
    pub keybinding: String,
    pub restrict_override: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutDiagnostic {
    pub message: String,
    pub path: String,
}
#[derive(Debug)]
pub struct OwnedContextDispatchError {
    pub messages: Vec<AgentMessage>,
    pub error: ExtensionFailure,
}
struct HookRun {
    event: ToolHookLifecycleEvent,
    state: Arc<std::sync::Mutex<(bool, String)>>,
}
struct ReloadRequest<T> {
    result: std::sync::Mutex<Option<Result<T, ExtensionFailure>>>,
    ready: tokio::sync::Notify,
}
type ReloadState<T = ()> = Arc<std::sync::Mutex<Option<Arc<ReloadRequest<T>>>>>;
struct CommandActions {
    inner: Arc<dyn ExtensionCommandContextActions>,
    reload: ReloadState,
    /// The models-only slot: separate from `reload` so a catalog refresh never waits on (or is
    /// answered by) a full reload that rebuilds the runtime.
    models_reload: ReloadState<bool>,
    runtime: ExtensionRuntime,
    replaced: Arc<std::sync::atomic::AtomicBool>,
}
impl ExtensionCommandContextActions for CommandActions {
    fn wait_for_idle(&self) -> ExtensionFuture<'_, ()> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.inner.wait_for_idle().await?;
            self.runtime.assert_active()
        })
    }
    fn new_session(
        &self,
        options: NewSessionOptions,
    ) -> ExtensionFuture<'_, SessionNavigationResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self.inner.new_session(options).await?;
            if !result.cancelled {
                self.replaced
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(result)
        })
    }
    fn fork<'a>(
        &'a self,
        entry_id: &'a str,
        options: ForkOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self.inner.fork(entry_id, options).await?;
            if !result.cancelled {
                self.replaced
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(result)
        })
    }
    fn navigate_tree<'a>(
        &'a self,
        target_id: &'a str,
        options: ExtensionTreeNavigationOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self.inner.navigate_tree(target_id, options).await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn edit_assistant_message<'a>(
        &'a self,
        entry_id: &'a str,
        text: &'a str,
        options: EditMessageOptions,
    ) -> ExtensionFuture<'a, EditMessageResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self
                .inner
                .edit_assistant_message(entry_id, text, options)
                .await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn edit_user_message<'a>(
        &'a self,
        entry_id: &'a str,
        text: &'a str,
        options: EditMessageOptions,
    ) -> ExtensionFuture<'a, EditMessageResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self
                .inner
                .edit_user_message(entry_id, text, options)
                .await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn switch_session<'a>(
        &'a self,
        path: &'a str,
        options: SwitchSessionOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self.inner.switch_session(path, options).await?;
            if !result.cancelled {
                self.replaced
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(result)
        })
    }
    fn reload(&self) -> ExtensionFuture<'_, ()> {
        let actions = self.inner.clone();
        Box::pin(async move {
            self.runtime.assert_active()?;
            coalesced_reload(
                self.reload.clone(),
                Box::pin(async move { actions.reload().await }),
            )
            .await?;
            self.replaced
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
    }
    fn reload_models(&self) -> ExtensionFuture<'_, bool> {
        let actions = self.inner.clone();
        Box::pin(async move {
            self.runtime.assert_active()?;
            // The runtime survives a catalog reload, so `replaced` stays clear: the command's own
            // runtime is still the live one and the caller keeps using it.
            let reread = coalesced_reload(
                self.models_reload.clone(),
                Box::pin(async move { actions.reload_models().await }),
            )
            .await?;
            self.runtime.assert_active()?;
            Ok(reread)
        })
    }
}
async fn coalesced_reload<T: Clone + Send + 'static>(
    state: ReloadState<T>,
    mut operation: ExtensionFuture<'static, T>,
) -> Result<T, ExtensionFailure> {
    let scope = maho_ai::node::provider_scope::active_provider_scope();
    if scope
        .as_ref()
        .is_some_and(|scope| scope.state() == maho_ai::node::provider_scope::ScopeState::Closed)
    {
        return Err(ExtensionFailure::new(
            maho_ai::node::provider_scope::ProviderScopeError::Closed.to_string(),
        ));
    }
    let request = {
        let mut current = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(request) = current.as_ref() {
            Arc::clone(request)
        } else {
            let request = Arc::new(ReloadRequest {
                result: std::sync::Mutex::new(None),
                ready: tokio::sync::Notify::new(),
            });
            *current = Some(Arc::clone(&request));
            let state = state.clone();
            let pending = request.clone();
            // JS starts reloadHandler synchronously up to its first await. Do not
            // move that admission into a later task behind an incoming prompt.
            let started = operation
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()));
            tokio::spawn(async move {
                let result = match started {
                    std::task::Poll::Ready(result) => result,
                    std::task::Poll::Pending => match &scope {
                        Some(scope) => {
                            match maho_ai::node::provider_scope::run_with_provider_scope_async(
                                scope, operation,
                            )
                            .await
                            {
                                Ok(result) => result,
                                Err(error) => Err(ExtensionFailure::new(error.to_string())),
                            }
                        }
                        None => operation.await,
                    },
                };
                *pending
                    .result
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
                *state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                pending.ready.notify_waiters();
            });
            request
        }
    };
    loop {
        let notified = request.ready.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(result) = request
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return result;
        }
        notified.await;
    }
}
tokio::task_local! {
    /// The extension path whose own provider hook must be skipped while it prepares a provider
    /// request. Upstream threads `excludeBeforeProviderRequestExtensionPath` per `createContext`
    /// call; here it travels in a task-local so `ctx.session_manager` stays one stable adapter.
    static PROVIDER_EXCLUDE_PATH: Option<String>;
}
/// The message of a caught listener panic (`error instanceof Error ? error.message : String(error)`).
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(failure) = payload.downcast_ref::<ExtensionFailure>() {
        failure.message.clone()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else {
        "user activity listener panicked".to_owned()
    }
}
/// The messages of a Context event; consuming the event releases its pinned original first.
fn context_event_messages(event: ExtensionEvent) -> Vec<AgentMessage> {
    match event {
        ExtensionEvent::Context { messages, .. } => messages,
        _ => Vec::new(),
    }
}
/// Wrap a dispatch handler so its invocation carries the per-extension provider-exclusion path.
/// Every dispatch site iterates `handlers()`, so this single wrapper keeps the path available
/// without allocating a fresh `ctx.session_manager` per dispatch.
///
/// The path is scoped to the handler future, so `ctx.prepare_provider_request` awaited inside a
/// handler resolves the same exclusion upstream captures in the `createContext` closure. A handler
/// that hands `ctx` to a `tokio::spawn` and calls `prepare_provider_request` there loses the path
/// (task-locals do not cross spawns); that is benign only while the owning extension registers no
/// `context`/`before_provider_request` handler (the sole spawn caller, cache-keepalive, registers
/// neither; compaction calls it in-task). See the runner evidence note.
fn with_provider_exclude_path(path: String, handler: ExtensionHandler) -> ExtensionHandler {
    Arc::new(move |event, context| {
        let handler = handler.clone();
        let path = path.clone();
        let mut future = Box::pin(PROVIDER_EXCLUDE_PATH.scope(Some(path), handler(event, context)));
        // A handler still running across a session replacement touches its now-stale ctx, which
        // panics with an `ExtensionFailure` (senpi throws the same error). Surface it as that
        // handler's error instead of unwinding through the UI runtime and aborting the process.
        Box::pin(std::future::poll_fn(
            move |cx| match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(poll) => poll,
                Err(payload) => match payload.downcast::<ExtensionFailure>() {
                    Ok(failure) => std::task::Poll::Ready(Err(*failure)),
                    Err(payload) => std::panic::resume_unwind(payload),
                },
            },
        ))
    })
}
fn provider_login_start_hook(
    extensions: Arc<Vec<LoadedExtension>>,
    runtime: ExtensionRuntime,
    bindings: Arc<SharedLoginBindings>,
    live_bindings: Arc<std::sync::Mutex<LiveBindings>>,
    reload: ReloadState,
    models_reload: ReloadState<bool>,
    handle_ledgers: crate::extension_handle_ledger::RunnerHandleLedgers,
) -> ProviderLoginStartHook {
    Arc::new(move |event| {
        let runtime = runtime.clone();
        let extensions = Arc::clone(&extensions);
        let bindings = Arc::clone(&bindings);
        let live_bindings = Arc::clone(&live_bindings);
        let reload = Arc::clone(&reload);
        let models_reload = Arc::clone(&models_reload);
        let handle_ledgers = handle_ledgers.clone();
        Box::pin(async move {
            let mut event = ExtensionEvent::ProviderLoginStart(event);
            for (path, handler) in
                raw_handlers_for_extensions(&extensions, &runtime, EventKind::ProviderLoginStart)
            {
                let handler = crate::extension_handle_ledger::owned_by(
                    handle_ledgers.ledger_for(&path),
                    handler,
                );
                let handler = with_provider_exclude_path(path.clone(), handler);
                let context = match login_context(
                    &extensions,
                    &runtime,
                    &bindings,
                    &live_bindings,
                    &reload,
                    &models_reload,
                ) {
                    Ok(context) => context,
                    Err(error) => {
                        report_login_error(&bindings, &path, error);
                        continue;
                    }
                };
                if let Err(error) = handler(&mut event, &context).await {
                    report_login_error(&bindings, &path, error);
                }
            }
            Ok(())
        })
    })
}

fn raw_handlers_for_extensions(
    extensions: &[LoadedExtension],
    runtime: &ExtensionRuntime,
    kind: EventKind,
) -> Vec<(String, ExtensionHandler)> {
    let mut out = Vec::new();
    for extension in extensions {
        let loaded = extension.handlers.get(&kind).map_or(&[][..], Vec::as_slice);
        let live = runtime
            .live_handlers(&extension.identity.path, kind)
            .unwrap_or_default();
        if loaded.is_empty() && live.is_empty() {
            continue;
        }
        let start = out.len();
        for handler in loaded {
            out.push((extension.identity.path.clone(), handler.clone()));
        }
        for handler in live {
            let pointer = Arc::as_ptr(&handler) as *const ();
            if !out[start..]
                .iter()
                .any(|(_, seen): &(String, ExtensionHandler)| {
                    Arc::as_ptr(seen) as *const () == pointer
                })
            {
                out.push((extension.identity.path.clone(), handler));
            }
        }
    }
    out
}

fn login_context(
    extensions: &[LoadedExtension],
    runtime: &ExtensionRuntime,
    bindings: &SharedLoginBindings,
    live_bindings: &std::sync::Mutex<LiveBindings>,
    reload: &ReloadState,
    models_reload: &ReloadState<bool>,
) -> Result<ExtensionContext, ExtensionFailure> {
    runtime.assert_active()?;
    let mut context = bindings
        .base_context
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    {
        let live = live_bindings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ui) = &live.ui {
            context.ui = Arc::clone(ui);
        }
        if let Some((mode, has_ui)) = live.mode {
            context.mode = mode;
            context.has_ui = has_ui;
        }
    }
    let actions = bindings
        .context_actions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(actions) = actions {
        // `base_context` is stored before `bind_context_actions` binds these on the runner's own context.
        let prompt_actions = Arc::clone(&actions);
        context.get_system_prompt_fn = Arc::new(move || prompt_actions.get_system_prompt());
        let option_actions = Arc::clone(&actions);
        context.get_system_prompt_options_fn =
            Arc::new(move || option_actions.get_system_prompt_options());
        context.session_manager = Arc::new(ContextSessionManager {
            session: Arc::clone(&context.session_manager),
            actions: Arc::clone(&actions),
            runtime: runtime.clone(),
            reload: Arc::clone(reload),
            models_reload: Arc::clone(models_reload),
            provider_runner: None,
            errors: error_sink_from(&bindings.errors),
        });
        context.compaction_signal = Arc::new(std::sync::Mutex::new(None));
    }
    if let Some(actions) = context.session_manager.extension_context_actions() {
        actions.assert_active()?;
        context.model = actions.get_model();
        context.service_tier = actions.get_service_tier();
        context.effective_service_tier = actions.get_effective_service_tier();
        context.scoped_models = actions.get_scoped_models();
        context.agent_dir = actions.get_agent_dir();
        context.signal = actions.get_signal();
        context.steering_signal = actions.get_steering_signal();
        context.thinking_level = actions.get_thinking_level();
    }
    context.loaded_extension_paths = extensions
        .iter()
        .map(|extension| extension.identity.resolved_path.clone())
        .collect();
    Ok(context)
}

fn error_sink_from(
    sinks: &std::sync::Mutex<(Vec<ErrorListener>, Option<ErrorListener>)>,
) -> ErrorListener {
    let (listeners, session) = {
        let sinks = sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (sinks.0.clone(), sinks.1.clone())
    };
    Arc::new(move |error: &ExtensionError| {
        for listener in listeners.iter().chain(&session) {
            listener(error);
        }
    })
}

fn report_login_error(bindings: &SharedLoginBindings, path: &str, error: ExtensionFailure) {
    let error = ExtensionError::from_failure(path, EventKind::ProviderLoginStart.as_str(), &error);
    error_sink_from(&bindings.errors)(&error);
}

struct ContextSessionManager {
    session: Arc<dyn SessionManager>,
    actions: Arc<dyn ExtensionContextActions>,
    runtime: ExtensionRuntime,
    reload: ReloadState,
    models_reload: ReloadState<bool>,
    provider_runner: Option<Arc<std::sync::Mutex<Option<ExtensionRunner>>>>,
    /// The runner's error listeners, for failures raised outside a dispatch (`runner.emitError`).
    errors: ErrorListener,
}
impl ContextSessionManager {
    fn provider_runner(&self) -> Option<ExtensionRunner> {
        self.provider_runner.as_ref().and_then(|slot| {
            slot.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
    }
    fn active(&self) {
        if let Err(error) = self.runtime.assert_active() {
            std::panic::panic_any(error);
        }
    }
    /// Whether the session this context was built for is still the live one. `assert_active` is the session-liveness
    /// signal a context carries: the host invalidates the runtime when its session is retired or replaced, so a stale
    /// context answers with the retire reason instead of reaching another session's handlers.
    fn session_is_active(&self) -> bool {
        self.runtime.assert_active().is_ok()
    }
}
impl ExtensionKernelTools for ContextSessionManager {
    fn invoke_scope(&self) -> bool {
        if self.runtime.assert_active().is_err() {
            return false;
        }
        let current = crate::kernel_tools_context::current_kernel_tools();
        current
            .as_deref()
            .or_else(|| self.actions.kernel_tools())
            .expect("bound kernel tools")
            .invoke_scope()
    }
    fn describe<'a>(&'a self, names: &'a [String]) -> ExtensionFuture<'a, JsonValue> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let current = crate::kernel_tools_context::current_kernel_tools();
            let tools = current
                .as_deref()
                .or_else(|| self.actions.kernel_tools())
                .ok_or_else(|| {
                    ExtensionFailure::new("Kernel tools are not available outside an invocation")
                })?;
            let result = tools.describe(names).await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn invoke(
        &self,
        request: KernelToolInvokeRequest,
        options: KernelToolInvokeOptions,
    ) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let current = crate::kernel_tools_context::current_kernel_tools();
            let tools = current
                .as_deref()
                .or_else(|| self.actions.kernel_tools())
                .ok_or_else(|| {
                    ExtensionFailure::new("Kernel tools are not available outside an invocation")
                })?;
            let result = tools.invoke(request, options).await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
}
impl ToolSessionManager for ContextSessionManager {
    fn session_id(&self) -> &str {
        self.active();
        self.session.session_id()
    }
    fn session_file(&self) -> Option<&std::path::Path> {
        self.active();
        self.session.session_file()
    }
}
impl SessionManager for ContextSessionManager {
    fn get_session_dir(&self) -> Option<std::path::PathBuf> {
        self.active();
        self.session.get_session_dir()
    }
    fn is_spawned_child(&self) -> bool {
        self.active();
        self.session.is_spawned_child()
    }
    fn get_entries(&self) -> Vec<SessionEntry> {
        self.active();
        self.session.get_entries()
    }
    // PERF-DIVERGENCE(runner.ts): upstream's `runner.sessionManager` is the host session object
    // itself; this adapter forwards every overridable read so the host's cheap answers are used
    // instead of the trait defaults that copy `get_entries()` / `get_branch()`.
    fn get_entries_of_kinds(&self, kinds: &[&str]) -> Vec<SessionEntry> {
        self.active();
        self.session.get_entries_of_kinds(kinds)
    }
    fn find_latest_custom_data(
        &self,
        custom_type: &str,
        pick: &mut CustomDataPick<'_>,
    ) -> Option<JsonValue> {
        self.active();
        self.session.find_latest_custom_data(custom_type, pick)
    }
    fn for_each_entry(&self, visit: &mut dyn FnMut(SessionEntry)) {
        self.active();
        self.session.for_each_entry(visit)
    }
    // PERF-DIVERGENCE(runner.ts): the host's filtered scan decides which entries it materializes; the
    // trait default would copy the whole `get_entries()` first (ttsr's correction-loop scan does this).
    fn for_each_entry_where(
        &self,
        keep: &SessionEntryFilter<'_>,
        visit: &mut dyn FnMut(SessionEntry),
    ) {
        self.active();
        self.session.for_each_entry_where(keep, visit)
    }
    fn build_context_messages(&self) -> Option<Vec<JsonValue>> {
        self.active();
        self.session.build_context_messages()
    }
    fn get_branch(&self) -> Vec<SessionEntry> {
        self.active();
        self.session.get_branch()
    }
    fn get_full_branch(&self) -> Vec<SessionEntry> {
        self.active();
        self.session.get_full_branch()
    }
    fn get_latest_branch_entry_of_kind(&self, kind: &str) -> Option<SessionEntry> {
        self.active();
        self.session.get_latest_branch_entry_of_kind(kind)
    }
    fn has_entry(&self, id: &str) -> bool {
        self.active();
        self.session.has_entry(id)
    }
    fn reduce_history(
        &self,
        initial: JsonValue,
        reduce: &mut dyn FnMut(JsonValue, &SessionEntry) -> JsonValue,
    ) -> JsonValue {
        self.active();
        self.session.reduce_history(initial, reduce)
    }
    fn reduce_history_memoized(
        &self,
        key: usize,
        initial: fn() -> JsonValue,
        add: fn(&mut JsonValue, &JsonValue),
    ) -> JsonValue {
        self.active();
        self.session.reduce_history_memoized(key, initial, add)
    }
    fn reduce_branch_history_memoized(
        &self,
        key: usize,
        tip: &str,
        initial: fn() -> JsonValue,
        add: fn(&mut JsonValue, &JsonValue),
    ) -> JsonValue {
        self.active();
        self.session
            .reduce_branch_history_memoized(key, tip, initial, add)
    }
    fn get_usage_totals(&self) -> Option<JsonValue> {
        self.active();
        self.session.get_usage_totals()
    }
    fn get_branch_tail(
        &self,
        min_entries: usize,
        satisfied: &mut dyn FnMut(&JsonValue) -> bool,
    ) -> (usize, Vec<SessionEntry>) {
        self.active();
        self.session.get_branch_tail(min_entries, satisfied)
    }
    fn get_branch_tail_where(
        &self,
        keep: &SessionEntryFilter<'_>,
        satisfied: &mut dyn FnMut(&JsonValue) -> bool,
    ) -> Vec<SessionEntry> {
        self.active();
        self.session.get_branch_tail_where(keep, satisfied)
    }
    fn for_each_branch_entry_rev_where(
        &self,
        keep: &SessionEntryFilter<'_>,
        visit: &mut dyn FnMut(SessionEntry) -> std::ops::ControlFlow<()>,
    ) {
        self.active();
        self.session.for_each_branch_entry_rev_where(keep, visit)
    }
    fn visit_branch_unmaterialized(&self, visit: &mut dyn FnMut(&JsonValue)) {
        self.active();
        self.session.visit_branch_unmaterialized(visit)
    }
    fn get_context_agent_messages(&self) -> Option<Vec<AgentMessage>> {
        self.active();
        self.session.get_context_agent_messages()
    }
    fn get_leaf_id(&self) -> Option<String> {
        self.active();
        self.session.get_leaf_id()
    }
    fn get_session_name(&self) -> Option<String> {
        self.active();
        self.session.get_session_name()
    }
    fn is_child_session(&self) -> bool {
        self.active();
        self.session.is_child_session()
    }
    fn fork_provenance(&self) -> Option<ForkProvenance> {
        self.active();
        self.session.fork_provenance()
    }
    fn extension_context_actions(&self) -> Option<&dyn ExtensionContextActions> {
        Some(self)
    }
}
impl ExtensionContextActions for ContextSessionManager {
    fn assert_active(&self) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()
    }
    fn agent_settled_delivery_done(&self) -> ExtensionFuture<'static, ()> {
        if let Err(error) = self.runtime.assert_active() {
            return Box::pin(async move { Err(error) });
        }
        self.actions.agent_settled_delivery_done()
    }
    /// senpi `ctx.resolveSecretForFill`: the session's own hook, resolved through the runtime's resolvers
    /// (senpi#7945). The session scrub already holds the value when this returns. A retired generation's ctx
    /// resolves nothing: it must not reach the current generation's resolvers.
    fn resolve_secret_for_fill(
        &self,
        request: maho_ext_api::SecretFillRequest,
        signal: Option<maho_ext_api::SecretFillSignal>,
    ) -> maho_ext_api::ExtensionFuture<'static, maho_ext_api::SecretFillResolution> {
        if self.runtime.assert_active().is_err() {
            return Box::pin(async {
                Ok(maho_ext_api::SecretFillResolution::Refused(
                    maho_ext_api::SecretResolutionCode::Resolver(
                        maho_ext_api::SecretResolverCode::Unavailable,
                    ),
                ))
            });
        }
        let actions = Arc::clone(&self.actions);
        Box::pin(async move {
            // The session's hook itself decides from its own scrub; the adapter only forwards.
            actions.resolve_secret_for_fill(request, signal).await
        })
    }
    fn set_approved_monitor_parent(
        &self,
        tool_call_id: &str,
        input: &JsonValue,
        parent: &std::path::Path,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        self.actions
            .set_approved_monitor_parent(tool_call_id, input, parent)?;
        self.runtime.assert_active()
    }
    fn take_approved_monitor_parent(
        &self,
        tool_call_id: &str,
        input: &JsonValue,
    ) -> Result<Option<std::path::PathBuf>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let parent = self
            .actions
            .take_approved_monitor_parent(tool_call_id, input)?;
        self.runtime.assert_active()?;
        Ok(parent)
    }
    fn get_model(&self) -> Option<Model> {
        self.active();
        self.actions.get_model()
    }
    fn get_service_tier(&self) -> Option<ServiceTier> {
        self.active();
        self.actions.get_service_tier()
    }
    fn get_effective_service_tier(&self) -> Option<ServiceTier> {
        self.active();
        self.actions.get_effective_service_tier()
    }
    fn apply_fast_mode(
        &self,
        enabled: bool,
        context: ExtensionContext,
    ) -> ExtensionFuture<'static, FastModeResult> {
        let actions = self.actions.clone();
        let runtime = self.runtime.clone();
        Box::pin(async move {
            runtime.assert_active()?;
            let result = actions.apply_fast_mode(enabled, context).await?;
            runtime.assert_active()?;
            Ok(result)
        })
    }
    fn get_scoped_models(&self) -> Vec<ScopedModel> {
        self.active();
        self.actions.get_scoped_models()
    }
    fn get_agent_dir(&self) -> std::path::PathBuf {
        self.active();
        self.actions.get_agent_dir()
    }
    fn is_idle(&self) -> bool {
        self.active();
        self.actions.is_idle()
    }
    fn engine_turns_held(&self) -> bool {
        self.active();
        self.actions.engine_turns_held()
    }
    fn todo_turn_end_backstop_enabled(&self) -> bool {
        self.active();
        self.actions.todo_turn_end_backstop_enabled()
    }
    fn note_held_wake(&self, source: &str) {
        self.active();
        self.actions.note_held_wake(source);
    }
    fn get_pause_state(&self) -> JsonValue {
        self.active();
        self.actions.get_pause_state()
    }
    fn fence_run(&self, run_ref: JsonValue) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        self.actions.fence_run(run_ref)
    }
    fn supports_release_run_fence(&self) -> bool {
        self.active();
        self.actions.supports_release_run_fence()
    }
    fn release_run_fence(&self, run_ref: JsonValue) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        self.actions.release_run_fence(run_ref)
    }
    fn register_run_background_job(&self, job: RunBackgroundJob) -> RunBackgroundJobRelease {
        if self.runtime.assert_active().is_err() {
            return Box::new(|| {});
        }
        self.actions.register_run_background_job(job)
    }
    fn has_queued_person_input(&self) -> bool {
        self.active();
        self.actions.has_queued_person_input()
    }

    fn offload(
        &self,
        id: &str,
        args: JsonValue,
        options: OffloadOptions,
    ) -> Option<ExtensionFuture<'_, JsonValue>> {
        self.active();
        self.actions.offload(id, args, options)
    }
    fn question_input(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.active();
        let inner = self.actions.question_input()?;
        let runtime = self.runtime.clone();
        Some(Arc::new(move || {
            if runtime.assert_active().is_err() {
                return;
            }
            // The answer's own send_user_message follows synchronously and takes this token at admission.
            runtime.mark_person_answer_pending();
            inner();
        }))
    }
    fn is_project_trusted(&self) -> bool {
        self.active();
        self.actions.is_project_trusted()
    }
    fn refresh_project_trust(&self) -> ExtensionFuture<'_, bool> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let trusted = self.actions.refresh_project_trust().await?;
            self.runtime.assert_active()?;
            Ok(trusted)
        })
    }
    fn get_signal(&self) -> Option<AbortSignal> {
        self.active();
        self.actions.get_signal()
    }
    fn get_steering_signal(&self) -> Option<AbortSignal> {
        self.active();
        self.actions.get_steering_signal()
    }
    fn get_thinking_level(&self) -> Option<ThinkingLevel> {
        self.active();
        self.actions.get_thinking_level()
    }
    fn abort(&self, source: Option<AbortSource>) {
        self.active();
        self.actions.abort(source);
    }
    fn interrupt_for_stream_rule(&self, rule: &str) {
        self.active();
        self.actions.interrupt_for_stream_rule(rule);
    }
    fn end_response(&self) -> bool {
        self.active();
        self.actions.end_response()
    }
    fn has_pending_messages(&self) -> bool {
        self.active();
        self.actions.has_pending_messages()
    }
    fn last_agent_end_continuation(&self) -> Option<&'static str> {
        self.active();
        self.actions.last_agent_end_continuation()
    }
    fn request_reload(&self) -> ExtensionFuture<'_, ()> {
        let actions = self.actions.clone();
        Box::pin(async move {
            self.runtime.assert_active()?;
            coalesced_reload(
                self.reload.clone(),
                Box::pin(async move { actions.request_reload().await }),
            )
            .await?;
            self.runtime.assert_active()
        })
    }
    fn request_models_reload(&self) -> ExtensionFuture<'_, bool> {
        let actions = self.actions.clone();
        Box::pin(async move {
            self.runtime.assert_active()?;
            let reread = coalesced_reload(
                self.models_reload.clone(),
                Box::pin(async move { actions.request_models_reload().await }),
            )
            .await?;
            self.runtime.assert_active()?;
            Ok(reread)
        })
    }
    fn is_compacting(&self) -> bool {
        self.active();
        self.actions.is_compacting()
    }
    fn get_browser_engine(&self) -> Option<&'static str> {
        self.actions.get_browser_engine()
    }
    fn get_telemetry_permitted(&self) -> bool {
        self.actions.get_telemetry_permitted()
    }
    fn get_session_env(&self) -> Option<BTreeMap<String, String>> {
        self.actions.get_session_env()
    }
    fn get_session_grants(&self) -> Option<std::collections::BTreeSet<String>> {
        self.actions.get_session_grants()
    }
    fn get_kill_guard_session_env(
        &self,
        base: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, String> {
        self.actions.get_kill_guard_session_env(base)
    }
    fn check_reload_veto(&self) -> ExtensionFuture<'_, ReloadVetoDecision> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self.actions.check_reload_veto().await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn shutdown(&self) {
        self.active();
        self.actions.shutdown();
    }
    /// senpi `ctx.stopSession()` (senpi#7084): a full stop runs the session's `session_stop` handlers under the
    /// same budget and hands back every owner's answer. The dispatch needs the runner's own registry, so a host
    /// without one refuses rather than pretending the stop happened.
    fn stop_session(
        &self,
        source: &str,
    ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::SessionStopReport> {
        let source = source.to_owned();
        let runner = self.provider_runner();
        Box::pin(async move {
            self.runtime
                .assert_active()
                .map_err(|error| maho_ext_api::ExtensionFailure::new(error.message))?;
            match runner {
                Some(mut runner) => Ok(runner.stop_session(&source).await),
                None => Err(maho_ext_api::ExtensionFailure::new(
                    "This session cannot be stopped from an extension",
                )),
            }
        })
    }
    /// senpi `ctx.reportToolResult()` (senpi#7232): the `tool_result` dispatch is the runner's own, so a tool can
    /// send the work it already did through the same handlers a real call's result passes.
    /// The session that owns the context is checked before the dispatch is built and again after it settles: a
    /// context whose session was switched away or retired mid-dispatch must not run another session's handlers, and
    /// must not report a result for a session that is no longer the active one.
    fn report_tool_result(
        &self,
        caller_id: &str,
        ordinal: u32,
        report: maho_ext_api::ReportedToolResult,
    ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::ReportedToolResultOutcome> {
        let caller_id = caller_id.to_owned();
        let runner = self.provider_runner();
        Box::pin(async move {
            let inactive = || {
                maho_ext_api::ExtensionFailure::new(
                    "This session is no longer active; its tool result cannot be reported",
                )
            };
            // The session-liveness gate is the first check (senpi#3924): a context that outlived its session must
            // not build or dispatch a report into another session's runner.
            if !self.session_is_active() {
                return Err(inactive());
            }
            self.runtime.assert_active().map_err(|_| inactive())?;
            let mut runner = runner.ok_or_else(|| {
                maho_ext_api::ExtensionFailure::new(
                    "This host cannot report a tool result from an extension",
                )
            })?;
            let outcome = report_tool_result_with(&mut runner, &caller_id, ordinal, report).await;
            if !self.session_is_active() {
                return Err(inactive());
            }
            self.runtime.assert_active().map_err(|_| inactive())?;
            Ok(outcome)
        })
    }
    fn get_context_usage(&self) -> Option<ContextUsage> {
        self.active();
        self.actions.get_context_usage()
    }
    fn get_compaction_settings(&self) -> CompactionSettings {
        self.active();
        self.actions.get_compaction_settings()
    }
    fn get_resolved_compaction_settings(&self) -> Option<ResolvedCompactionSettings> {
        self.active();
        self.actions.get_resolved_compaction_settings()
    }
    fn get_compaction_preparation(&self) -> Option<CompactionPreparationDetails> {
        self.active();
        self.actions.get_compaction_preparation()
    }
    fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64> {
        self.active();
        self.actions.get_prompt_cache_safe_wait_seconds()
    }
    fn get_prompt_cache_goal_backstop_max_seconds(&self) -> Option<f64> {
        self.active();
        self.actions.get_prompt_cache_goal_backstop_max_seconds()
    }
    fn get_prompt_cache_keep_alive_settings(&self) -> PromptCacheKeepAliveSettings {
        self.active();
        self.actions.get_prompt_cache_keep_alive_settings()
    }
    fn on_user_activity(
        &self,
        listener: maho_ext_api::UserActivityListener,
    ) -> Option<maho_ext_api::UserActivityUnsubscribe> {
        self.active();
        let extension_path = PROVIDER_EXCLUDE_PATH
            .try_with(|path| path.clone())
            .ok()
            .flatten()
            .unwrap_or_else(|| RUNTIME_EXTENSION_PATH.to_owned());
        let errors = Arc::clone(&self.errors);
        // A listener outliving its runtime (reload, shutdown) is never invoked again.
        let runtime = self.runtime.clone();
        let unsubscribe = self
            .actions
            .on_user_activity(std::sync::Arc::new(move |kind| {
                if runtime.assert_active().is_err() {
                    return;
                }
                // senpi catches a throwing listener and reports it through `runner.emitError`.
                if let Err(payload) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(kind)))
                {
                    errors(&ExtensionError {
                        extension_path: extension_path.clone(),
                        event: "user_activity".into(),
                        error: panic_message(payload.as_ref()),
                        stack: None,
                        user_facing: None,
                    });
                }
            }));
        // senpi `trackEventBusSubscription`: the subscription ends with this runtime.
        Some(
            self.runtime
                .track_subscription(unsubscribe.unwrap_or_else(|| Box::new(|| {}))),
        )
    }
    fn get_prompt_cache_prefix_request(
        &self,
        options: maho_ext_api::PromptCachePrefixRequestOptions,
    ) -> ExtensionFuture<'_, maho_ext_api::PromptCachePrefixResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.actions.get_prompt_cache_prefix_request(options).await
        })
    }
    fn get_look_at_settings(&self) -> LookAtSettings {
        self.active();
        self.actions.get_look_at_settings()
    }
    fn get_ask_user_settings(&self) -> AskUserSettings {
        self.active();
        self.actions.get_ask_user_settings()
    }
    fn get_image_settings(&self) -> ImageSettings {
        self.active();
        self.actions.get_image_settings()
    }
    fn session_settings(&self) -> &dyn ExtensionSessionSettings {
        self.active();
        self
    }
    fn compact(&self, options: CompactOptions) {
        self.active();
        self.actions.compact(options);
    }
    fn prepare_provider_request(
        &self,
        messages: Vec<AgentMessage>,
    ) -> ExtensionFuture<'_, ProviderRequestPreparation> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let exclude = PROVIDER_EXCLUDE_PATH
                .try_with(|path| path.clone())
                .ok()
                .flatten();
            let result = match self.provider_runner() {
                Some(runner) => runner.prepare_provider_request(messages, exclude).await?,
                None => self.actions.prepare_provider_request(messages).await?,
            };
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn begin_compaction(&self, options: BeginCompactionOptions) -> Option<AbortSignal> {
        self.active();
        self.actions.begin_compaction(options)
    }
    fn update_compaction(&self, options: UpdateCompactionOptions) {
        self.active();
        self.actions.update_compaction(options);
    }
    fn end_compaction(&self, options: EndCompactionOptions) {
        self.active();
        self.actions.end_compaction(options);
    }
    fn get_message_revision(&self) -> u64 {
        self.active();
        self.actions.get_message_revision()
    }
    fn apply_compaction(
        &self,
        result: CompactionResult,
        options: ApplyCompactionOptions,
    ) -> ExtensionFuture<'_, ApplyCompactionResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self.actions.apply_compaction(result, options).await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn get_system_prompt(&self) -> String {
        self.active();
        self.actions.get_system_prompt()
    }
    fn get_system_prompt_options(&self) -> BuildSystemPromptOptions {
        self.active();
        self.actions.get_system_prompt_options()
    }
    fn get_loaded_hook_sources(&self) -> LoadedHookSources {
        self.active();
        self.actions.get_loaded_hook_sources()
    }
    fn get_registered_mcp_servers(&self) -> Option<Vec<RegisteredMcpServerDeclaration>> {
        self.active();
        self.provider_runner()
            .map(|runner| runner.get_registered_mcp_servers())
            .or_else(|| self.actions.get_registered_mcp_servers())
    }
    fn kernel_tools(&self) -> Option<&dyn ExtensionKernelTools> {
        self.active();
        if crate::kernel_tools_context::current_kernel_tools().is_some()
            || self.actions.kernel_tools().is_some()
        {
            Some(self)
        } else {
            None
        }
    }
}

impl ExtensionSessionSettings for ContextSessionManager {
    fn get_retry_fallback_settings(&self) -> RetryFallbackSettings {
        self.active();
        self.actions
            .session_settings()
            .get_retry_fallback_settings()
    }
    fn set_fallback_chain<'a>(
        &'a self,
        key: &'a str,
        entries: &'a [String],
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.actions
                .session_settings()
                .set_fallback_chain(key, entries)
                .await?;
            self.runtime.assert_active()
        })
    }
    fn remove_fallback_chain<'a>(&'a self, key: &'a str) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.actions
                .session_settings()
                .remove_fallback_chain(key)
                .await?;
            self.runtime.assert_active()
        })
    }
    fn set_model_fallback_enabled(&self, enabled: bool) -> ExtensionFuture<'_, ()> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.actions
                .session_settings()
                .set_model_fallback_enabled(enabled)
                .await?;
            self.runtime.assert_active()
        })
    }
    fn set_fallback_revert_policy(&self, policy: FallbackRevertPolicy) -> ExtensionFuture<'_, ()> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.actions
                .session_settings()
                .set_fallback_revert_policy(policy)
                .await?;
            self.runtime.assert_active()
        })
    }
    fn reload(&self) -> ExtensionFuture<'_, ()> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.actions.session_settings().reload().await?;
            self.runtime.assert_active()
        })
    }
    fn get_fallback_status(&self) -> Option<RetryFallbackStatus> {
        self.active();
        self.actions.session_settings().get_fallback_status()
    }
}

struct CachedHandlerEntries {
    raw: Vec<(String, ExtensionHandler)>,
    owned: Arc<Vec<(String, ExtensionHandler)>>,
}

struct HandlerEntries {
    entries: Arc<Vec<(String, ExtensionHandler)>>,
    index: usize,
}

enum PreflightHandlerOutcome<T> {
    Settled(T),
    Stopped(
        handler_budget::HandlerStopVerdict,
        handler_budget::ExtensionHandlerBudget,
    ),
}

impl Iterator for HandlerEntries {
    type Item = (String, ExtensionHandler);

    fn next(&mut self) -> Option<Self::Item> {
        let entry = self.entries.get(self.index)?.clone();
        self.index += 1;
        Some(entry)
    }
}

#[derive(Clone)]
pub struct ExtensionRunner {
    pub extensions: Arc<Vec<LoadedExtension>>,
    pub runtime: ExtensionRuntime,
    pub events: EventBus,
    context: ExtensionContext,
    error_listeners: Vec<ErrorListener>,
    pub errors: Vec<ExtensionError>,
    pub warnings: Vec<String>,
    pub shutdown_warn_ms: u64,
    pub shutdown_timeout_ms: u64,
    hook_observer: Option<HookObserver>,
    lifecycle_attention: LifecycleAttentionCallback,
    lifecycle_human_wait: Arc<std::sync::Mutex<Option<JsonValue>>>,
    warning_listener: Option<WarningListener>,
    next_hook_index: u64,
    context_actions: Option<Arc<dyn ExtensionContextActions>>,
    reload: ReloadState,
    /// Shared by every clone, like `reload`; a recreated runner starts fresh (a models-only
    /// reload never recreates one).
    models_reload: ReloadState<bool>,
    shutdown_budget: Option<Arc<dyn Fn() -> (u64, u64) + Send + Sync>>,
    /// Total wait across every `session_shutdown` handler of a quit that exits the process (senpi#3711); 0 disables.
    shutdown_quit_budget: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    /// When the process-exit quit was requested; shared across clones so the deadline counts from the request.
    process_exit_requested_at: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    runtime_factory: Option<RuntimeFactory>,
    /// One stable `ctx.session_manager` adapter per runner (session/generation); see
    /// `create_context_for_extension`. Cleared whenever the bound context/actions change.
    context_session_manager: Arc<std::sync::Mutex<Option<Arc<dyn SessionManager>>>>,
    /// Shared slot holding the detached `provider_runner` clone used by `ContextSessionManager`.
    /// Cleared in `invalidate()` so cached `ExtensionContext`s held by extensions cannot pin this
    /// runner or its `LoadedExtension`s in a strong reference cycle.
    provider_runner_slot: Arc<std::sync::Mutex<Option<ExtensionRunner>>>,
    /// The host-bound UI and mode, shared by every clone of this runner. Upstream `createContext`
    /// reads `runner.uiContext` / `runner.mode` through live getters, so a clone taken before the
    /// host binds (e.g. the tool context factory) must still observe the later binding.
    live_bindings: Arc<std::sync::Mutex<LiveBindings>>,
    factory_context: ExtensionContext,
    /// The session-bound error listener (pinned `_extensionErrorUnsubscriber` swap in `_applyExtensionBindings`).
    session_error_listener: Option<ErrorListener>,
    handle_ledgers: crate::extension_handle_ledger::RunnerHandleLedgers,
    session_start_turns: Arc<crate::session_start_turn_gate::SessionStartTurnGate>,
    reported_child_module_replacements: Arc<std::sync::Mutex<BTreeSet<String>>>,
    /// senpi#3650 host budget for queued lifecycle and boundary event handlers (`setEventHandlerBudget`).
    event_handler_budget: Option<handler_budget::HandlerBudgetResolver>,
    handler_stall_listener: Option<handler_budget::HandlerStallListener>,
    handler_turn_scope: Option<handler_budget::HandlerTurnScope>,
    reported_invalid_handler_budget: Arc<std::sync::atomic::AtomicBool>,
    held_handler_waits: Arc<handler_budget::HeldHandlerWaits>,
    /// Waits of the handlers that decide whether and how a prompt starts; no turn owns them yet (senpi#9470).
    preflight_handler_waits: Arc<handler_budget::HeldHandlerWaits>,
    settled_window: Option<u64>,
    /// Tool hook and tool event handlers still running for the current run's tool calls (senpi#5470).
    pub tool_call_work: crate::tool_call_work::ToolCallWork,
    /// Bindings a `provider_login_start` dispatch reads, shared with the hook the runtime holds so a
    /// login that starts outside a runner call still sees the runner's UI, context and error sinks.
    shared_login: Arc<SharedLoginBindings>,
    /// Keeps the hook alive for as long as this runner exists; the runtime only holds a `Weak`.
    login_start_guard: Arc<std::sync::Mutex<Option<ProviderLoginStartHook>>>,
    /// Cached flattened handler lists per event type (senpi eced5a9577).
    handler_entry_cache: Arc<std::sync::Mutex<BTreeMap<EventKind, Arc<CachedHandlerEntries>>>>,
}
struct SharedLoginBindings {
    base_context: std::sync::Mutex<ExtensionContext>,
    context_actions: std::sync::Mutex<Option<Arc<dyn ExtensionContextActions>>>,
    errors: std::sync::Mutex<(Vec<ErrorListener>, Option<ErrorListener>)>,
}
/// senpi `QUEUED_LIFECYCLE_EVENTS` plus the boundary events `emitBoundary` walks under the same budget.
const fn is_budgeted_event(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::AgentStart
            | EventKind::AgentEnd
            | EventKind::AgentSettled
            | EventKind::TurnStart
            | EventKind::MessageStart
            | EventKind::MessageUpdate
            | EventKind::MessageEnd
            | EventKind::ToolExecutionStart
            | EventKind::ToolExecutionUpdate
            | EventKind::ToolExecutionEnd
            | EventKind::TurnEnd
            | EventKind::AgentBeforeSettle
    )
}
#[derive(Default)]
struct LiveBindings {
    ui: Option<Arc<dyn ExtensionUi>>,
    mode: Option<(ExtensionMode, bool)>,
}
pub type RuntimeFactory =
    Arc<dyn Fn(ExtensionContext) -> ExtensionFuture<'static, ExtensionRunner> + Send + Sync>;
pub type RpcReplayReceiver = maho_ext_api::ExtensionRpcReplaySender;
struct SharedExtension(Arc<dyn Extension>);
impl Extension for SharedExtension {
    fn register(&self, api: &mut ExtensionApi) {
        self.0.register(api);
    }
}
impl ExtensionRunner {
    /// senpi#7212 `replayRpcState`: asks extensions to send their current state to one receiver only, the way a
    /// new subscription gets it. The replay belongs to this one call; a bus listener must not keep a live
    /// client callback.
    pub fn replay_rpc_state(&self, receiver: RpcReplayReceiver) {
        let slot: maho_ext_api::ExtensionRpcReplaySlot =
            Arc::new(std::sync::Mutex::new(Some(receiver)));
        let reply = std::sync::Arc::clone(&slot);
        self.events
            .emit_native(maho_ext_api::EXTENSION_RPC_SUBSCRIBED_CHANNEL, &reply);
        *slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Loaded extensions' live memory reporters, in extension load order.
    /// Report construction keeps the first registration of each name.
    pub fn get_memory_reporters(&self) -> Vec<NamedMemoryReporter> {
        self.extensions
            .iter()
            .flat_map(|extension| self.runtime.memory_reporters(&extension.identity.path))
            .collect()
    }
    pub fn new(
        extensions: Vec<LoadedExtension>,
        runtime: ExtensionRuntime,
        events: EventBus,
        context: ExtensionContext,
    ) -> Self {
        let handle_ledgers =
            crate::extension_handle_ledger::RunnerHandleLedgers::register_runner_extensions(
                &extensions,
            );
        runtime.bind_session_manager(&context.session_manager);
        let errors = runtime.bind_eval_bindings(
            extensions
                .iter()
                .map(|extension| {
                    let path = extension.identity.path.as_str();
                    EvalBindingOwner {
                        path,
                        tools: &extension.tools,
                        bindings: extension
                            .eval_bindings
                            .iter()
                            .map(|binding| {
                                crate::extension_handle_ledger::owned_eval_binding(
                                    handle_ledgers.ledger_for(path),
                                    binding.clone(),
                                )
                            })
                            .collect(),
                    }
                })
                .collect(),
        );
        let extensions = Arc::new(extensions);
        let reload: ReloadState = Arc::new(std::sync::Mutex::new(None));
        let models_reload: ReloadState<bool> = Arc::new(std::sync::Mutex::new(None));
        let live_bindings: Arc<std::sync::Mutex<LiveBindings>> = Arc::default();
        let shared_login = Arc::new(SharedLoginBindings {
            base_context: std::sync::Mutex::new(context.clone()),
            context_actions: std::sync::Mutex::new(None),
            errors: std::sync::Mutex::new((Vec::new(), None)),
        });
        let login_hook = provider_login_start_hook(
            Arc::clone(&extensions),
            runtime.clone(),
            Arc::clone(&shared_login),
            Arc::clone(&live_bindings),
            Arc::clone(&reload),
            Arc::clone(&models_reload),
            handle_ledgers.clone(),
        );
        runtime.set_provider_login_start(Some(Arc::downgrade(&login_hook)));
        let handler_entry_cache = Arc::new(std::sync::Mutex::new(BTreeMap::<
            EventKind,
            Arc<CachedHandlerEntries>,
        >::new()));
        let weak_cache = Arc::downgrade(&handler_entry_cache);
        let _release_handler_cache = runtime.track_subscription(Box::new(move || {
            let Some(cache) = weak_cache.upgrade() else {
                return;
            };
            let entries = {
                let mut cache = cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                std::mem::take(&mut *cache)
            };
            drop(entries);
        }));
        Self {
            handle_ledgers,
            session_start_turns: Arc::new(
                crate::session_start_turn_gate::SessionStartTurnGate::new(Arc::new(|_| {})),
            ),
            reported_child_module_replacements: Arc::default(),
            extensions,
            runtime,
            events,
            factory_context: context.clone(),
            context,
            error_listeners: Vec::new(),
            errors,
            warnings: Vec::new(),
            shutdown_warn_ms: 2000,
            shutdown_timeout_ms: 10000,
            hook_observer: None,
            lifecycle_attention: Arc::default(),
            lifecycle_human_wait: Arc::default(),
            warning_listener: None,
            next_hook_index: 0,
            context_actions: None,
            reload,
            models_reload,
            shutdown_budget: None,
            shutdown_quit_budget: None,
            process_exit_requested_at: Arc::new(std::sync::Mutex::new(None)),
            runtime_factory: None,
            context_session_manager: Arc::new(std::sync::Mutex::new(None)),
            provider_runner_slot: Arc::new(std::sync::Mutex::new(None)),
            live_bindings,
            session_error_listener: None,
            event_handler_budget: None,
            handler_stall_listener: None,
            handler_turn_scope: None,
            reported_invalid_handler_budget: Arc::default(),
            held_handler_waits: Arc::default(),
            preflight_handler_waits: Arc::default(),
            settled_window: None,
            tool_call_work: crate::tool_call_work::ToolCallWork::default(),
            shared_login,
            login_start_guard: Arc::new(std::sync::Mutex::new(Some(login_hook))),
            handler_entry_cache,
        }
    }
    pub fn from_static(extensions: Vec<Box<dyn Extension>>, context: ExtensionContext) -> Self {
        Self::from_shared_static(extensions.into_iter().map(Arc::from).collect(), context)
    }
    fn from_shared_static(extensions: Vec<Arc<dyn Extension>>, context: ExtensionContext) -> Self {
        let retained = extensions.clone();
        let factories = extensions
            .into_iter()
            .enumerate()
            .map(|(index, extension)| {
                let path = format!("<inline:{}>", index.saturating_add(1));
                let source_info = SourceInfo {
                    path: path.clone(),
                    source: "inline".into(),
                    ..SourceInfo::default()
                };
                crate::loader::NativeExtensionFactory {
                    path,
                    source_info,
                    extension: Box::new(SharedExtension(extension)),
                }
            })
            .collect();
        let loaded = crate::loader::load_extensions(
            factories,
            &context.cwd,
            ExtensionSessionProfile::default(),
        );
        let mut runner = Self::new(loaded.extensions, loaded.runtime, loaded.events, context);
        runner.runtime_factory = Some(Arc::new(move |context| {
            let extensions = retained.clone();
            Box::pin(async move { Ok(Self::from_shared_static(extensions, context)) })
        }));
        for error in loaded.errors {
            runner.emit_error(error);
        }
        runner
    }
    pub fn set_runtime_factory(&mut self, factory: RuntimeFactory) {
        self.runtime_factory = Some(factory);
    }
    pub fn bind_native_factory_loader(
        &mut self,
        loader: Arc<dyn Fn() -> Vec<crate::loader::NativeExtensionFactory> + Send + Sync>,
        profile: ExtensionSessionProfile,
    ) {
        self.set_runtime_factory(Arc::new(move |context| {
            let loaded = crate::loader::load_extensions(loader(), &context.cwd, profile.clone());
            let loader = loader.clone();
            let profile = profile.clone();
            Box::pin(async move {
                let mut runner =
                    Self::new(loaded.extensions, loaded.runtime, loaded.events, context);
                runner.bind_native_factory_loader(loader, profile);
                for error in loaded.errors {
                    runner.emit_error(error);
                }
                Ok(runner)
            })
        }));
    }
    pub fn from_async_factories(
        factories: Vec<crate::loader::NativeAsyncExtensionFactory>,
        context: ExtensionContext,
        profile: ExtensionSessionProfile,
    ) -> ExtensionFuture<'static, Self> {
        Box::pin(async move {
            let retained = factories.clone();
            let loaded =
                crate::loader::load_extensions_async(factories, &context.cwd, profile.clone())
                    .await;
            let mut runner = Self::new(loaded.extensions, loaded.runtime, loaded.events, context);
            runner.set_runtime_factory(Arc::new(move |context| {
                Self::from_async_factories(retained.clone(), context, profile.clone())
            }));
            for error in loaded.errors {
                runner.emit_error(error);
            }
            Ok(runner)
        })
    }
    pub fn from_loaded_extensions(
        loaded: crate::loader::LoadExtensionsResult,
        factories: Vec<crate::loader::NativeAsyncExtensionFactory>,
        context: ExtensionContext,
        profile: ExtensionSessionProfile,
    ) -> Self {
        let mut runner = Self::new(loaded.extensions, loaded.runtime, loaded.events, context);
        runner.set_runtime_factory(Arc::new(move |context| {
            Self::from_async_factories(factories.clone(), context, profile.clone())
        }));
        for error in loaded.errors {
            runner.emit_error(error);
        }
        runner
    }
    pub async fn recreate(&self) -> Result<Self, ExtensionFailure> {
        self.recreate_with_context(self.factory_context.clone())
            .await
    }
    pub async fn recreate_with_context(
        &self,
        context: ExtensionContext,
    ) -> Result<Self, ExtensionFailure> {
        let factory = self
            .runtime_factory
            .as_ref()
            .ok_or_else(|| ExtensionFailure::new("Extension runtime factory is not bound"))?;
        let mut runner = factory(context).await?;
        // Launch flag values (`--mcp-config`, `--permission-preset`, ...) belong to the process, not
        // to one runtime: every renewal (new session, fork, resume, reload) starts with them.
        for (name, value) in self.runtime.flag_values() {
            runner.runtime.set_flag(&name, value);
        }
        runner.runtime_factory = self.runtime_factory.clone();
        runner.error_listeners = self.error_listeners.clone();
        runner.session_error_listener = self.session_error_listener.clone();
        *runner
            .shared_login
            .errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (
            runner.error_listeners.clone(),
            runner.session_error_listener.clone(),
        );
        runner.warning_listener = self.warning_listener.clone();
        runner.hook_observer = self.hook_observer.clone();
        runner.shutdown_budget = self.shutdown_budget.clone();
        runner.shutdown_quit_budget = self.shutdown_quit_budget.clone();
        runner.shutdown_warn_ms = self.shutdown_warn_ms;
        runner.shutdown_timeout_ms = self.shutdown_timeout_ms;
        runner.event_handler_budget = self.event_handler_budget.clone();
        runner.handler_stall_listener = self.handler_stall_listener.clone();
        runner.handler_turn_scope = self.handler_turn_scope.clone();
        Ok(runner)
    }
    pub fn ensure_recreation_available(&self) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        self.runtime_factory
            .as_ref()
            .ok_or_else(|| ExtensionFailure::new("Extension runtime factory is not bound"))?;
        Ok(())
    }
    pub fn bind_core(&mut self, actions: Arc<dyn ExtensionActions>, context: ExtensionContext) {
        self.runtime.bind(Arc::new(GatedActions {
            inner: actions,
            gate: Arc::clone(&self.session_start_turns),
        }));
        *self
            .shared_login
            .base_context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = context.clone();
        self.runtime.bind_session_manager(&context.session_manager);
        self.context = context;
        *self
            .context_session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .provider_runner_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
    pub fn bind_context_actions(
        &mut self,
        actions: Arc<dyn ExtensionContextActions>,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        let prompt_actions = Arc::clone(&actions);
        self.context.get_system_prompt_fn = Arc::new(move || prompt_actions.get_system_prompt());
        let option_actions = Arc::clone(&actions);
        self.context.get_system_prompt_options_fn =
            Arc::new(move || option_actions.get_system_prompt_options());
        self.context_actions = Some(Arc::clone(&actions));
        *self
            .shared_login
            .context_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&actions));
        self.context.session_manager = Arc::new(ContextSessionManager {
            session: Arc::clone(&self.context.session_manager),
            actions,
            runtime: self.runtime.clone(),
            reload: Arc::clone(&self.reload),
            models_reload: Arc::clone(&self.models_reload),
            provider_runner: None,
            errors: self.error_sink(),
        });
        *self
            .context_session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .provider_runner_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }
    pub fn bind_providers(
        &mut self,
        actions: Arc<dyn ExtensionProviderActions>,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.bind_providers(actions)?;
        for error in self.runtime.take_provider_errors() {
            self.emit_error(error);
        }
        Ok(())
    }
    pub fn bind_ui(&mut self, ui: Arc<dyn ExtensionUi>) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        let wait = Arc::clone(&self.lifecycle_human_wait);
        let attention = Arc::clone(&self.lifecycle_attention);
        let ui: Arc<dyn ExtensionUi> = Arc::new(crate::ui::LifecycleUi::new(
            ui,
            self.runtime.clone(),
            Arc::new(move |event| {
                match event {
                    ExtensionEvent::UiPromptStart { kind, .. } => {
                        *wait
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(
                            serde_json::json!({"kind": if matches!(kind, UiPromptKind::Confirm) { "approval" } else { "question" }, "requestId": uuid::Uuid::new_v4().to_string(), "revision": 1, "since": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)}),
                        );
                    }
                    ExtensionEvent::UiPromptEnd { .. } => {
                        wait.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                    }
                    _ => return,
                }
                let observer = attention
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(observer) = observer {
                    observer();
                }
            }),
        ));
        self.context.ui = Arc::clone(&ui);
        self.live_bindings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ui = Some(ui);
        *self
            .context_session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .provider_runner_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }
    pub fn set_extension_mode(
        &mut self,
        mode: ExtensionMode,
        has_ui: bool,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        self.context.mode = mode;
        self.context.has_ui = has_ui;
        self.live_bindings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode = Some((mode, has_ui));
        Ok(())
    }
    /// The mode half of upstream `setUIContext(uiContext, mode)` for a holder of a clone: every clone of this
    /// runner shows `mode` in the contexts it creates from here on. The bound UI and its presence stay.
    pub fn switch_live_mode(&self, mode: ExtensionMode) {
        let mut live = self
            .live_bindings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let has_ui = live.mode.map_or(self.context.has_ui, |(_, has_ui)| has_ui);
        live.mode = Some((mode, has_ui));
    }
    pub fn bind_session_actions(
        &self,
        actions: Arc<dyn ExtensionSessionActions>,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        for extension in self.extensions.iter() {
            for activator in &extension.lazy_tool_activators {
                actions.register_lazy_tool_activator(Arc::clone(activator))?;
            }
            for source in &extension.native_tool_search_injection_failure_sources {
                actions.register_native_tool_search_injection_failure_source(Arc::clone(source))?;
            }
            for (name, hint) in &extension.removed_tool_hints {
                actions.register_removed_tool_hint(name, hint)?;
            }
        }
        self.runtime.bind_session_actions(actions);
        Ok(())
    }
    pub fn create_command_context(
        &self,
        actions: Arc<dyn ExtensionCommandContextActions>,
    ) -> Result<ExtensionCommandContext, ExtensionFailure> {
        Ok(ExtensionCommandContext {
            context: self.create_context()?,
            actions: Arc::new(CommandActions {
                inner: actions,
                reload: self.reload.clone(),
                models_reload: self.models_reload.clone(),
                runtime: self.runtime.clone(),
                replaced: Arc::default(),
            }),
            runtime: self.runtime.clone(),
        })
    }
    pub async fn prepare_provider_request(
        &self,
        messages: Vec<AgentMessage>,
        exclude_path: Option<String>,
    ) -> Result<ProviderRequestPreparation, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut context_runner = self.clone();
        let messages = context_runner
            .emit_context_owned_from(
                messages,
                ContextEntryIds::default(),
                exclude_path.as_deref(),
                ContextEventSource::Projection,
            )
            .await
            .map_err(|failure| failure.error)?;
        let payload_runner = self.clone();
        let header_runner = self.clone();
        Ok(ProviderRequestPreparation {
            messages,
            transform_payload: Arc::new(move |payload, model| {
                let mut runner = payload_runner.clone();
                let exclude = exclude_path.clone();
                Box::pin(async move {
                    runner.runtime.assert_active()?;
                    runner
                        .emit_before_provider_request_with_metadata(
                            payload,
                            model,
                            None,
                            exclude.as_deref(),
                        )
                        .await
                })
            }),
            transform_headers: Arc::new(move |headers| {
                let mut runner = header_runner.clone();
                Box::pin(async move {
                    runner.runtime.assert_active()?;
                    runner.emit_before_provider_headers(headers).await
                })
            }),
        })
    }
    pub async fn invoke_command(
        &self,
        name: &str,
        args: &str,
        context: &ExtensionCommandContext,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        let commands = self.get_registered_commands();
        let resolved = commands
            .iter()
            .find(|command| command.invocation_name == name)
            .ok_or_else(|| ExtensionFailure::new(format!("Unknown extension command: {name}")))?;
        let handlers = self
            .extensions
            .iter()
            .find_map(|extension| {
                let (commands, handlers) = self.live_command_snapshot(extension);
                commands
                    .iter()
                    .any(|command| Arc::ptr_eq(&command.handler, &resolved.command.handler))
                    .then_some(handlers)
            })
            .ok_or_else(|| ExtensionFailure::new("Command owner is unavailable"))?;
        // A command may retire its own runtime through session navigation. Track that per
        // invocation so an unrelated invalidation still rejects a pending command's completion.
        let replaced = Arc::default();
        let context = ExtensionCommandContext {
            actions: Arc::new(CommandActions {
                inner: context.actions.clone(),
                reload: Arc::default(),
                models_reload: Arc::default(),
                runtime: self.runtime.clone(),
                replaced: Arc::clone(&replaced),
            }),
            ..context.clone()
        };
        match handlers.get(&resolved.command.name) {
            Some(handler) => handler(args, &context).await,
            None => (resolved.command.handler)(args, &context.context).await,
        }?;
        if replaced.load(std::sync::atomic::Ordering::SeqCst) {
            Ok(())
        } else {
            self.runtime.assert_active()
        }
    }
    pub async fn apply_fast_mode(
        &self,
        enabled: bool,
        context: &ExtensionContext,
    ) -> Result<FastModeResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        let extension = self
            .extensions
            .iter()
            .find(|extension| extension.identity.path == "<builtin:service-tier>")
            .ok_or_else(|| ExtensionFailure::new("Fast mode extension is not registered"))?;
        let action = extension
            .fast_mode_action
            .as_ref()
            .ok_or_else(|| ExtensionFailure::new("Fast mode action is not registered"))?;
        let result = action(enabled, context.clone()).await?;
        self.runtime.assert_active()?;
        Ok(result)
    }
    pub fn get_shortcuts(&self) -> BTreeMap<String, ExtensionShortcut> {
        let mut shortcuts = BTreeMap::new();
        for extension in self.extensions.iter() {
            for (key, shortcut) in self
                .runtime
                .live_shortcuts(&extension.identity.path)
                .unwrap_or_else(|| extension.shortcuts.clone())
            {
                shortcuts.insert(key.to_lowercase(), shortcut);
            }
        }
        shortcuts
    }
    pub fn resolve_shortcuts(
        &self,
        builtins: &BTreeMap<String, BuiltinShortcut>,
    ) -> (BTreeMap<String, ExtensionShortcut>, Vec<ShortcutDiagnostic>) {
        let mut shortcuts: BTreeMap<String, ExtensionShortcut> = BTreeMap::new();
        let mut diagnostics = Vec::new();
        for extension in self.extensions.iter() {
            for (key, shortcut) in self
                .runtime
                .live_shortcuts(&extension.identity.path)
                .unwrap_or_else(|| extension.shortcuts.clone())
            {
                let normalized = key.to_lowercase();
                if let Some(builtin) = builtins.get(&normalized) {
                    if builtin.restrict_override {
                        diagnostics.push(ShortcutDiagnostic { message: format!("Extension shortcut '{key}' from {} conflicts with built-in shortcut. Skipping.", shortcut.extension_path), path: shortcut.extension_path.clone() });
                        continue;
                    }
                    diagnostics.push(ShortcutDiagnostic { message: format!("Extension shortcut conflict: '{key}' is built-in shortcut for {} and {}. Using {}.", builtin.keybinding, shortcut.extension_path, shortcut.extension_path), path: shortcut.extension_path.clone() });
                }
                if let Some(existing) = shortcuts.get(&normalized) {
                    diagnostics.push(ShortcutDiagnostic { message: format!("Extension shortcut conflict: '{key}' registered by both {} and {}. Using {}.", existing.extension_path, shortcut.extension_path, shortcut.extension_path), path: shortcut.extension_path.clone() });
                }
                shortcuts.insert(normalized, shortcut.clone());
            }
        }
        (shortcuts, diagnostics)
    }
    pub fn transform_markdown(&self, markdown: &str, context: &MarkdownTransformContext) -> String {
        let mut transformed = markdown.to_owned();
        for extension in self.extensions.iter() {
            if let Some(transformer) = self
                .runtime
                .live_markdown_transformer(&extension.identity.path)
                .or_else(|| extension.markdown_transformer.clone())
            {
                transformed = transformer(&transformed, context);
            }
        }
        transformed
    }
    pub async fn handle_rpc_request(
        &self,
        name: &str,
        data: JsonValue,
    ) -> Result<JsonValue, ExtensionFailure> {
        self.runtime.assert_active()?;
        let name = name.trim();
        if name.is_empty() {
            return Err(ExtensionFailure::new(
                "Extension RPC request name must not be empty",
            ));
        }
        let mut handlers = self
            .extensions
            .iter()
            .filter_map(|extension| self.extension_rpc_handler(extension, name));
        let handler = handlers.next().ok_or_else(|| {
            ExtensionFailure::new(format!("Unknown extension RPC request: {name}"))
        })?;
        if handlers.next().is_some() {
            return Err(ExtensionFailure::new(format!(
                "Multiple extension RPC request handlers registered: {name}"
            )));
        }
        let result = handler(data).await?;
        self.runtime.assert_active()?;
        Ok(result)
    }
    /// Whether a loaded extension serves the RPC request `name` (what `handle_rpc_request` would
    /// dispatch to), so a host can answer an advertised but unserved request with a typed code.
    pub fn has_rpc_handler(&self, name: &str) -> bool {
        let name = name.trim();
        self.extensions
            .iter()
            .any(|extension| self.extension_rpc_handler(extension, name).is_some())
    }
    /// One extension's handler for `name`: its live entry first, then its load-time registration.
    /// Per-name so a later same-path registration (e.g. the deferred task component under
    /// `<builtin:omo>`) cannot hide handlers registered at load; one extension counts once.
    fn extension_rpc_handler(
        &self,
        extension: &LoadedExtension,
        name: &str,
    ) -> Option<ExtensionRpcRequestHandler> {
        self.runtime
            .live_rpc_handlers(&extension.identity.path)
            .and_then(|live| live.get(name).cloned())
            .or_else(|| extension.rpc_handlers.get(name).cloned())
    }
    /// One extension's observe scope for `name`, live first, mirroring `extension_rpc_handler`.
    fn extension_rpc_observe_scope(
        &self,
        extension: &LoadedExtension,
        name: &str,
    ) -> Option<maho_ext_api::ExtensionRpcObserveScope> {
        self.runtime
            .live_rpc_observe_scopes(&extension.identity.path)
            .and_then(|live| live.get(name).copied())
            .or_else(|| extension.rpc_observe_scopes.get(name).copied())
    }
    /// `read_extension_state` (senpi#7107 `readObservableExtensionState`): an observing read of extension
    /// state. It reaches only a handler its extension registered as observable, and calls it with no request
    /// context whatever the caller holds, so the handler gets no owner and no `admit` to start an effect with.
    /// A handler that is not observable is refused exactly like an unknown name, so the read cannot be used to
    /// find the handlers only `extension_request` reaches. `session_named` is false when the host chose the
    /// session; a `session`-scoped answer is then refused instead of being given for a session nobody picked.
    pub async fn read_observable_state(
        &self,
        name: &str,
        data: JsonValue,
        session_named: bool,
    ) -> Result<JsonValue, ExtensionFailure> {
        self.runtime.assert_active()?;
        let name = name.trim();
        let matches = self.extensions.iter().filter_map(|extension| {
            Some((
                self.extension_rpc_observe_scope(extension, name)?,
                self.extension_rpc_handler(extension, name)?,
            ))
        });
        let mut matches = matches;
        let Some((scope, handler)) = matches.next() else {
            return Err(maho_ext_api::observable_read_refusal(name, false));
        };
        if matches.next().is_some() {
            return Err(ExtensionFailure::new(format!(
                "Multiple extension RPC request handlers registered: {name}"
            )));
        }
        if scope == maho_ext_api::ExtensionRpcObserveScope::Session && !session_named {
            return Err(maho_ext_api::observable_read_refusal(name, true));
        }
        let result = handler(data).await?;
        self.runtime.assert_active()?;
        Ok(result)
    }
    pub fn create_context(&self) -> Result<ExtensionContext, ExtensionFailure> {
        self.create_context_for_extension(None)
    }
    /// `_exclude_path` is retained for call-site parity; the provider-exclusion path now travels in
    /// the `PROVIDER_EXCLUDE_PATH` task-local (set by `with_provider_exclude_path`), so the returned
    /// `ctx.session_manager` can be ONE stable adapter per runner (upstream `runner.sessionManager`).
    pub fn create_context_for_extension(
        &self,
        _exclude_path: Option<&str>,
    ) -> Result<ExtensionContext, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut context = self.context.clone();
        {
            let live = self
                .live_bindings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ui) = &live.ui {
                context.ui = Arc::clone(ui);
            }
            if let Some((mode, has_ui)) = live.mode {
                context.mode = mode;
                context.has_ui = has_ui;
            }
        }
        if let Some(actions) = &self.context_actions {
            // ONE stable adapter per runner (session/generation) so identity matches upstream's
            // single `runner.sessionManager`. A single locked `get_or_insert_with` keeps concurrent
            // dispatches from allocating distinct adapters; the closure only reads `self` (Arc clone,
            // never re-locks the cache), so it cannot recursively lock.
            let adapter = self
                .context_session_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert_with(|| {
                    // The adapter reaches the runner to re-run the nested provider dispatch, through
                    // `provider_runner_slot` cleared in `invalidate()`. Detach both the cache and
                    // slot on the cloned runner so the pair never closes a cycle on its own, and
                    // clearing the slot on invalidation breaks any cycle through extensions that
                    // retain `ctx: ExtensionContext`.
                    let mut slot = self
                        .provider_runner_slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if slot.is_none() && self.runtime.assert_active().is_ok() {
                        let mut provider_runner = self.clone();
                        provider_runner.context_session_manager =
                            Arc::new(std::sync::Mutex::new(None));
                        provider_runner.provider_runner_slot =
                            Arc::new(std::sync::Mutex::new(None));
                        *slot = Some(provider_runner);
                    }
                    drop(slot);
                    Arc::new(ContextSessionManager {
                        session: Arc::clone(&self.context.session_manager),
                        actions: Arc::clone(actions),
                        runtime: self.runtime.clone(),
                        reload: Arc::clone(&self.reload),
                        models_reload: Arc::clone(&self.models_reload),
                        provider_runner: Some(Arc::clone(&self.provider_runner_slot)),
                        errors: self.error_sink(),
                    }) as Arc<dyn SessionManager>
                })
                .clone();
            context.session_manager = adapter;
            // Fresh per-invocation signal, matching upstream `createContext`'s closure variable.
            context.compaction_signal = Arc::new(std::sync::Mutex::new(None));
        }
        if let Some(actions) = context.session_manager.extension_context_actions() {
            actions.assert_active()?;
            context.model = actions.get_model();
            context.service_tier = actions.get_service_tier();
            context.effective_service_tier = actions.get_effective_service_tier();
            context.scoped_models = actions.get_scoped_models();
            context.agent_dir = actions.get_agent_dir();
            context.signal = actions.get_signal();
            context.steering_signal = actions.get_steering_signal();
            context.thinking_level = actions.get_thinking_level();
        }
        context.loaded_extension_paths = self
            .extensions
            .iter()
            .map(|e| e.identity.resolved_path.clone())
            .collect();
        context.registered_mcp_servers = self.get_registered_mcp_servers();
        Ok(context)
    }
    pub fn invalidate(&self, message: &str) {
        self.runtime.invalidate(message);
        self.events.clear();
        *self
            .provider_runner_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .context_session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .login_start_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
    pub async fn emit_removed_extensions(
        &mut self,
        reason: SessionReason,
        removed: Vec<ExtensionIdentity>,
    ) {
        let mut event = ExtensionEvent::SessionExtensionsRemoved { reason, removed };
        for (path, handler) in self.handlers(EventKind::SessionExtensionsRemoved) {
            if let Err(error) = handler(&mut event, &self.context).await {
                self.report(&path, EventKind::SessionExtensionsRemoved, error);
            }
        }
    }
    pub fn on_error(&mut self, listener: ErrorListener) {
        self.error_listeners.push(listener.clone());
        self.shared_login
            .errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
            .push(listener);
    }
    /// Replace the single session-bound error listener (pinned unsubscribe-then-`onError`).
    pub fn set_session_error_listener(&mut self, listener: Option<ErrorListener>) {
        self.session_error_listener = listener.clone();
        self.shared_login
            .errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1 = listener;
    }
    pub fn has_session_error_listener(&self) -> bool {
        self.session_error_listener.is_some()
    }
    pub fn set_tool_hook_lifecycle_observer(&mut self, observer: Option<HookObserver>) {
        self.hook_observer = observer;
    }
    pub fn set_warning_listener(&mut self, listener: Option<WarningListener>) {
        self.warning_listener = listener;
    }
    pub fn set_shutdown_budget_resolver(
        &mut self,
        resolver: Arc<dyn Fn() -> (u64, u64) + Send + Sync>,
    ) {
        self.shutdown_budget = Some(resolver);
    }
    /// senpi `setEventHandlerBudget`: the host's budget for handlers of the queued lifecycle and boundary
    /// events, who hears their stalls, and the turn that owns a wait started now (the turn deadline
    /// releases only its own turn's waits).
    pub fn set_event_handler_budget(
        &mut self,
        budget: handler_budget::HandlerBudgetResolver,
        on_stall: handler_budget::HandlerStallListener,
        turn_scope: Option<handler_budget::HandlerTurnScope>,
    ) {
        self.event_handler_budget = Some(budget);
        self.handler_stall_listener = Some(on_stall);
        self.handler_turn_scope = turn_scope;
    }
    /// senpi `releaseHeldHandlers`: stops waiting on the given turn's handlers that are still running.
    pub fn release_held_handlers(&self, turn: u64) -> usize {
        self.held_handler_waits.release(turn)
    }
    pub fn set_settled_window(&mut self, window: u64) {
        self.settled_window = Some(window);
    }
    pub fn yield_settled_handlers(&self, window: u64) -> usize {
        self.held_handler_waits.yield_settled(window)
    }
    /// Stops waiting on the prompt preflight handlers already reported as stalled, so their prompts go on
    /// without them (senpi#9470).
    pub fn release_stalled_preflight_handlers(&self) -> usize {
        self.preflight_handler_waits
            .release_stalled(handler_budget::HandlerStopVerdict::Yielded)
    }
    /// Runs one prompt preflight handler (`input` / `before_agent_start`) under the host budget and the
    /// preflight wait registry. A stopped handler is reported here unless it yielded to a person.
    async fn run_preflight_handler<T>(
        &self,
        path: &str,
        kind: EventKind,
        handler: impl std::future::Future<Output = T>,
    ) -> Result<PreflightHandlerOutcome<T>, ExtensionFailure> {
        let budget = self.resolve_event_handler_budget();
        let scope = self.handler_turn_scope.as_ref().map_or(0, |scope| scope());
        let outcome = handler_budget::run_budgeted_handler(
            path,
            kind.as_str(),
            budget,
            Some((self.preflight_handler_waits.as_ref(), scope, None)),
            self.handler_stall_listener.as_ref(),
            handler,
        )
        .await;
        match outcome {
            handler_budget::BudgetedHandlerOutcome::Settled(value) => {
                Ok(PreflightHandlerOutcome::Settled(value))
            }
            handler_budget::BudgetedHandlerOutcome::Stopped(verdict) => {
                self.runtime.assert_active()?;
                Ok(PreflightHandlerOutcome::Stopped(verdict, budget))
            }
        }
    }
    /// Resolved once per emission, before any handler starts. An invalid setting is reported once and the
    /// shipped defaults apply.
    fn resolve_event_handler_budget(&self) -> handler_budget::ExtensionHandlerBudget {
        let Some(resolve) = &self.event_handler_budget else {
            return handler_budget::ExtensionHandlerBudget::UNBOUNDED;
        };
        match resolve() {
            Ok(budget) => budget,
            Err(message) => {
                if !self
                    .reported_invalid_handler_budget
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    diagnostic(&format!(
                        "Using the default extension event handler budget (warn {}ms, hard cap {}ms): {message}",
                        handler_budget::DEFAULT_EXTENSION_EVENT_HANDLER_WARN_MS,
                        handler_budget::DEFAULT_EXTENSION_EVENT_HANDLER_TIMEOUT_MS,
                    ));
                }
                handler_budget::ExtensionHandlerBudget::DEFAULT
            }
        }
    }
    /// The budget, held-wait registry and turn scope for one emission of `kind`, or `None` when the event
    /// is not host-budgeted.
    fn handler_budget_for(
        &self,
        kind: EventKind,
    ) -> Option<(
        handler_budget::ExtensionHandlerBudget,
        Arc<handler_budget::HeldHandlerWaits>,
        u64,
    )> {
        if !is_budgeted_event(kind) || !self.has_handlers(kind) {
            return None;
        }
        Some((
            self.resolve_event_handler_budget(),
            Arc::clone(&self.held_handler_waits),
            self.handler_turn_scope.as_ref().map_or(0, |scope| scope()),
        ))
    }
    fn report_stopped_handler(
        &mut self,
        path: &str,
        kind: EventKind,
        verdict: handler_budget::HandlerStopVerdict,
        budget: handler_budget::ExtensionHandlerBudget,
    ) {
        // A person moving on from a prompt is not a failure: session.log records the warn, nothing else.
        if verdict == handler_budget::HandlerStopVerdict::Yielded {
            return;
        }
        self.emit_error(ExtensionError {
            extension_path: path.into(),
            event: kind.as_str().into(),
            error: handler_budget::stopped_handler_error(verdict, budget),
            stack: None,
            user_facing: None,
        });
    }
    pub fn set_shutdown_quit_budget_resolver(
        &mut self,
        resolver: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) {
        self.shutdown_quit_budget = Some(resolver);
    }
    /// The next `quit` emission ends in process exit, so its handlers share the total quit budget (senpi#3711).
    /// A quit that keeps the process alive (closing one session on an RPC host) keeps only the per-handler limits.
    pub fn arm_process_exit_budget(&self) {
        if let Ok(mut requested) = self.process_exit_requested_at.lock() {
            requested.get_or_insert_with(std::time::Instant::now);
        }
    }
    /// senpi `stopSession()` (senpi#7084): dispatch `session_stop` to every handler, each bounded by the
    /// `session_shutdown` budget, and collect what each owner answered. A handler that fails, hangs or blows the
    /// budget is recorded as that owner's failure and the other handlers still run; the stop itself never fails
    /// for one of them.
    pub async fn stop_session(&mut self, source: &str) -> maho_ext_api::SessionStopReport {
        let mut report = maho_ext_api::SessionStopReport::default();
        if !self.has_handlers(EventKind::SessionStop) {
            return report;
        }
        let (warn_ms, timeout_ms) = match &self.shutdown_budget {
            Some(resolve) => resolve(),
            None => (self.shutdown_warn_ms, self.shutdown_timeout_ms),
        };
        let mut paths: Vec<String> = Vec::new();
        for (path, _) in self.handlers(EventKind::SessionStop) {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        for path in paths {
            let handlers: Vec<ExtensionHandler> = self
                .handlers(EventKind::SessionStop)
                .filter(|(owner, _)| *owner == path)
                .map(|(_, handler)| handler)
                .collect();
            let Ok(context) = self.create_context_for_extension(Some(&path)) else {
                report.owners.push(maho_ext_api::SessionStopOwnerReport {
                    owner: path,
                    stopped: Vec::new(),
                    failed: vec!["the extension's context is no longer bound".into()],
                });
                continue;
            };
            let mut stopped = Vec::new();
            let mut failed = Vec::new();
            for handler in handlers {
                let mut event = ExtensionEvent::SessionStop(maho_ext_api::SessionStopEvent {
                    source: source.to_owned(),
                    signal: None,
                });
                match run_stop_session_handler(
                    &mut event,
                    &context,
                    &handler,
                    StopHandlerBudget {
                        owner: &path,
                        warn_ms,
                        timeout_ms,
                        warning_listener: self.warning_listener.as_ref(),
                    },
                )
                .await
                {
                    Ok(EventResult::SessionStop(next)) => {
                        stopped.extend(next.stopped);
                        failed.extend(next.failed);
                    }
                    Ok(_) => {}
                    Err(error) => failed.push(error.message),
                }
                if self.runtime.assert_active().is_err() {
                    failed.push("the extension runtime went away mid-stop".into());
                    break;
                }
            }
            report.owners.push(maho_ext_api::SessionStopOwnerReport {
                owner: path,
                stopped,
                failed,
            });
        }
        report
    }

    /// senpi `emitSessionShutdownEvent`: arms the process-exit quit budget only for a `quit` that exits
    /// the process, then emits when any handler is registered. Returns whether handlers were emitted to.
    pub async fn emit_session_shutdown_event(
        &mut self,
        event: SessionShutdownEvent,
        process_exit: bool,
    ) -> Result<bool, ExtensionFailure> {
        if process_exit && event.reason == SessionReason::Quit {
            self.arm_process_exit_budget();
        }
        let emitted = self.has_handlers(EventKind::SessionShutdown);
        let outcome = if emitted {
            self.emit(ExtensionEvent::SessionShutdown(event))
                .await
                .map(|_| ())
        } else {
            Ok(())
        };
        self.reclaim_handles();
        outcome.map(|()| emitted)
    }
    /// The bound error listeners as one sink, for errors raised after the dispatch returned.
    fn error_sink(&self) -> ErrorListener {
        let listeners = self.error_listeners.clone();
        let session = self.session_error_listener.clone();
        Arc::new(move |error: &ExtensionError| {
            for listener in listeners.iter().chain(&session) {
                listener(error);
            }
        })
    }
    pub fn emit_error(&mut self, error: ExtensionError) {
        for listener in &self.error_listeners {
            listener(&error);
        }
        if let Some(listener) = &self.session_error_listener {
            listener(&error);
        }
        self.errors.push(error);
    }
    /// senpi `reportHandlerFailure`: reports a failure an event handler raised. Once this runner is retired
    /// (session replaced, reloaded or disposed), a handler that failed only because it touched its stale context
    /// leaves a leftover, not an extension failure, so that report is dropped (senpi#3149). Every other failure is
    /// still reported, including a genuine error from a handler dispatched on the retired runner. Direct reports,
    /// such as a session move's failures, go through `emit_error`.
    fn report(&mut self, path: &str, kind: EventKind, error: ExtensionFailure) {
        // The stale guard fails with the runtime's own retire failure, so equality with it stands in for upstream's
        // `instanceof StaleExtensionContextError`: a genuine error that only names the retire reason still reports.
        if self
            .runtime
            .assert_active()
            .is_err_and(|stale| stale == error)
        {
            return;
        }
        self.emit_error(ExtensionError::from_failure(path, kind.as_str(), &error));
    }
    pub fn has_handlers(&self, kind: EventKind) -> bool {
        self.extensions.iter().any(|e| {
            e.handlers
                .get(&kind)
                .is_some_and(|handlers| !handlers.is_empty())
                || self.runtime.has_live_handlers(&e.identity.path, kind)
        })
    }
    pub fn set_lifecycle_attention_observer(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        *self
            .lifecycle_attention
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(observer);
    }
    pub fn get_lifecycle_human_wait(&self) -> Option<JsonValue> {
        if self.context.mode == ExtensionMode::Rpc {
            return None;
        }
        self.lifecycle_human_wait
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn get_third_party_session_start_paths(&self) -> Vec<String> {
        self.extensions
            .iter()
            .filter(|ext| {
                ext.source_info.source != "builtin"
                    && ext
                        .handlers
                        .get(&EventKind::SessionStart)
                        .is_some_and(|handlers| !handlers.is_empty())
            })
            .map(|ext| ext.identity.path.clone())
            .collect()
    }

    pub fn extension_paths(&self) -> Vec<String> {
        self.extensions
            .iter()
            .map(|extension| extension.identity.path.clone())
            .collect()
    }
    pub fn third_party_session_start_paths(&self) -> Vec<String> {
        self.get_third_party_session_start_paths()
    }

    pub fn preview_unsafe_before_agent_start_paths(&self) -> Vec<String> {
        self.extensions
            .iter()
            .filter_map(|extension| {
                let handlers = extension.handlers.get(&EventKind::BeforeAgentStart)?;
                let options = extension.handler_options.get(&EventKind::BeforeAgentStart);
                handlers
                    .iter()
                    .enumerate()
                    .any(|(index, _)| {
                        !options
                            .and_then(|options| options.get(index))
                            .is_some_and(|options| options.preview_safe)
                    })
                    .then(|| extension.identity.path.clone())
            })
            .collect()
    }
    fn handlers(&self, kind: EventKind) -> HandlerEntries {
        let cached = self
            .handler_entry_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&kind)
            .cloned();
        let entries = match cached.filter(|cached| self.handler_entries_current(kind, &cached.raw))
        {
            Some(cached) => Arc::clone(&cached.owned),
            None => {
                let raw = self.raw_handlers(kind);
                let owned = Arc::new(self.own_handlers(raw.clone()));
                let replaced = {
                    let mut cache = self
                        .handler_entry_cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if self.runtime.assert_active().is_ok() {
                        cache.insert(
                            kind,
                            Arc::new(CachedHandlerEntries {
                                raw,
                                owned: Arc::clone(&owned),
                            }),
                        )
                    } else {
                        None
                    }
                };
                drop(replaced);
                owned
            }
        };
        HandlerEntries { entries, index: 0 }
    }

    /// Whether `handler` of `path` was registered `{ policySafe: true }` (senpi#7944): load-registered
    /// options first, then live-registered ones, matched by handler identity.
    fn policy_safe_handler(&self, path: &str, kind: EventKind, handler: &ExtensionHandler) -> bool {
        let Some(extension) = self.extensions.iter().find(|e| e.identity.path == path) else {
            return false;
        };
        if let Some(loaded) = extension.handlers.get(&kind) {
            let options = extension.handler_options.get(&kind);
            for (index, candidate) in loaded.iter().enumerate() {
                if Arc::ptr_eq(candidate, handler) {
                    return options
                        .and_then(|options| options.get(index))
                        .is_some_and(|options| options.policy_safe);
                }
            }
        }
        let Some((live, live_options)) = self.runtime.live_handlers_with_options(path, kind) else {
            return false;
        };
        live.iter()
            .position(|candidate| Arc::ptr_eq(candidate, handler))
            .and_then(|index| live_options.get(index))
            .is_some_and(|options| options.policy_safe)
    }
    /// The handlers of `kind`, each with whether the text it returns is kept (senpi#7944): without the
    /// `extensions.prompt` grant every handler still runs, but only one registered `{ policySafe: true }` keeps the
    /// text it returns.
    fn handlers_with_kept_text(&self, kind: EventKind) -> Vec<(String, ExtensionHandler, bool)> {
        let grants = self
            .context_actions
            .as_ref()
            .and_then(|actions| actions.get_session_grants());
        let prompt_granted = maho_ext_api::session_grants::grant_holds(
            grants.as_ref(),
            maho_ext_api::session_grants::GRANT_EXTENSIONS_PROMPT,
        );
        // Read off the registered handlers: `own_handlers` wraps each one, and a wrapper shares no identity with
        // the registration its options belong to.
        let registered = self.raw_handlers(kind);
        let kept: Vec<bool> = registered
            .iter()
            .map(|(path, handler)| prompt_granted || self.policy_safe_handler(path, kind, handler))
            .collect();
        self.own_handlers(registered)
            .into_iter()
            .zip(kept)
            .map(|((path, handler), keeps_text)| (path, handler, keeps_text))
            .collect()
    }
    /// The handlers that serve a call to `tool_name`: a `tool_call`/`tool_result` handler registered with
    /// `tools` is skipped for every other tool, so an unrelated call builds no context and no hook events for it.
    fn tool_handlers(&self, kind: EventKind, tool_name: &str) -> Vec<(String, ExtensionHandler)> {
        let accepts = |options: Option<&ExtensionHandlerOptions>| {
            options
                .and_then(|options| options.tools)
                .is_none_or(|tools| tools.contains(&tool_name))
        };
        let mut out: Vec<(String, ExtensionHandler)> = Vec::new();
        for e in self.extensions.iter() {
            let loaded = e.handlers.get(&kind).map_or(&[][..], Vec::as_slice);
            let loaded_options = e.handler_options.get(&kind).map_or(&[][..], Vec::as_slice);
            let (live, live_options) = self
                .runtime
                .live_handlers_with_options(&e.identity.path, kind)
                .unwrap_or_default();
            if loaded.is_empty() && live.is_empty() {
                continue;
            }
            let start = out.len();
            for (index, handler) in loaded.iter().enumerate() {
                if accepts(loaded_options.get(index)) {
                    out.push((e.identity.path.clone(), handler.clone()));
                }
            }
            for (index, handler) in live.into_iter().enumerate() {
                let ptr = Arc::as_ptr(&handler) as *const ();
                let seen = out[start..]
                    .iter()
                    .any(|(_, seen)| Arc::as_ptr(seen) as *const () == ptr);
                if !seen && accepts(live_options.get(index)) {
                    out.push((e.identity.path.clone(), handler));
                }
            }
        }
        self.own_handlers(out)
    }
    fn own_handlers(
        &self,
        raw: Vec<(String, ExtensionHandler)>,
    ) -> Vec<(String, ExtensionHandler)> {
        raw.into_iter()
            .map(|(path, handler)| {
                let handler = crate::extension_handle_ledger::owned_by(
                    self.handle_ledgers.ledger_for(&path),
                    handler,
                );
                (path.clone(), with_provider_exclude_path(path, handler))
            })
            .collect()
    }
    /// True while `session_start` handlers run and the turns they trigger are still held.
    pub fn session_start_turns_held(&self) -> bool {
        self.session_start_turns.holding()
    }
    /// The gate that holds extension-requested turns while `session_start` handlers dispatch.
    pub fn session_start_turns(&self) -> Arc<crate::session_start_turn_gate::SessionStartTurnGate> {
        Arc::clone(&self.session_start_turns)
    }
    /// Every registered child module by id. The last extension to register an id wins, in load
    /// order; each replacement is logged once.
    pub fn get_all_child_modules(&self) -> BTreeMap<String, RegisteredChildModule> {
        let mut reported = self
            .reported_child_module_replacements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (modules, warnings) = merge_child_modules(
            self.extensions
                .iter()
                .map(|extension| (extension.identity.path.as_str(), &extension.child_modules)),
            &mut reported,
        );
        drop(reported);
        for warning in warnings {
            diagnostic(&warning);
        }
        modules
    }
    /// Emits `held_wakes_released`: sources released by real input or an explicit Resume.
    pub async fn emit_held_wakes_released(
        &mut self,
        sources: BTreeMap<String, u32>,
    ) -> Result<(), ExtensionFailure> {
        self.emit(ExtensionEvent::HeldWakesReleased { sources })
            .await
            .map(|_| ())
    }
    /// `reclaimRunnerHandles`: closes leaked handles and reports one warning per extension.
    pub fn reclaim_handles(&mut self) {
        for message in self.handle_ledgers.reclaim_all() {
            if let Some(listener) = &self.warning_listener {
                listener(&message);
            }
            self.warnings.push(message);
        }
    }
    fn raw_handlers(&self, kind: EventKind) -> Vec<(String, ExtensionHandler)> {
        raw_handlers_for_extensions(self.extensions.as_slice(), &self.runtime, kind)
    }
    /// Whether `cached` still matches the loaded and live handlers for this event.
    fn handler_entries_current(
        &self,
        kind: EventKind,
        cached: &[(String, ExtensionHandler)],
    ) -> bool {
        let mut index = 0;
        for e in self.extensions.iter() {
            let loaded = e.handlers.get(&kind).map_or(&[][..], Vec::as_slice);
            let live = self
                .runtime
                .live_handlers(&e.identity.path, kind)
                .unwrap_or_default();
            if loaded.is_empty() && live.is_empty() {
                continue;
            }
            let start = index;
            for handler in loaded {
                if index >= cached.len() {
                    return false;
                }
                let (path, seen) = &cached[index];
                if path != &e.identity.path || !Arc::ptr_eq(seen, handler) {
                    return false;
                }
                index += 1;
            }
            for handler in live {
                let in_previous = cached[start..index]
                    .iter()
                    .any(|(_, seen)| Arc::ptr_eq(seen, &handler));
                if in_previous {
                    continue;
                }
                if index >= cached.len() {
                    return false;
                }
                let (path, seen) = &cached[index];
                if path != &e.identity.path || !Arc::ptr_eq(seen, &handler) {
                    return false;
                }
                index += 1;
            }
        }
        index == cached.len()
    }
    pub fn get_all_registered_tools(&self) -> Vec<RegisteredTool> {
        // PERF-DIVERGENCE(senpi runner.ts): upstream merges tools with linear name scans per tool; this port indexes the first position per name in a HashMap and moves tools instead of cloning them. Precedence and output order are identical.
        let mut tools: Vec<RegisteredTool> = Vec::new();
        let mut tool_index: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for ext in self.extensions.iter() {
            let mut merged = ext.tools.clone();
            if let Some(live) = self.runtime.live_tools(&ext.identity.path) {
                let mut merged_index: std::collections::HashMap<String, usize> =
                    std::collections::HashMap::new();
                for (index, tool) in merged.iter().enumerate() {
                    merged_index
                        .entry(tool.definition.name.clone())
                        .or_insert(index);
                }
                for tool in live {
                    if let Some(&index) = merged_index.get(&tool.definition.name) {
                        merged[index] = tool;
                    } else {
                        merged_index.insert(tool.definition.name.clone(), merged.len());
                        merged.push(tool);
                    }
                }
            }
            for tool in merged {
                if let Some(&index) = tool_index.get(&tool.definition.name) {
                    let existing = &mut tools[index];
                    if existing.source_info.source == "builtin"
                        && tool.source_info.source != "builtin"
                    {
                        *existing = tool;
                    }
                } else {
                    tool_index.insert(tool.definition.name.clone(), tools.len());
                    tools.push(tool);
                }
            }
        }
        tools
    }
    pub fn get_all_tools(&self) -> Vec<ToolInfo> {
        self.get_all_registered_tools()
            .into_iter()
            .map(|t| normalize_tool_exposure(&t.definition, t.source_info))
            .collect()
    }
    pub fn get_tool_definition(&self, name: &str) -> Option<ToolDefinition> {
        self.extensions.iter().find_map(|extension| {
            // PERF-DIVERGENCE(senpi runner.ts): upstream scans each extension's tool list in place; this port searches the static list by reference and clones only the match instead of cloning the whole Vec. Result is identical.
            match self.runtime.live_tools(&extension.identity.path) {
                Some(live) => live
                    .into_iter()
                    .find(|tool| tool.definition.name == name)
                    .map(|tool| tool.definition),
                None => extension
                    .tools
                    .iter()
                    .find(|tool| tool.definition.name == name)
                    .map(|tool| tool.definition.clone()),
            }
        })
    }
    pub fn get_tool_definition_owned(&self, name: &str) -> Option<ToolDefinition> {
        self.get_all_registered_tools()
            .into_iter()
            .find(|tool| tool.definition.name == name)
            .map(|tool| tool.definition)
    }
    pub fn get_tool_renderers<TState: 'static, TArgs: 'static>(
        &self,
        name: &str,
    ) -> Option<Arc<ToolRenderers<TState, TArgs>>> {
        let selected = self.tool_renderer_owner(name)?;
        self.runtime
            .live_tool_renderer(&selected.identity.path, name)
            .unwrap_or_else(|| selected.tool_renderers.get(name).cloned())?
            .downcast::<ToolRenderers<TState, TArgs>>()
            .ok()
    }
    /// The object-safe erased renderer set for a tool name, over the same canonical per-name
    /// selection as [`Self::get_tool_renderers`].
    pub fn get_erased_tool_renderers(&self, name: &str) -> Option<Arc<dyn ErasedToolRenderers>> {
        let selected = self.tool_renderer_owner(name)?;
        self.runtime
            .live_erased_tool_renderer(&selected.identity.path, name)
            .unwrap_or_else(|| selected.erased_tool_renderers.get(name).cloned())
    }
    /// The canonical renderer owner for a tool name: the first extension whose live (else loaded)
    /// tool list has the name, replaced by a later non-builtin owner when the current one is builtin.
    /// Membership is tested without cloning any tool list.
    fn tool_renderer_owner(&self, name: &str) -> Option<&LoadedExtension> {
        let mut selected: Option<&LoadedExtension> = None;
        for extension in self.extensions.iter() {
            let has_tool = self
                .runtime
                .live_tools_contain(&extension.identity.path, name)
                .unwrap_or_else(|| {
                    extension
                        .tools
                        .iter()
                        .any(|tool| tool.definition.name == name)
                });
            if has_tool
                && selected.is_none_or(|current| {
                    current.source_info.source == "builtin"
                        && extension.source_info.source != "builtin"
                })
            {
                selected = Some(extension);
            }
        }
        selected
    }
    pub fn native_tool_renderers_snapshot<TState: 'static, TArgs: 'static>(
        &self,
    ) -> BTreeMap<String, Arc<ToolRenderers<TState, TArgs>>> {
        self.get_all_registered_tools()
            .into_iter()
            .filter_map(|tool| {
                self.get_tool_renderers(&tool.definition.name)
                    .map(|renderers| (tool.definition.name, renderers))
            })
            .collect()
    }
    /// The ONE coherent command snapshot for an extension path: the registrations the loader
    /// committed, unioned with anything a late registration published for the SAME path (the OMO
    /// task component registers its commands at SessionStart through a clone whose
    /// `LoadedExtension` starts empty, and `publish_commands` replaces the whole live list for a
    /// path). A load publishes no commands at all - `commit_registration` flushes only flags,
    /// providers and tool executors - so the loaded commands exist only in
    /// `LoadedExtension.commands` and reading either half alone hides the other. A late entry wins
    /// by name and drops the loaded context handler of that name, so a replaced command can never
    /// dispatch through a stale handler.
    fn live_command_snapshot(
        &self,
        extension: &LoadedExtension,
    ) -> (
        Vec<RegisteredCommand>,
        BTreeMap<String, CommandContextHandler>,
    ) {
        let mut commands = extension.commands.clone();
        let mut handlers = extension.command_context_handlers.clone();
        if let Some((live, live_handlers)) = self.runtime.live_commands(&extension.identity.path) {
            for command in live {
                let name = command.name.clone();
                match commands.iter_mut().find(|existing| existing.name == name) {
                    Some(existing) => {
                        *existing = command;
                        handlers.remove(&name);
                    }
                    None => commands.push(command),
                }
            }
            for (name, handler) in live_handlers {
                handlers.insert(name, handler);
            }
        }
        (commands, handlers)
    }

    /// The coherent argument-completion map for an extension path, derived the same way as the
    /// command snapshot: a late registration that replaces a command also replaces that command's
    /// completions (`register_command` clears them), so the loaded map drops every name the live
    /// list carries before the live map is merged in; otherwise a replaced command with no
    /// completions would keep serving the loaded ones.
    fn command_argument_completions_for(
        &self,
        extension: &LoadedExtension,
    ) -> BTreeMap<String, CommandArgumentCompletions> {
        let mut completions = extension.command_argument_completions.clone();
        if let Some((live, _)) = self.runtime.live_commands(&extension.identity.path) {
            for command in &live {
                completions.remove(&command.name);
            }
        }
        if let Some(live) = self
            .runtime
            .live_command_argument_completions(&extension.identity.path)
        {
            completions.extend(live);
        }
        completions
    }

    pub fn get_registered_commands(&self) -> Vec<ResolvedCommand> {
        let commands: Vec<_> = self
            .extensions
            .iter()
            .flat_map(|e| self.live_command_snapshot(e).0)
            .collect();
        let mut counts = BTreeMap::new();
        for command in &commands {
            *counts.entry(command.name.clone()).or_insert(0usize) += 1;
        }
        let mut seen = BTreeMap::new();
        let mut taken = BTreeSet::new();
        commands
            .into_iter()
            .map(|command| {
                let occurrence = seen.entry(command.name.clone()).or_insert(0usize);
                *occurrence += 1;
                let mut suffix = *occurrence;
                let mut name = if counts[&command.name] > 1 {
                    format!("{}:{suffix}", command.name)
                } else {
                    command.name.clone()
                };
                while taken.contains(&name) {
                    suffix += 1;
                    name = format!("{}:{suffix}", command.name);
                }
                taken.insert(name.clone());
                ResolvedCommand {
                    command: command.clone(),
                    invocation_name: name,
                }
            })
            .collect()
    }
    pub fn get_command(&self, name: &str) -> Option<ResolvedCommand> {
        self.get_registered_commands()
            .into_iter()
            .find(|c| c.invocation_name == name)
    }
    pub async fn get_command_argument_completions(
        &self,
        name: &str,
        prefix: &str,
    ) -> Result<Option<Vec<AutocompleteItem>>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let resolved = self
            .get_command(name)
            .ok_or_else(|| ExtensionFailure::new(format!("Unknown extension command: {name}")))?;
        let completions = self
            .extensions
            .iter()
            .find_map(|extension| {
                let commands = self.live_command_snapshot(extension).0;
                commands
                    .iter()
                    .any(|command| Arc::ptr_eq(&command.handler, &resolved.command.handler))
                    .then(|| self.command_argument_completions_for(extension))
            })
            .and_then(|completions| completions.get(&resolved.command.name).cloned());
        let result = match completions {
            Some(completions) => completions(prefix).await?,
            None => None,
        };
        self.runtime.assert_active()?;
        Ok(result)
    }
    pub fn get_flags(&self) -> BTreeMap<String, ExtensionFlag> {
        let mut flags = BTreeMap::new();
        for ext in self.extensions.iter() {
            for flag in self
                .runtime
                .live_flags(&ext.identity.path)
                .unwrap_or_else(|| ext.flags.clone())
            {
                flags.entry(flag.name.clone()).or_insert(flag);
            }
        }
        flags
    }
    pub fn get_registered_mcp_servers(&self) -> Vec<RegisteredMcpServerDeclaration> {
        let mut servers: Vec<RegisteredMcpServerDeclaration> = Vec::new();
        for ext in self.extensions.iter() {
            for server in self
                .runtime
                .live_mcp_servers(&ext.identity.path)
                .unwrap_or_else(|| ext.mcp_servers.clone())
            {
                if !servers.iter().any(|s| s.name == server.name) {
                    servers.push(server);
                }
            }
        }
        servers
    }
    pub fn get_mcp_server_diagnostics(&self) -> Vec<String> {
        let mut owners: BTreeMap<String, &str> = BTreeMap::new();
        let mut warnings = Vec::new();
        for ext in self.extensions.iter() {
            for server in self
                .runtime
                .live_mcp_servers(&ext.identity.path)
                .unwrap_or_else(|| ext.mcp_servers.clone())
            {
                if let Some(owner) = owners.get(server.name.as_str()) {
                    warnings.push(format!("MCP server '{}' declared by both {} and {}; keeping first declaration from {}.", server.name, owner, ext.identity.path, owner));
                } else {
                    owners.insert(server.name, &ext.identity.path);
                }
            }
        }
        warnings
    }
    pub fn get_message_renderer(&self, custom_type: &str) -> Option<MessageRenderer> {
        self.get_message_renderer_owned(custom_type)
    }
    pub fn get_message_renderer_owned(&self, custom_type: &str) -> Option<MessageRenderer> {
        self.extensions.iter().find_map(|extension| {
            self.runtime
                .live_message_renderers(&extension.identity.path)
                .unwrap_or_else(|| extension.message_renderers.clone())
                .get(custom_type)
                .cloned()
        })
    }
    pub fn get_entry_renderer_owned(
        &self,
        custom_type: &str,
    ) -> Option<(EntryRenderer, Option<EntryRendererOptions>)> {
        self.extensions.iter().find_map(|extension| {
            match self.runtime.live_entry_renderers(&extension.identity.path) {
                Some(renderers) => renderers.get(custom_type).cloned(),
                None => extension
                    .entry_renderers
                    .get(custom_type)
                    .cloned()
                    .map(|renderer| {
                        (
                            renderer,
                            extension.entry_renderer_options.get(custom_type).cloned(),
                        )
                    }),
            }
        })
    }
    pub fn get_entry_renderer(&self, custom_type: &str) -> Option<EntryRenderer> {
        self.get_entry_renderer_owned(custom_type)
            .map(|(renderer, _)| renderer)
    }
    pub fn get_entry_renderer_options(&self, custom_type: &str) -> Option<EntryRendererOptions> {
        self.get_entry_renderer_owned(custom_type)
            .and_then(|(_, options)| options)
    }
    pub fn get_filesystem_policy_denied_roots(&self) -> Vec<std::path::PathBuf> {
        self.extensions
            .iter()
            .flat_map(|extension| {
                self.runtime
                    .live_filesystem_policies(&extension.identity.path)
                    .unwrap_or_else(|| extension.filesystem_policies.clone())
            })
            .flat_map(|policy| policy.denied_roots.unwrap_or_default())
            .collect()
    }

    pub async fn emit(
        &mut self,
        mut event: ExtensionEvent,
    ) -> Result<EventResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        let kind = event.kind();
        let is_tool_call_event = matches!(
            kind,
            EventKind::ToolExecutionStart
                | EventKind::ToolExecutionUpdate
                | EventKind::ToolExecutionEnd
        );
        if kind == EventKind::SessionShutdown {
            return Box::pin(self.dispatch_session_shutdown(event)).await;
        }
        let mut result = EventResult::None;
        let mut boundary = maho_ext_api::BoundaryResult::default();
        let budgeted = self.handler_budget_for(kind);
        for (path, handler) in self.handlers(kind) {
            let context = self.create_context_for_extension(Some(&path))?;
            let handled = if let Some((budget, waits, scope)) = &budgeted {
                let outcome = {
                    let handler_future = handler(&mut event, &context);
                    handler_budget::run_budgeted_handler(
                        &path,
                        kind.as_str(),
                        *budget,
                        Some((waits.as_ref(), *scope, self.settled_window)),
                        self.handler_stall_listener.as_ref(),
                        if is_tool_call_event {
                            self.tool_call_work.track(handler_future)
                        } else {
                            handler_future
                        },
                    )
                }
                .await;
                match outcome {
                    handler_budget::BudgetedHandlerOutcome::Settled(result) => result,
                    handler_budget::BudgetedHandlerOutcome::Stopped(verdict) => {
                        self.runtime.assert_active()?;
                        if verdict != handler_budget::HandlerStopVerdict::Yielded {
                            self.report_stopped_handler(&path, kind, verdict, *budget);
                        }
                        continue;
                    }
                }
            } else if is_tool_call_event {
                {
                    let handler_future = handler(&mut event, &context);
                    self.tool_call_work.track(handler_future).await
                }
            } else {
                handler(&mut event, &context).await
            };
            self.runtime.assert_active()?;
            match handled {
                Ok(EventResult::Boundary(next))
                    if matches!(kind, EventKind::TurnEnd | EventKind::AgentBeforeSettle) =>
                {
                    if let ExtensionEvent::AgentBeforeSettle {
                        entries,
                        should_continue,
                        ..
                    } = &mut event
                    {
                        for draft in next.entries.unwrap_or_default() {
                            entries.push(
                                serde_json::to_value(draft)
                                    .map_err(|error| ExtensionFailure::new(error.to_string()))?,
                            );
                        }
                        *should_continue |= next.should_continue == Some(true);
                    } else {
                        boundary
                            .entries
                            .get_or_insert_with(Vec::new)
                            .extend(next.entries.unwrap_or_default());
                        if next.should_continue == Some(true) {
                            boundary.should_continue = Some(true);
                        }
                    }
                }
                Ok(next) => {
                    if kind.is_session_before()
                        && let EventResult::SessionBefore(before) = &next
                    {
                        let cancel = before.cancel == Some(true);
                        result = next;
                        if cancel {
                            return Ok(result);
                        }
                    } else if kind == EventKind::SessionCompactRequested
                        && let EventResult::SessionBefore(before) = &next
                        && before.compaction.is_some()
                    {
                        result = next;
                        break;
                    }
                }
                Err(error) => self.report(&path, kind, error),
            }
        }
        if let ExtensionEvent::AgentBeforeSettle {
            entries,
            should_continue,
            ..
        } = event
        {
            boundary.entries = Some(
                entries
                    .into_iter()
                    .map(serde_json::from_value)
                    .collect::<Result<_, _>>()
                    .map_err(|error| {
                        ExtensionFailure::new(format!("invalid boundary draft: {error}"))
                    })?,
            );
            boundary.should_continue = Some(should_continue);
        }
        if matches!(kind, EventKind::TurnEnd | EventKind::AgentBeforeSettle) {
            return Ok(EventResult::Boundary(boundary));
        }
        Ok(result)
    }
    async fn dispatch_session_shutdown(
        &mut self,
        event: ExtensionEvent,
    ) -> Result<EventResult, ExtensionFailure> {
        let kind = EventKind::SessionShutdown;
        if self.has_handlers(kind)
            && let Some(resolve) = &self.shutdown_budget
        {
            (self.shutdown_warn_ms, self.shutdown_timeout_ms) = resolve();
        }
        let quit_deadline = match &event {
            ExtensionEvent::SessionShutdown(shutdown) if shutdown.reason == SessionReason::Quit => {
                let requested = self
                    .process_exit_requested_at
                    .lock()
                    .ok()
                    .and_then(|requested| *requested);
                let total = self
                    .shutdown_quit_budget
                    .as_ref()
                    .map_or(2_000, |resolve| resolve());
                requested.filter(|_| total > 0).map(|requested| {
                    shutdown_quit_budget::QuitDeadline::new(
                        total,
                        std::time::Instant::now,
                        requested,
                    )
                })
            }
            _ => None,
        };
        let (base_warn_ms, base_timeout_ms) = (self.shutdown_warn_ms, self.shutdown_timeout_ms);
        let mut groups: Vec<(String, Vec<ExtensionHandler>)> = Vec::new();
        for (path, handler) in self.handlers(kind) {
            if let Some((_, handlers)) = groups.iter_mut().find(|(existing, _)| *existing == path) {
                handlers.push(handler);
            } else {
                groups.push((path, vec![handler]));
            }
        }
        let mut prepared = Vec::with_capacity(groups.len());
        for (path, handlers) in groups {
            let context = self.create_context_for_extension(Some(&path))?;
            prepared.push((path, context, handlers));
        }
        let warning_listener = self.warning_listener.clone();
        let runtime = self.runtime.clone();
        let futures: Vec<ShutdownGroupFuture<'_>> = prepared
            .into_iter()
            .map(|(path, context, handlers)| {
                let warning_listener = warning_listener.clone();
                let runtime = runtime.clone();
                let quit_deadline = quit_deadline.as_ref();
                let mut group_event = event.clone();
                let future: ShutdownGroupFuture<'_> = Box::pin(async move {
                    let mut warnings = Vec::new();
                    let mut errors = Vec::new();
                    for handler in handlers {
                        let (warn_ms, timeout_ms, ends_at_quit_deadline) = if let Some(deadline) =
                            quit_deadline
                        {
                            let quit = deadline.budget_for(shutdown_quit_budget::HandlerBudget {
                                warn_ms: base_warn_ms,
                                timeout_ms: base_timeout_ms,
                            });
                            (
                                quit.budget.warn_ms,
                                quit.budget.timeout_ms,
                                quit.ends_at_quit_deadline,
                            )
                        } else {
                            (base_warn_ms, base_timeout_ms, false)
                        };
                        let outcome = Box::pin(run_shutdown_handler(
                            &path,
                            &mut group_event,
                            &context,
                            &handler,
                            ShutdownHandlerOptions {
                                warn_ms,
                                timeout_ms,
                                ends_at_quit_deadline,
                                warning_listener: warning_listener.as_ref(),
                            },
                            &mut warnings,
                        ))
                        .await;
                        if let Err(error) = runtime.assert_active() {
                            return (path, warnings, errors, Err(error));
                        }
                        if let Err(error) = outcome {
                            errors.push(error);
                        }
                    }
                    (path, warnings, errors, Ok(()))
                });
                future
            })
            .collect();
        let mut active_failure = None;
        for (path, warnings, errors, active) in join_shutdown_groups(futures).await {
            self.warnings.extend(warnings);
            for error in errors {
                self.report(&path, kind, error);
            }
            if active_failure.is_none()
                && let Err(error) = active
            {
                active_failure = Some(error);
            }
        }
        if let Some(error) = active_failure {
            return Err(error);
        }
        self.runtime.assert_active()?;
        Ok(EventResult::None)
    }
    async fn run_shutdown(
        &mut self,
        path: &str,
        event: &mut ExtensionEvent,
        context: &ExtensionContext,
        handler: &ExtensionHandler,
        ends_at_quit_deadline: bool,
    ) -> Result<EventResult, ExtensionFailure> {
        run_shutdown_handler(
            path,
            event,
            context,
            handler,
            ShutdownHandlerOptions {
                warn_ms: self.shutdown_warn_ms,
                timeout_ms: self.shutdown_timeout_ms,
                ends_at_quit_deadline,
                warning_listener: self.warning_listener.as_ref(),
            },
            &mut self.warnings,
        )
        .await
    }
    pub async fn emit_session_move(
        &mut self,
        mut event: ExtensionEvent,
    ) -> Result<Vec<ExtensionError>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let kind = event.kind();
        if !matches!(
            kind,
            EventKind::SessionMoveExport | EventKind::SessionMoveImport
        ) {
            return Err(ExtensionFailure::new("Expected a session move event"));
        }
        if let Some(budget) = &self.shutdown_budget {
            (self.shutdown_warn_ms, self.shutdown_timeout_ms) = budget();
        }
        let mut failures = Vec::new();
        for (path, handler) in self.handlers(kind) {
            let context = self.create_context_for_extension(Some(&path))?;
            if let Err(error) = self
                .run_shutdown(&path, &mut event, &context, &handler, false)
                .await
            {
                // senpi `emitSessionMove` reports every failure directly: move handlers carry state that exists
                // nowhere else, so a retired runner's failure is reported and returned too.
                let failure = ExtensionError::from_failure(path, kind.as_str(), &error);
                failures.push(failure.clone());
                self.emit_error(failure);
            }
        }
        Ok(failures)
    }

    pub async fn emit_before_agent_start(
        &mut self,
        event: BeforeAgentStartEvent,
    ) -> Result<Option<BeforeAgentStartCombinedResult>, ExtensionFailure> {
        self.emit_before_agent_start_observed(event, None).await
    }

    pub async fn emit_before_agent_start_observed(
        &mut self,
        event: BeforeAgentStartEvent,
        observe: Option<&PromptStartObserver<'_>>,
    ) -> Result<Option<BeforeAgentStartCombinedResult>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut stable_len = event.system_prompt.len();
        let mut event = ExtensionEvent::BeforeAgentStart(event);
        let mut combined = BeforeAgentStartCombinedResult::default();
        // The text a handler loses without the grant is its system prompt and its message alike (senpi#7944).
        for (path, handler, keeps_text) in self.handlers_with_kept_text(EventKind::BeforeAgentStart)
        {
            let mut context = self.create_context_for_extension(Some(&path))?;
            if let ExtensionEvent::BeforeAgentStart(current) = &event {
                let prompt = current.system_prompt.clone();
                context.get_system_prompt_fn = Arc::new(move || prompt.clone());
            }
            let before = match &event {
                ExtensionEvent::BeforeAgentStart(current) => current.system_prompt.clone(),
                _ => String::new(),
            };
            let mut parts = None;
            let mut placed = None;
            let outcome = match self
                .run_preflight_handler(
                    &path,
                    EventKind::BeforeAgentStart,
                    handler(&mut event, &context),
                )
                .await?
            {
                PreflightHandlerOutcome::Settled(result) => result,
                PreflightHandlerOutcome::Stopped(verdict, budget) => {
                    self.report_stopped_handler(
                        &path,
                        EventKind::BeforeAgentStart,
                        verdict,
                        budget,
                    );
                    self.runtime.assert_active()?;
                    continue;
                }
            };
            if let Ok(EventResult::BeforeAgentStartPlaced(_, placement)) = &outcome {
                placed = Some(*placement);
            }
            match outcome {
                Ok(
                    EventResult::BeforeAgentStart(next)
                    | EventResult::BeforeAgentStartPlaced(next, _),
                ) if keeps_text => {
                    let placement = placed.take();
                    parts = next.system_prompt_parts;
                    if let Some(message) = next.message {
                        if placement == Some(BeforeAgentStartPlacement::BeforePrompt) {
                            combined.before_prompt_messages.push(message);
                        } else {
                            combined.messages.push(message);
                        }
                    }
                    if let Some(prompt) = next.system_prompt {
                        // senpi#4447: a stable handler can extend a fully stable prompt. Once a
                        // volatile tail exists, even a rewrite can only shorten the shared part.
                        let stable = path.starts_with("<builtin:")
                            && !matches!(path.as_str(), "<builtin:hooks>" | "<builtin:memory>");
                        if stable && stable_len == before.len() {
                            stable_len = prompt.len();
                        } else if !prompt.starts_with(&before[..stable_len]) {
                            stable_len = before[..stable_len]
                                .chars()
                                .zip(prompt.chars())
                                .take_while(|(left, right)| left == right)
                                .map(|(ch, _)| ch.len_utf8())
                                .sum();
                        }
                        combined.system_prompt_stable_prefix_len =
                            (stable_len > 0 && stable_len < prompt.len()).then_some(stable_len);
                        if let ExtensionEvent::BeforeAgentStart(current) = &mut event {
                            current.system_prompt = prompt.clone();
                        }
                        combined.system_prompt = Some(prompt);
                        combined.system_prompt_parts = parts.clone();
                    }
                }
                Ok(_) => {}
                Err(error) => self.report(&path, EventKind::BeforeAgentStart, error),
            }
            if let ExtensionEvent::BeforeAgentStart(current) = &event
                && current.preview
                && let Some(observe) = observe
            {
                observe(&path, &before, &current.system_prompt, parts.as_deref());
            }
            self.runtime.assert_active()?;
        }
        Ok(
            if combined.messages.is_empty()
                && combined.before_prompt_messages.is_empty()
                && combined.system_prompt.is_none()
            {
                None
            } else {
                Some(combined)
            },
        )
    }
    pub async fn emit_input(
        &mut self,
        input: InputEvent,
    ) -> Result<InputEventResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        let original_text = input.text.clone();
        let original_images = input.images.clone();
        let mut event = ExtensionEvent::Input(input);
        for (path, handler) in self.handlers(EventKind::Input) {
            let context = self.create_context_for_extension(Some(&path))?;
            let result = match self
                .run_preflight_handler(&path, EventKind::Input, handler(&mut event, &context))
                .await?
            {
                PreflightHandlerOutcome::Settled(result) => result,
                PreflightHandlerOutcome::Stopped(verdict, budget) => {
                    self.report_stopped_handler(&path, EventKind::Input, verdict, budget);
                    self.runtime.assert_active()?;
                    continue;
                }
            };
            self.runtime.assert_active()?;
            match result {
                Ok(EventResult::Input(InputEventResult::Handled)) => {
                    return Ok(InputEventResult::Handled);
                }
                Ok(EventResult::Input(InputEventResult::Transform { text, images })) => {
                    if let ExtensionEvent::Input(current) = &mut event {
                        current.text = text;
                        if images.is_some() {
                            current.images = images;
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => self.report(&path, EventKind::Input, error),
            }
        }
        if let ExtensionEvent::Input(current) = event {
            return Ok(
                if current.text != original_text || current.images != original_images {
                    InputEventResult::Transform {
                        text: current.text,
                        images: current.images,
                    }
                } else {
                    InputEventResult::Continue
                },
            );
        }
        Err(ExtensionFailure::new("input handler replaced event kind"))
    }
    pub async fn emit_model_select(
        &mut self,
        event: ModelSelectEvent,
    ) -> Result<Option<ModelSelectEventResult>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut event = ExtensionEvent::ModelSelect(event);
        let mut combined: Option<ModelSelectEventResult> = None;
        for (path, handler, keeps_text) in self.handlers_with_kept_text(EventKind::ModelSelect) {
            let context = self.create_context_for_extension(Some(&path))?;
            if let ExtensionEvent::ModelSelect(current) = &mut event {
                current.system_prompt_options = context.get_system_prompt_options();
            }
            match handler(&mut event, &context).await {
                Ok(EventResult::ModelSelect(next))
                    if keeps_text
                        && (next.system_prompt.is_some() || next.system_prompt_name.is_some()) =>
                {
                    let result = combined.get_or_insert_with(Default::default);
                    if next.system_prompt.is_some() {
                        result.system_prompt = next.system_prompt;
                    }
                    if next.system_prompt_name.is_some() {
                        result.system_prompt_name = next.system_prompt_name;
                    }
                }
                Ok(_) => {}
                Err(error) => self.report(&path, EventKind::ModelSelect, error),
            }
            self.runtime.assert_active()?;
        }
        Ok(combined)
    }
    pub async fn emit_message_end(
        &mut self,
        message: AgentMessage,
    ) -> Result<Option<AgentMessage>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut current_message = message;
        let mut modified = false;
        let budgeted = self.handler_budget_for(EventKind::MessageEnd);
        for (path, handler) in self.handlers(EventKind::MessageEnd) {
            let context = self.create_context_for_extension(Some(&path))?;
            let mut event = ExtensionEvent::MessageEnd {
                message: current_message.clone(),
            };
            let handled = match &budgeted {
                Some((budget, waits, scope)) => {
                    let outcome = handler_budget::run_budgeted_handler(
                        &path,
                        EventKind::MessageEnd.as_str(),
                        *budget,
                        Some((waits.as_ref(), *scope, None)),
                        self.handler_stall_listener.as_ref(),
                        handler(&mut event, &context),
                    )
                    .await;
                    match outcome {
                        handler_budget::BudgetedHandlerOutcome::Settled(result) => result,
                        handler_budget::BudgetedHandlerOutcome::Stopped(verdict) => {
                            self.runtime.assert_active()?;
                            self.report_stopped_handler(
                                &path,
                                EventKind::MessageEnd,
                                verdict,
                                *budget,
                            );
                            continue;
                        }
                    }
                }
                None => handler(&mut event, &context).await,
            };
            match handled {
                Ok(EventResult::MessageEnd {
                    message: Some(next),
                }) => {
                    if next.role() != current_message.role() {
                        self.report(
                            &path,
                            EventKind::MessageEnd,
                            ExtensionFailure::new(
                                "message_end handlers must return a message with the same role",
                            ),
                        );
                    } else {
                        current_message = next;
                        modified = true;
                    }
                }
                Ok(_) => {}
                Err(error) => self.report(&path, EventKind::MessageEnd, error),
            }
            self.runtime.assert_active()?;
        }
        Ok(modified.then_some(current_message))
    }
    /// `entry_ids` stamps each message with its session entry (senpi `emitContext` copying
    /// `getSessionContextEntryId` onto the cloned messages); a handler reads them through
    /// `entry_ids.get(messages)`.
    pub async fn emit_context(
        &mut self,
        messages: &[AgentMessage],
        entry_ids: ContextEntryIds,
        exclude_path: Option<&str>,
    ) -> Result<Vec<AgentMessage>, ExtensionFailure> {
        self.emit_context_owned(messages.to_vec(), entry_ids, exclude_path)
            .await
            .map_err(|failure| failure.error)
    }
    pub async fn emit_context_owned(
        &mut self,
        messages: Vec<AgentMessage>,
        entry_ids: ContextEntryIds,
        exclude_path: Option<&str>,
    ) -> Result<Vec<AgentMessage>, OwnedContextDispatchError> {
        self.emit_context_owned_from(messages, entry_ids, exclude_path, ContextEventSource::Agent)
            .await
    }
    pub async fn emit_context_owned_from(
        &mut self,
        messages: Vec<AgentMessage>,
        entry_ids: ContextEntryIds,
        exclude_path: Option<&str>,
        source: ContextEventSource,
    ) -> Result<Vec<AgentMessage>, OwnedContextDispatchError> {
        if let Err(error) = self.runtime.assert_active() {
            return Err(OwnedContextDispatchError { messages, error });
        }
        let raw_handlers = self.raw_handlers(EventKind::Context);
        let handlers: Vec<_> = raw_handlers
            .iter()
            .map(|(path, handler)| {
                (
                    path.clone(),
                    with_provider_exclude_path(path.clone(), handler.clone()),
                )
            })
            .collect();
        if handlers.is_empty() {
            return Ok(messages);
        }
        let read_only = raw_handlers.iter().all(|(path, handler)| {
            if exclude_path == Some(path.as_str()) {
                return true;
            }
            let Some(extension) = self
                .extensions
                .iter()
                .find(|extension| extension.identity.path == *path)
            else {
                return false;
            };
            let loaded = extension
                .handlers
                .get(&EventKind::Context)
                .map_or(&[][..], Vec::as_slice);
            let loaded_options = extension
                .handler_options
                .get(&EventKind::Context)
                .map_or(&[][..], Vec::as_slice);
            if let Some(index) = loaded
                .iter()
                .position(|candidate| Arc::ptr_eq(candidate, handler))
            {
                return loaded_options
                    .get(index)
                    .and_then(|options| options.mutates_messages)
                    == Some(false);
            }
            let Some((live, live_options)) = self
                .runtime
                .live_handlers_with_options(path, EventKind::Context)
            else {
                return false;
            };
            live.iter()
                .position(|candidate| Arc::ptr_eq(candidate, handler))
                .and_then(|index| live_options.get(index))
                .and_then(|options| options.mutates_messages)
                == Some(false)
        });
        // The dispatch-time messages, kept when a handler may mutate them: the error fallback and
        // the original the entry stamps are computed over, even after an in-place edit.
        let mut fallback = (!read_only).then(|| Arc::new(messages.clone()));
        let mut entry_ids = entry_ids;
        if let Some(original) = &fallback {
            entry_ids.set_original(Arc::clone(original));
        }
        let mut event = ExtensionEvent::Context {
            messages,
            entry_ids,
            source,
        };
        for (path, handler) in handlers {
            if exclude_path == Some(path.as_str()) {
                continue;
            }
            let context = match self.create_context_for_extension(Some(&path)) {
                Ok(context) => context,
                Err(error) => {
                    let current = context_event_messages(event);
                    return Err(OwnedContextDispatchError {
                        messages: fallback.take().map_or(current, Arc::unwrap_or_clone),
                        error,
                    });
                }
            };
            match handler(&mut event, &context).await {
                Ok(EventResult::Context {
                    messages: Some(next),
                }) => {
                    if let ExtensionEvent::Context {
                        messages,
                        entry_ids,
                        ..
                    } = &mut event
                    {
                        let previous = std::mem::replace(messages, next);
                        entry_ids.replace(previous, messages);
                    }
                }
                Ok(_) => {}
                Err(error) => self.report(&path, EventKind::Context, error),
            }
            if let Err(error) = self.runtime.assert_active() {
                let current = context_event_messages(event);
                return Err(OwnedContextDispatchError {
                    messages: fallback.take().map_or(current, Arc::unwrap_or_clone),
                    error,
                });
            }
        }
        if let ExtensionEvent::Context { messages, .. } = event {
            return Ok(messages);
        }
        let current = context_event_messages(event);
        Err(OwnedContextDispatchError {
            messages: fallback.map_or(current, Arc::unwrap_or_clone),
            error: ExtensionFailure::new("context handler replaced event kind"),
        })
    }
    pub async fn emit_before_provider_request(
        &mut self,
        payload: JsonValue,
        exclude_path: Option<&str>,
    ) -> Result<JsonValue, ExtensionFailure> {
        self.emit_before_provider_request_with_metadata(payload, None, None, exclude_path)
            .await
    }
    pub async fn emit_before_provider_request_with_metadata(
        &mut self,
        payload: JsonValue,
        model: Option<Model>,
        headers: Option<BTreeMap<String, Option<String>>>,
        exclude_path: Option<&str>,
    ) -> Result<JsonValue, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut event = ExtensionEvent::BeforeProviderRequest {
            payload,
            model,
            headers,
        };
        for (path, handler) in self.handlers(EventKind::BeforeProviderRequest) {
            if exclude_path == Some(path.as_str()) {
                continue;
            }
            let context = self.create_context_for_extension(Some(&path))?;
            match handler(&mut event, &context).await {
                Ok(EventResult::ProviderPayload(next)) => {
                    if let ExtensionEvent::BeforeProviderRequest { payload, .. } = &mut event {
                        *payload = next;
                    }
                }
                Ok(_) => {}
                // senpi#8465: a handler that refuses the request stops it; any other failure is reported and the
                // request goes out as if the handler had returned nothing.
                Err(error)
                    if is_provider_request_refusal(&error)
                        || error.class.as_deref()
                            == Some("DelegationRefusedEngineCannotEnforce") =>
                {
                    return Err(error);
                }
                Err(error) => self.report(&path, EventKind::BeforeProviderRequest, error),
            }
            self.runtime.assert_active()?;
        }
        if let ExtensionEvent::BeforeProviderRequest { mut payload, .. } = event {
            if let Some(object) = payload.as_object_mut() {
                for key in [
                    "server_search_fallback",
                    "__senpi_server_search_fallback",
                    "server_search_disabled",
                    "__senpi_server_search_disabled",
                ] {
                    object.remove(key);
                }
            }
            return Ok(payload);
        }
        Err(ExtensionFailure::new(
            "provider handler replaced event kind",
        ))
    }
    pub async fn emit_before_provider_headers(
        &mut self,
        headers: BTreeMap<String, Option<String>>,
    ) -> Result<BTreeMap<String, Option<String>>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut event = ExtensionEvent::BeforeProviderHeaders { headers };
        for (path, handler) in self.handlers(EventKind::BeforeProviderHeaders) {
            let context = self.create_context_for_extension(Some(&path))?;
            if let Err(error) = handler(&mut event, &context).await {
                self.report(&path, EventKind::BeforeProviderHeaders, error);
            }
            self.runtime.assert_active()?;
        }
        if let ExtensionEvent::BeforeProviderHeaders { headers } = event {
            return Ok(headers);
        }
        Err(ExtensionFailure::new("header handler replaced event kind"))
    }
    pub async fn emit_project_trust(
        &mut self,
        cwd: std::path::PathBuf,
    ) -> Result<Option<ProjectTrustEventResult>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut event = ExtensionEvent::ProjectTrust { cwd };
        for (path, handler) in self.handlers(EventKind::ProjectTrust) {
            let context = self.create_context_for_extension(Some(&path))?;
            let result = handler(&mut event, &context).await;
            self.runtime.assert_active()?;
            match result {
                Ok(EventResult::ProjectTrust(result))
                    if result.trusted != TrustDecision::Undecided =>
                {
                    return Ok(Some(result));
                }
                Ok(_) => {}
                Err(error) => self.report(&path, EventKind::ProjectTrust, error),
            }
        }
        Ok(None)
    }
    pub async fn emit_provider_stream_event(
        &mut self,
        provider: String,
        api: String,
        model: String,
        data: JsonValue,
    ) -> Result<(), ExtensionFailure> {
        self.emit(ExtensionEvent::ProviderStreamEvent {
            provider,
            api,
            model,
            data,
        })
        .await?;
        Ok(())
    }
    pub async fn emit_session_control_wake(
        &mut self,
        reason: String,
        reasons: Vec<String>,
        delivery_ids: Option<Vec<String>>,
    ) -> Result<(), ExtensionFailure> {
        self.emit(ExtensionEvent::SessionControlWake {
            reason,
            reasons,
            delivery_ids,
        })
        .await?;
        Ok(())
    }
    pub async fn emit_tool_activated(
        &mut self,
        tool_names: Vec<String>,
    ) -> Result<(), ExtensionFailure> {
        self.emit(ExtensionEvent::ToolActivated { tool_names })
            .await?;
        Ok(())
    }
    /// senpi `external_message_admitted` (senpi#7610): a delivery another session sent entered this runtime.
    pub async fn emit_external_message_admitted(
        &mut self,
        delivery_id: String,
        text: String,
    ) -> Result<(), ExtensionFailure> {
        self.emit(ExtensionEvent::ExternalMessageAdmitted { delivery_id, text })
            .await?;
        Ok(())
    }
    pub async fn emit_resources_discover(
        &mut self,
        cwd: std::path::PathBuf,
        reason: SessionReason,
    ) -> Result<DiscoveredResources, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut combined = DiscoveredResources::default();
        let mut allow_list: Option<Vec<String>> = None;
        for (path, handler) in self.handlers(EventKind::ResourcesDiscover) {
            let mut event = ExtensionEvent::ResourcesDiscover(ResourcesDiscoverEvent {
                cwd: cwd.clone(),
                reason,
                scoped_entries: true,
            });
            let context = self.create_context_for_extension(Some(&path))?;
            match handler(&mut event, &context).await {
                Ok(EventResult::ResourcesDiscover(next)) => {
                    let convert = |entries: Vec<ResourceDiscoverEntry>| {
                        entries
                            .into_iter()
                            .map(|e| DiscoveredResourceEntry {
                                path: e.path,
                                scope: e.scope,
                                extension_path: path.clone(),
                            })
                            .collect::<Vec<_>>()
                    };
                    combined.skill_paths.extend(convert(next.skill_paths));
                    combined.prompt_paths.extend(convert(next.prompt_paths));
                    combined.theme_paths.extend(convert(next.theme_paths));
                    combined.hook_paths.extend(convert(next.hook_paths));
                    // Every list narrows the set (senpi#7777), so a later handler can only take skills away.
                    if let Some(next_list) = next.skill_allow_list {
                        allow_list =
                            Some(narrow_skill_allow_list(allow_list.as_deref(), &next_list));
                    }
                }
                Ok(_) => {}
                Err(error) => self.report(&path, EventKind::ResourcesDiscover, error),
            }
            self.runtime.assert_active()?;
        }
        combined.skill_allow_list = allow_list;
        Ok(combined)
    }
    pub async fn emit_user_bash(
        &mut self,
        command: String,
        exclude_from_context: bool,
        cwd: std::path::PathBuf,
    ) -> Result<EventResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut event = ExtensionEvent::UserBash {
            command,
            exclude_from_context,
            cwd,
        };
        for (path, handler) in self.handlers(EventKind::UserBash) {
            let context = self.create_context_for_extension(Some(&path))?;
            let result = handler(&mut event, &context).await;
            self.runtime.assert_active()?;
            match result {
                Ok(EventResult::None) => {}
                Ok(result) => return Ok(result),
                Err(error) => self.report(&path, EventKind::UserBash, error),
            }
        }
        Ok(EventResult::None)
    }
    fn begin_hook(
        &mut self,
        path: &str,
        tool_name: &str,
        tool_call_id: &str,
        hook_name: ToolHookName,
        context: &mut ExtensionContext,
    ) -> HookRun {
        let started_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let name = match hook_name {
            ToolHookName::PreToolUse => "PreToolUse",
            ToolHookName::PostToolUse => "PostToolUse",
        };
        let base = ToolHookLifecycleEvent {
            hook_run_id: format!("{tool_call_id}:{name}:{}", self.next_hook_index),
            hook_name,
            tool_name: tool_name.into(),
            tool_call_id: tool_call_id.into(),
            extension_path: path.into(),
            status_message: hook_status_message(path, hook_name),
            started_at,
            phase: ToolHookPhase::Start,
        };
        self.next_hook_index = self.next_hook_index.wrapping_add(1);
        if let Some(observer) = &self.hook_observer {
            observer(&base);
        }
        let updates = Arc::new(std::sync::Mutex::new((false, base.status_message.clone())));
        let state = Arc::clone(&updates);
        let observer = self.hook_observer.clone();
        let mut update_event = base.clone();
        update_event.phase = ToolHookPhase::Update;
        context.update_tool_hook_status = Some(Arc::new(move |message| {
            let mut state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.0 {
                return;
            }
            state.1 = sanitize_status(message);
            let mut event = update_event.clone();
            event.status_message = state.1.clone();
            if let Some(observer) = &observer {
                observer(&event);
            }
        }));
        HookRun {
            event: base,
            state: updates,
        }
    }
    fn end_hook(&self, hook: HookRun, status: ToolHookStatus, error_message: Option<String>) {
        let mut event = hook.event;
        let mut state = hook
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.0 = true;
        event.status_message = state.1.clone();
        drop(state);
        event.phase = ToolHookPhase::End {
            completed_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            status,
            error_message,
        };
        if let Some(observer) = &self.hook_observer {
            observer(&event);
        }
    }
    pub async fn emit_tool_call(
        &mut self,
        event: &mut ToolCallEvent,
    ) -> Result<Option<ToolCallEventResult>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut current = ExtensionEvent::ToolCall(event.clone());
        let mut combined = None;
        for (path, handler) in self.tool_handlers(EventKind::ToolCall, &event.tool_name) {
            let mut context = self.create_context_for_extension(Some(&path))?;
            let hook = self.begin_hook(
                &path,
                &event.tool_name,
                &event.tool_call_id,
                ToolHookName::PreToolUse,
                &mut context,
            );
            // No deadline: a tool_call handler may hold an approval prompt open. The turn's abort still ends
            // the wait, and the tool then does not run (senpi#7069).
            let waited = tool_hook_wait::wait_for_tool_hook(
                {
                    let handler_future = handler(&mut current, &context);
                    self.tool_call_work.track(handler_future)
                },
                tool_hook_wait::running_turn_signal(&context),
                0,
            )
            .await;
            let result = match waited {
                tool_hook_wait::ToolHookWaitOutcome::Settled(result) => result,
                tool_hook_wait::ToolHookWaitOutcome::Aborted => {
                    self.end_hook(hook, ToolHookStatus::Blocked, None);
                    self.runtime.assert_active()?;
                    if let ExtensionEvent::ToolCall(updated) = &current {
                        *event = updated.clone();
                    }
                    return Ok(Some(ToolCallEventResult {
                        block: Some(true),
                        reason: Some("Operation aborted".into()),
                        terminate: None,
                    }));
                }
                tool_hook_wait::ToolHookWaitOutcome::TimedOut { .. } => Ok(EventResult::None),
            };
            let (status, error) = match &result {
                Err(e) => (ToolHookStatus::Failed, Some(e.message.clone())),
                Ok(EventResult::ToolCall(r)) if r.block == Some(true) => {
                    (ToolHookStatus::Blocked, None)
                }
                Ok(_) => (ToolHookStatus::Completed, None),
            };
            self.end_hook(hook, status, error);
            self.runtime.assert_active()?;
            if let ExtensionEvent::ToolCall(updated) = &current {
                *event = updated.clone();
            }
            if let EventResult::ToolCall(next) = result? {
                let blocked = next.block == Some(true);
                combined = Some(next);
                if blocked {
                    return Ok(combined);
                }
            }
        }
        Ok(combined)
    }
    pub async fn emit_tool_result(
        &mut self,
        event: ToolResultEvent,
    ) -> Result<Option<ToolResultEventResult>, ExtensionFailure> {
        self.emit_tool_result_inner(event, None).await
    }
    /// [`Self::emit_tool_result`] with a sink for the handlers that did not complete (senpi#7232): a reported result
    /// lists them instead of rejecting the call, so `ctx.reportToolResult` answers what a caller needs to see.
    async fn emit_tool_result_inner(
        &mut self,
        event: ToolResultEvent,
        on_handler_failure: Option<
            &std::sync::Arc<std::sync::Mutex<Vec<maho_ext_api::ReportedToolResultFailure>>>,
        >,
    ) -> Result<Option<ToolResultEventResult>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let tool_name = event.tool_name.clone();
        let tool_call_id = event.tool_call_id.clone();
        let mut current = ExtensionEvent::ToolResult(event);
        let mut modified = false;
        for (path, handler) in self.tool_handlers(EventKind::ToolResult, &tool_name) {
            let mut context = self.create_context_for_extension(Some(&path))?;
            let hook = self.begin_hook(
                &path,
                &tool_name,
                &tool_call_id,
                ToolHookName::PostToolUse,
                &mut context,
            );
            let timeout_ms = tool_hook_wait::tool_result_handler_timeout_ms(&path, |name| {
                std::env::var(name).ok()
            });
            let waited = tool_hook_wait::wait_for_tool_hook(
                {
                    let handler_future = handler(&mut current, &context);
                    self.tool_call_work.track(handler_future)
                },
                tool_hook_wait::running_turn_signal(&context),
                timeout_ms,
            )
            .await;
            let result = match waited {
                tool_hook_wait::ToolHookWaitOutcome::Settled(result) => result,
                tool_hook_wait::ToolHookWaitOutcome::Aborted => {
                    self.end_hook(hook, ToolHookStatus::Failed, Some("interrupted".into()));
                    if let Some(sink) = &on_handler_failure {
                        sink.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(maho_ext_api::ReportedToolResultFailure {
                                extension_path: path.clone(),
                                error: "interrupted".into(),
                            });
                    }
                    self.runtime.assert_active()?;
                    continue;
                }
                tool_hook_wait::ToolHookWaitOutcome::TimedOut { elapsed_ms } => {
                    let message = format!(
                        "handler timed out after {elapsed_ms}ms; the tool result continues without it"
                    );
                    self.end_hook(hook, ToolHookStatus::Failed, Some(message.clone()));
                    self.runtime.assert_active()?;
                    self.emit_error(ExtensionError {
                        extension_path: path.clone(),
                        event: EventKind::ToolResult.as_str().into(),
                        error: message.clone(),
                        stack: None,
                        user_facing: None,
                    });
                    if let Some(sink) = &on_handler_failure {
                        sink.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(maho_ext_api::ReportedToolResultFailure {
                                extension_path: path.clone(),
                                error: message.clone(),
                            });
                    }
                    continue;
                }
            };
            self.end_hook(
                hook,
                if result.is_err() {
                    ToolHookStatus::Failed
                } else {
                    ToolHookStatus::Completed
                },
                result.as_ref().err().map(|e| e.message.clone()),
            );
            self.runtime.assert_active()?;
            match result {
                Ok(EventResult::ToolResult(next)) => {
                    if let ExtensionEvent::ToolResult(event) = &mut current {
                        if let Some(content) = next.content {
                            event.content = content;
                            modified = true;
                        }
                        if let Some(details) = next.details {
                            event.details = Some(details);
                            modified = true;
                        }
                        if let Some(is_error) = next.is_error {
                            event.is_error = is_error;
                            modified = true;
                        }
                        if let Some(usage) = next.usage {
                            event.usage = Some(usage);
                            modified = true;
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    if let Some(sink) = &on_handler_failure {
                        sink.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(maho_ext_api::ReportedToolResultFailure {
                                extension_path: path.clone(),
                                error: error.message.clone(),
                            });
                    }
                    self.report(&path, EventKind::ToolResult, error);
                }
            }
        }
        if let ExtensionEvent::ToolResult(event) = current {
            return Ok(modified.then_some(ToolResultEventResult {
                content: Some(event.content),
                details: event.details,
                is_error: Some(event.is_error),
                usage: event.usage,
            }));
        }
        Err(ExtensionFailure::new(
            "tool_result handler replaced event kind",
        ))
    }
}

type ShutdownGroupOutcome = (
    String,
    Vec<String>,
    Vec<ExtensionFailure>,
    Result<(), ExtensionFailure>,
);
type ShutdownGroupFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = ShutdownGroupOutcome> + Send + 'a>>;

async fn join_shutdown_groups(
    mut groups: Vec<ShutdownGroupFuture<'_>>,
) -> Vec<ShutdownGroupOutcome> {
    let mut outputs: Vec<Option<ShutdownGroupOutcome>> = (0..groups.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut all_done = true;
        for (future, output) in groups.iter_mut().zip(outputs.iter_mut()) {
            if output.is_none() {
                match future.as_mut().poll(cx) {
                    std::task::Poll::Ready(value) => *output = Some(value),
                    std::task::Poll::Pending => all_done = false,
                }
            }
        }
        if all_done {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    outputs.into_iter().flatten().collect()
}

struct ShutdownHandlerOptions<'a> {
    warn_ms: u64,
    timeout_ms: u64,
    ends_at_quit_deadline: bool,
    warning_listener: Option<&'a WarningListener>,
}

/// Whose `session_stop` handler runs, the budget it runs under, and where its slow-handler warning goes.
struct StopHandlerBudget<'a> {
    owner: &'a str,
    warn_ms: u64,
    timeout_ms: u64,
    warning_listener: Option<&'a WarningListener>,
}

/// One `session_stop` handler under the `session_shutdown` budget (senpi#7084): at `timeout_ms` the event's own
/// signal is aborted and the handler's future is dropped at once, with no grace period, and the owner is reported as
/// failed. A handler that would have answered after that is not waited for, so the remaining owners never wait on it.
/// `warn_ms`/`timeout_ms == 0` disable that threshold. The still-running warning goes to the runner's warning
/// listener, never straight to the terminal.
async fn run_stop_session_handler(
    event: &mut ExtensionEvent,
    context: &ExtensionContext,
    handler: &ExtensionHandler,
    budget: StopHandlerBudget<'_>,
) -> Result<EventResult, ExtensionFailure> {
    let StopHandlerBudget {
        owner,
        warn_ms,
        timeout_ms,
        warning_listener,
    } = budget;
    let signal = AbortSignal::default();
    if let ExtensionEvent::SessionStop(stop) = event {
        stop.signal = Some(signal.clone());
    }
    let future = handler(event, context);
    tokio::pin!(future);
    let warn = tokio::time::sleep(Duration::from_millis(warn_ms));
    tokio::pin!(warn);
    let cap = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(cap);
    let mut warned = false;
    loop {
        tokio::select! {
            result = &mut future => return result,
            () = &mut warn, if !warned && warn_ms > 0 => {
                warned = true;
                if let Some(listener) = warning_listener {
                    listener(&format!("Extension {owner} is still running its session_stop handler after {warn_ms}ms."));
                }
            }
            () = &mut cap, if timeout_ms > 0 => {
                signal.abort();
                // The budget is spent: the abort is raised and the future is dropped on return, so the owner is
                // reported as failed whether or not the handler would have answered, and the other owners still
                // run (senpi#7084).
                return Err(ExtensionFailure::new(format!(
                    "session_stop handler timed out after {timeout_ms}ms"
                )));
            }
        }
    }
}

/// One reported `tool_result` (senpi#7232): the id is `<calling id>/reported-<n>`, which never collides with the
/// `<calling id>/<n>` ids of calls made through `execute_tool`. The dispatch is the ordinary `emit_tool_result`, so a
/// handler gets the same per-handler timeout and interrupt, its changes chain into the next handler's event, and
/// "changed nothing" stays `None`. A handler that fails, overruns or is interrupted is listed in `failures` and the
/// remaining handlers still run, so the reporting tool is never rejected for one of them.
pub async fn report_tool_result_with(
    runner: &mut ExtensionRunner,
    caller_id: &str,
    ordinal: u32,
    report: maho_ext_api::ReportedToolResult,
) -> maho_ext_api::ReportedToolResultOutcome {
    let tool_call_id = format!("{caller_id}/reported-{ordinal}");
    let event = maho_ext_api::ToolResultEvent {
        tool_call_id: tool_call_id.clone(),
        parent_tool_call_id: Some(caller_id.to_owned()),
        tool_name: report.tool_name,
        input: report.input,
        content: report.content,
        details: report.details,
        is_error: report.is_error,
        usage: None,
    };
    let failures_sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    // The inner dispatch returns `Err` only for a stale runtime or a handler that replaced the event kind. A reported
    // result must still answer (senpi#7232: the call never rejects for it), so the failure is listed and `result` stays
    // `None` rather than fabricating a change.
    let result = match runner
        .emit_tool_result_inner(event, Some(&failures_sink))
        .await
    {
        Ok(result) => result,
        Err(error) => {
            failures_sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(maho_ext_api::ReportedToolResultFailure {
                    extension_path: String::new(),
                    error: error.message.clone(),
                });
            None
        }
    };
    let failures = std::mem::take(
        &mut *failures_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    maho_ext_api::ReportedToolResultOutcome {
        tool_call_id,
        result,
        failures,
    }
}

async fn run_shutdown_handler(
    path: &str,
    event: &mut ExtensionEvent,
    context: &ExtensionContext,
    handler: &ExtensionHandler,
    options: ShutdownHandlerOptions<'_>,
    warnings: &mut Vec<String>,
) -> Result<EventResult, ExtensionFailure> {
    let started_at = std::time::Instant::now();
    let signal = AbortSignal::default();
    match event {
        ExtensionEvent::SessionShutdown(shutdown) => shutdown.signal = Some(signal.clone()),
        ExtensionEvent::SessionMoveExport {
            signal: current, ..
        }
        | ExtensionEvent::SessionMoveImport {
            signal: current, ..
        } => *current = signal.clone(),
        _ => {}
    }
    let future = handler(event, context);
    tokio::pin!(future);
    let warn = tokio::time::sleep(Duration::from_millis(options.warn_ms));
    tokio::pin!(warn);
    let cap = tokio::time::sleep(Duration::from_millis(options.timeout_ms));
    tokio::pin!(cap);
    let mut warned = false;
    loop {
        tokio::select! {
            result = &mut future => return result,
            () = &mut warn, if options.warn_ms > 0 && !warned => {
                warned = true;
                let cap_note = if options.timeout_ms > 0 { format!(" (hard cap {}ms)", options.timeout_ms) } else { String::new() };
                let message = format!("Extension {path} is still running its session_shutdown handler after {}ms{cap_note}.", options.warn_ms);
                if let Some(listener) = options.warning_listener { listener(&message); }
                warnings.push(message);
            }
            () = &mut cap, if options.timeout_ms > 0 => {
                signal.abort();
                if options.ends_at_quit_deadline {
                    let message = format!("Extension {path} session_shutdown handler overran the quit budget after {}ms; quitting without it.", started_at.elapsed().as_millis());
                    if let Some(listener) = options.warning_listener { listener(&message); }
                    warnings.push(message);
                    return Ok(EventResult::None);
                }
                return Err(ExtensionFailure::new(format!("handler timed out after {}ms", options.timeout_ms)));
            }
        }
    }
}

fn sanitize_terminal(text: &str) -> String {
    let mut output = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']' | 'P' | '_' | '^' | 'X') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || c == '\u{9c}' {
                            break;
                        }
                        if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) | None => {}
            }
        } else if ch == '\u{9b}' {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else if ch == '\r' {
            output.push('\n');
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
        } else if ch == ' ' || ch == '\t' {
            if !output.ends_with(' ') {
                output.push(' ');
            }
        } else if !ch.is_control() || ch == '\n' {
            output.push(ch);
        }
    }
    output
}
fn bounded_status(message: &str) -> String {
    if message.chars().count() > 79 {
        format!("{}...", message.chars().take(76).collect::<String>())
    } else {
        message.into()
    }
}
fn sanitize_status(message: &str) -> String {
    bounded_status(
        &sanitize_terminal(message)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    )
}
fn hook_status_message(path: &str, hook_name: ToolHookName) -> String {
    match path {
        "<builtin:permission-system>" => "matching project rules".into(),
        "<builtin:bash-timeout>" => "applying bash timeout".into(),
        "<builtin:compaction>" => match hook_name {
            ToolHookName::PreToolUse => "checking compaction state".into(),
            ToolHookName::PostToolUse => "checking tool result size".into(),
        },
        "<builtin:tool-pair-guard>" => "checking tool/result pairs".into(),
        _ => {
            let name = path
                .strip_prefix("<builtin:")
                .and_then(|s| s.strip_suffix('>'))
                .or_else(|| path.strip_prefix('<').and_then(|s| s.strip_suffix('>')))
                .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path));
            let name = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
            bounded_status(&format!("running {name}"))
        }
    }
}

#[cfg(test)]
mod stop_session_tests {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;

    struct NoopSession;
    impl ToolSessionManager for NoopSession {
        fn session_id(&self) -> &str {
            "s"
        }
        fn session_file(&self) -> Option<&Path> {
            None
        }
    }
    impl SessionManager for NoopSession {
        fn get_entries(&self) -> Vec<SessionEntry> {
            Vec::new()
        }
        fn get_branch(&self) -> Vec<SessionEntry> {
            Vec::new()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }

    struct NoopActions;
    impl ExtensionActions for NoopActions {
        fn send_message(
            &self,
            _: CustomMessage,
            _: SendMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            Ok(())
        }
        fn send_user_message(
            &self,
            _: UserMessageContent,
            _: SendUserMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            Ok(())
        }
        fn append_entry(&self, _: &str, _: Option<JsonValue>) -> Result<(), ExtensionFailure> {
            Ok(())
        }
        fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
            Ok(Vec::new())
        }
    }
    impl ExtensionContextActions for NoopActions {
        fn get_model(&self) -> Option<Model> {
            None
        }
        fn get_service_tier(&self) -> Option<ServiceTier> {
            None
        }
        fn get_effective_service_tier(&self) -> Option<ServiceTier> {
            None
        }
        fn get_signal(&self) -> Option<AbortSignal> {
            None
        }
        fn get_steering_signal(&self) -> Option<AbortSignal> {
            None
        }
        fn get_thinking_level(&self) -> Option<ThinkingLevel> {
            None
        }
        fn get_scoped_models(&self) -> Vec<ScopedModel> {
            Vec::new()
        }
        fn get_agent_dir(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }
        fn is_idle(&self) -> bool {
            true
        }
        fn is_project_trusted(&self) -> bool {
            true
        }
        fn is_compacting(&self) -> bool {
            false
        }
        fn get_system_prompt(&self) -> String {
            String::new()
        }
        fn get_system_prompt_options(&self) -> BuildSystemPromptOptions {
            BuildSystemPromptOptions::default()
        }
        fn abort(&self, _: Option<AbortSource>) {}
        fn has_queued_person_input(&self) -> bool {
            false
        }
        fn todo_turn_end_backstop_enabled(&self) -> bool {
            false
        }
        fn has_pending_messages(&self) -> bool {
            false
        }
        fn shutdown(&self) {}
        fn get_context_usage(&self) -> Option<ContextUsage> {
            None
        }
        fn get_compaction_settings(&self) -> CompactionSettings {
            CompactionSettings {
                enabled: false,
                reserve_tokens: 0,
                keep_recent_tokens: 0,
            }
        }
        fn get_resolved_compaction_settings(&self) -> Option<ResolvedCompactionSettings> {
            None
        }
        fn get_compaction_preparation(&self) -> Option<CompactionPreparationDetails> {
            None
        }
        fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64> {
            None
        }
        fn get_prompt_cache_goal_backstop_max_seconds(&self) -> Option<f64> {
            None
        }
        fn get_prompt_cache_keep_alive_settings(&self) -> PromptCacheKeepAliveSettings {
            PromptCacheKeepAliveSettings {
                enabled: false,
                max_requests_per_session: 0,
                max_cost_usd_per_session: 0.0,
                margin_seconds: 0.0,
            }
        }
        fn get_prompt_cache_prefix_request(
            &self,
            _: maho_ext_api::PromptCachePrefixRequestOptions,
        ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::PromptCachePrefixResult> {
            Box::pin(async { Err(ExtensionFailure::new("no")) })
        }
        fn get_look_at_settings(&self) -> LookAtSettings {
            LookAtSettings {
                enabled: false,
                models: None,
            }
        }
        fn get_ask_user_settings(&self) -> AskUserSettings {
            AskUserSettings {
                enabled: false,
                timeout_minutes: 0.0,
            }
        }
        fn get_image_settings(&self) -> ImageSettings {
            ImageSettings {
                auto_resize: false,
                block_images: false,
                max_historical_images: None,
            }
        }
        fn session_settings(&self) -> &dyn ExtensionSessionSettings {
            self
        }
        fn compact(&self, _: CompactOptions) {}
        fn prepare_provider_request(
            &self,
            _: Vec<AgentMessage>,
        ) -> maho_ext_api::ExtensionFuture<'_, ProviderRequestPreparation> {
            Box::pin(async { Err(ExtensionFailure::new("no")) })
        }
        fn get_kill_guard_session_env(
            &self,
            base: &BTreeMap<String, String>,
        ) -> Result<BTreeMap<String, String>, String> {
            Ok(base.clone())
        }
        fn check_reload_veto(&self) -> maho_ext_api::ExtensionFuture<'_, ReloadVetoDecision> {
            Box::pin(async {
                Ok(ReloadVetoDecision {
                    cancelled: false,
                    reason: None,
                })
            })
        }
        fn get_message_revision(&self) -> u64 {
            0
        }
        fn request_reload(&self) -> maho_ext_api::ExtensionFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn begin_compaction(&self, _: BeginCompactionOptions) -> Option<AbortSignal> {
            None
        }
        fn update_compaction(&self, _: UpdateCompactionOptions) {}
        fn end_compaction(&self, _: EndCompactionOptions) {}
        fn apply_compaction(
            &self,
            _: CompactionResult,
            _: ApplyCompactionOptions,
        ) -> maho_ext_api::ExtensionFuture<'_, ApplyCompactionResult> {
            Box::pin(async { Ok(ApplyCompactionResult::Applied) })
        }
        fn get_loaded_hook_sources(&self) -> LoadedHookSources {
            LoadedHookSources {
                cwd: std::env::temp_dir(),
                agent_dir: std::env::temp_dir(),
                global_hooks_path: std::env::temp_dir(),
                project_hooks_path: std::env::temp_dir(),
                global_settings_hooks: None,
                project_settings_hooks: None,
                global_hook_source_paths: Vec::new(),
                project_hook_source_paths: Vec::new(),
                pre_session_hook_source_paths: Vec::new(),
                runtime_hook_source_paths: Vec::new(),
            }
        }
        fn kernel_tools(&self) -> Option<&dyn maho_ext_api::ExtensionKernelTools> {
            None
        }
    }
    impl ExtensionSessionSettings for NoopActions {
        fn get_retry_fallback_settings(&self) -> RetryFallbackSettings {
            RetryFallbackSettings {
                model_fallback: false,
                chains: BTreeMap::new(),
                revert_policy: FallbackRevertPolicy::Never,
            }
        }
        fn set_fallback_chain<'a>(
            &'a self,
            _: &'a str,
            _: &'a [String],
        ) -> ExtensionFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn remove_fallback_chain<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn set_model_fallback_enabled(&self, _: bool) -> ExtensionFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn set_fallback_revert_policy(&self, _: FallbackRevertPolicy) -> ExtensionFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn reload(&self) -> ExtensionFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn get_fallback_status(&self) -> Option<RetryFallbackStatus> {
            None
        }
    }

    #[tokio::test]
    async fn stop_session_without_provider_runner_returns_err() {
        let manager = ContextSessionManager {
            session: Arc::new(NoopSession),
            actions: Arc::new(NoopActions),
            runtime: ExtensionRuntime::default(),
            reload: ReloadState::default(),
            models_reload: ReloadState::<bool>::default(),
            provider_runner: None,
            errors: Arc::new(|_| {}),
        };
        let err = manager.stop_session("tool").await.unwrap_err();
        assert_eq!(
            err.message,
            "This session cannot be stopped from an extension"
        );
    }

    #[test]
    fn for_each_entry_where_is_forwarded_to_the_host_session() {
        // A filtered scan must reach the host's override; the trait default would call `get_entries`,
        // which this fixture refuses.
        struct FilteredScanSession {
            filtered_scans: std::sync::atomic::AtomicUsize,
        }
        impl ToolSessionManager for FilteredScanSession {
            fn session_id(&self) -> &str {
                "s"
            }
            fn session_file(&self) -> Option<&Path> {
                None
            }
        }
        impl SessionManager for FilteredScanSession {
            fn get_entries(&self) -> Vec<SessionEntry> {
                panic!("a filtered scan must not materialize the whole history")
            }
            fn get_branch(&self) -> Vec<SessionEntry> {
                Vec::new()
            }
            fn get_leaf_id(&self) -> Option<String> {
                None
            }
            fn get_session_name(&self) -> Option<String> {
                None
            }
            fn for_each_entry_where(
                &self,
                _keep: &SessionEntryFilter<'_>,
                _visit: &mut dyn FnMut(SessionEntry),
            ) {
                self.filtered_scans
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let session = Arc::new(FilteredScanSession {
            filtered_scans: std::sync::atomic::AtomicUsize::new(0),
        });
        let manager = ContextSessionManager {
            session: session.clone(),
            actions: Arc::new(NoopActions),
            runtime: ExtensionRuntime::default(),
            reload: ReloadState::default(),
            models_reload: ReloadState::<bool>::default(),
            provider_runner: None,
            errors: Arc::new(|_| {}),
        };
        manager.for_each_entry_where(&|_| true, &mut |_: SessionEntry| {});
        assert_eq!(
            session
                .filtered_scans
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }
}
