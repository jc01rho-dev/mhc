use maho_ext_api::*;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
struct Session(Option<Arc<dyn ExtensionContextActions>>);

/// Wraps the bound session's actions, overriding only the decided continuation the host reports
/// (senpi#3900). Every other call forwards to the session's own actions.
struct ContinuationOverride {
    inner: Arc<dyn ExtensionContextActions>,
    continuation: &'static str,
}
impl ExtensionContextActions for ContinuationOverride {
    fn get_model(&self) -> Option<Model> {
        self.inner.get_model()
    }
    fn prepare_provider_request(
        &self,
        messages: Vec<AgentMessage>,
    ) -> ExtensionFuture<'_, ProviderRequestPreparation> {
        self.inner.prepare_provider_request(messages)
    }
    fn apply_compaction(
        &self,
        result: CompactionResult,
        options: ApplyCompactionOptions,
    ) -> ExtensionFuture<'_, ApplyCompactionResult> {
        self.inner.apply_compaction(result, options)
    }
    fn get_service_tier(&self) -> Option<ServiceTier> {
        self.inner.get_service_tier()
    }
    fn get_scoped_models(&self) -> Vec<ScopedModel> {
        self.inner.get_scoped_models()
    }
    fn get_agent_dir(&self) -> PathBuf {
        self.inner.get_agent_dir()
    }
    fn is_idle(&self) -> bool {
        self.inner.is_idle()
    }
    fn is_project_trusted(&self) -> bool {
        self.inner.is_project_trusted()
    }
    fn get_signal(&self) -> Option<AbortSignal> {
        self.inner.get_signal()
    }
    fn abort(&self, source: Option<AbortSource>) {
        self.inner.abort(source)
    }
    fn end_response(&self) -> bool {
        self.inner.end_response()
    }
    fn has_pending_messages(&self) -> bool {
        self.inner.has_pending_messages()
    }
    fn request_reload(&self) -> ExtensionFuture<'_, ()> {
        self.inner.request_reload()
    }
    fn is_compacting(&self) -> bool {
        self.inner.is_compacting()
    }
    fn check_reload_veto(&self) -> ExtensionFuture<'_, ReloadVetoDecision> {
        self.inner.check_reload_veto()
    }
    fn shutdown(&self) {
        self.inner.shutdown()
    }
    fn get_context_usage(&self) -> Option<ContextUsage> {
        self.inner.get_context_usage()
    }
    fn get_compaction_settings(&self) -> CompactionSettings {
        self.inner.get_compaction_settings()
    }
    fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64> {
        self.inner.get_prompt_cache_safe_wait_seconds()
    }
    fn get_prompt_cache_goal_backstop_max_seconds(&self) -> Option<f64> {
        self.inner.get_prompt_cache_goal_backstop_max_seconds()
    }
    fn get_prompt_cache_keep_alive_settings(&self) -> PromptCacheKeepAliveSettings {
        self.inner.get_prompt_cache_keep_alive_settings()
    }
    fn get_look_at_settings(&self) -> LookAtSettings {
        self.inner.get_look_at_settings()
    }
    fn get_ask_user_settings(&self) -> AskUserSettings {
        self.inner.get_ask_user_settings()
    }
    fn get_image_settings(&self) -> ImageSettings {
        self.inner.get_image_settings()
    }
    fn session_settings(&self) -> &dyn ExtensionSessionSettings {
        self.inner.session_settings()
    }
    fn compact(&self, options: CompactOptions) {
        self.inner.compact(options)
    }
    fn begin_compaction(&self, options: BeginCompactionOptions) -> Option<AbortSignal> {
        self.inner.begin_compaction(options)
    }
    fn update_compaction(&self, options: UpdateCompactionOptions) {
        self.inner.update_compaction(options)
    }
    fn end_compaction(&self, options: EndCompactionOptions) {
        self.inner.end_compaction(options)
    }
    fn get_message_revision(&self) -> u64 {
        self.inner.get_message_revision()
    }
    fn get_system_prompt(&self) -> String {
        self.inner.get_system_prompt()
    }
    fn get_system_prompt_options(&self) -> BuildSystemPromptOptions {
        self.inner.get_system_prompt_options()
    }
    fn get_loaded_hook_sources(&self) -> LoadedHookSources {
        self.inner.get_loaded_hook_sources()
    }
    fn kernel_tools(&self) -> Option<&dyn ExtensionKernelTools> {
        self.inner.kernel_tools()
    }
    fn last_agent_end_continuation(&self) -> Option<&'static str> {
        Some(self.continuation)
    }
}

/// Wraps the bound session's actions with a pending person input and no decided continuation, so the
/// host's continuation decision is still open (senpi#3900).
struct PendingInputOverride {
    inner: Arc<dyn ExtensionContextActions>,
}
impl ExtensionContextActions for PendingInputOverride {
    fn get_model(&self) -> Option<Model> {
        self.inner.get_model()
    }
    fn prepare_provider_request(
        &self,
        messages: Vec<AgentMessage>,
    ) -> ExtensionFuture<'_, ProviderRequestPreparation> {
        self.inner.prepare_provider_request(messages)
    }
    fn apply_compaction(
        &self,
        result: CompactionResult,
        options: ApplyCompactionOptions,
    ) -> ExtensionFuture<'_, ApplyCompactionResult> {
        self.inner.apply_compaction(result, options)
    }
    fn get_service_tier(&self) -> Option<ServiceTier> {
        self.inner.get_service_tier()
    }
    fn get_scoped_models(&self) -> Vec<ScopedModel> {
        self.inner.get_scoped_models()
    }
    fn get_agent_dir(&self) -> PathBuf {
        self.inner.get_agent_dir()
    }
    fn is_idle(&self) -> bool {
        self.inner.is_idle()
    }
    fn is_project_trusted(&self) -> bool {
        self.inner.is_project_trusted()
    }
    fn get_signal(&self) -> Option<AbortSignal> {
        self.inner.get_signal()
    }
    fn get_steering_signal(&self) -> Option<AbortSignal> {
        self.inner.get_steering_signal()
    }
    fn get_thinking_level(&self) -> Option<ThinkingLevel> {
        self.inner.get_thinking_level()
    }
    fn abort(&self, source: Option<AbortSource>) {
        self.inner.abort(source)
    }
    fn end_response(&self) -> bool {
        self.inner.end_response()
    }
    fn has_pending_messages(&self) -> bool {
        true
    }
    fn has_queued_person_input(&self) -> bool {
        true
    }
    fn request_reload(&self) -> ExtensionFuture<'_, ()> {
        self.inner.request_reload()
    }
    fn is_compacting(&self) -> bool {
        self.inner.is_compacting()
    }
    fn check_reload_veto(&self) -> ExtensionFuture<'_, ReloadVetoDecision> {
        self.inner.check_reload_veto()
    }
    fn shutdown(&self) {
        self.inner.shutdown()
    }
    fn get_context_usage(&self) -> Option<ContextUsage> {
        self.inner.get_context_usage()
    }
    fn get_compaction_settings(&self) -> CompactionSettings {
        self.inner.get_compaction_settings()
    }
    fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64> {
        self.inner.get_prompt_cache_safe_wait_seconds()
    }
    fn get_prompt_cache_goal_backstop_max_seconds(&self) -> Option<f64> {
        self.inner.get_prompt_cache_goal_backstop_max_seconds()
    }
    fn get_prompt_cache_keep_alive_settings(&self) -> PromptCacheKeepAliveSettings {
        self.inner.get_prompt_cache_keep_alive_settings()
    }
    fn get_look_at_settings(&self) -> LookAtSettings {
        self.inner.get_look_at_settings()
    }
    fn get_ask_user_settings(&self) -> AskUserSettings {
        self.inner.get_ask_user_settings()
    }
    fn get_image_settings(&self) -> ImageSettings {
        self.inner.get_image_settings()
    }
    fn session_settings(&self) -> &dyn ExtensionSessionSettings {
        self.inner.session_settings()
    }
    fn compact(&self, options: CompactOptions) {
        self.inner.compact(options)
    }
    fn begin_compaction(&self, options: BeginCompactionOptions) -> Option<AbortSignal> {
        self.inner.begin_compaction(options)
    }
    fn update_compaction(&self, options: UpdateCompactionOptions) {
        self.inner.update_compaction(options)
    }
    fn end_compaction(&self, options: EndCompactionOptions) {
        self.inner.end_compaction(options)
    }
    fn get_message_revision(&self) -> u64 {
        self.inner.get_message_revision()
    }
    fn get_system_prompt(&self) -> String {
        self.inner.get_system_prompt()
    }
    fn get_system_prompt_options(&self) -> BuildSystemPromptOptions {
        self.inner.get_system_prompt_options()
    }
    fn get_loaded_hook_sources(&self) -> LoadedHookSources {
        self.inner.get_loaded_hook_sources()
    }
    fn kernel_tools(&self) -> Option<&dyn ExtensionKernelTools> {
        self.inner.kernel_tools()
    }
    fn last_agent_end_continuation(&self) -> Option<&'static str> {
        None
    }
}

/// Binds the context to the session with a pending person input whose continuation is not decided yet.
pub fn bind_session_with_pending_input(
    context: &mut ExtensionContext,
) -> maho_core::agent_session::AgentSession {
    let session = bind_session(context);
    let inner = session.extension_context_actions();
    context.session_manager = Arc::new(Session(Some(Arc::new(PendingInputOverride { inner }))));
    session
}
/// Binds the context to the session and reports `continuation` as the host's decided continuation
/// for the last agent_end (senpi#3900), so a deferred turn-end report has one to read.
pub fn bind_session_with_continuation(
    context: &mut ExtensionContext,
    continuation: &'static str,
) -> maho_core::agent_session::AgentSession {
    let session = bind_session(context);
    let inner = session.extension_context_actions();
    context.session_manager = Arc::new(Session(Some(Arc::new(ContinuationOverride {
        inner,
        continuation,
    }))));
    session
}
impl ToolSessionManager for Session {
    fn session_id(&self) -> &str {
        "s"
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}
impl SessionManager for Session {
    fn extension_context_actions(&self) -> Option<&dyn ExtensionContextActions> {
        self.0.as_deref()
    }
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
struct Registry;
impl ModelRegistry for Registry {
    fn get_all(&self) -> Vec<Model> {
        Vec::new()
    }
    fn get_available(&self) -> Vec<Model> {
        Vec::new()
    }
    fn find(&self, _: &str, _: &str) -> Option<Model> {
        None
    }
    fn has_configured_auth(&self, _: &Model) -> bool {
        false
    }
    fn get_api_key_for_provider<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}
#[derive(Default)]
pub struct Ui {
    pub idle_handlers: std::sync::Arc<std::sync::Mutex<Vec<maho_ext_api::IdleEscapeHandler>>>,
    pub statuses: std::sync::Mutex<Vec<(String, Option<String>)>>,
    pub selection: std::sync::Mutex<Option<String>>,
    pub choices: std::sync::Mutex<Vec<Vec<String>>>,
    pub notices: std::sync::Mutex<Vec<String>>,
    pub notice_types: std::sync::Mutex<Vec<NotificationType>>,
    /// Signalled on every `notify` (a stored permit, so a notice before the wait is not lost).
    pub noticed: tokio::sync::Notify,
}
impl ExtensionUi for Ui {
    fn select<'a>(
        &'a self,
        _: &'a str,
        choices: &'a [String],
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async move {
            self.choices.lock().unwrap().push(choices.to_vec());
            self.selection.lock().unwrap().clone()
        })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn input<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn notify(&self, message: &str, kind: NotificationType) {
        self.notice_types.lock().unwrap().push(kind);
        self.notices.lock().unwrap().push(message.to_owned());
        self.noticed.notify_one();
    }
    fn on_idle_escape(
        &self,
        handler: maho_ext_api::IdleEscapeHandler,
    ) -> Result<Option<maho_ext_api::UiUnsubscribe>, ExtensionFailure> {
        self.idle_handlers.lock().unwrap().push(handler.clone());
        let handlers = self.idle_handlers.clone();
        Ok(Some(Box::new(move || {
            handlers
                .lock()
                .unwrap()
                .retain(|existing| !std::sync::Arc::ptr_eq(existing, &handler));
        })))
    }
    fn set_status(&self, key: &str, text: Option<&str>) {
        self.statuses
            .lock()
            .unwrap()
            .push((key.into(), text.map(str::to_owned)));
    }
    fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {}
    fn set_header(&self, _: Option<ComponentFactory>) {}
    fn set_footer(&self, _: Option<ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(&self, _: ComponentFactory, _: CustomUiOptions) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err("UI unavailable".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}
pub fn context() -> ExtensionContext {
    ExtensionContext {
        ui: Arc::new(Ui::default()),
        mode: ExtensionMode::Tui,
        has_ui: true,
        cwd: "/tmp".into(),
        agent_dir: "/tmp/agent".into(),
        session_manager: Arc::new(Session(None)),
        model_registry: Arc::new(Registry),
        model: None,
        thinking_level: None,
        service_tier: None,
        effective_service_tier: None,
        scoped_models: Vec::new(),
        goal_store_file: None,
        loaded_extension_paths: Vec::new(),
        signal: None,
        steering_signal: None,
        is_idle_fn: Arc::new(|| true),
        wait_for_idle_fn: Arc::new(|| Box::pin(async {})),
        is_project_trusted_fn: Arc::new(|| true),
        is_compacting_fn: Arc::new(|| false),
        get_system_prompt_fn: Arc::new(String::new),
        get_system_prompt_options_fn: Arc::new(BuildSystemPromptOptions::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}
pub fn bind_session(context: &mut ExtensionContext) -> maho_core::agent_session::AgentSession {
    use maho_core::{
        agent_session::*, model_runtime::*, session_manager::SessionManager, settings_manager::*,
    };
    let stream: maho_agent::types::StreamFn =
        Arc::new(|_, _, _| maho_ai::types::AssistantMessageEventStream::assistant());
    let session = AgentSession::new(AgentSessionConfig {
        agent: maho_agent::Agent::new(maho_agent::AgentOptions {
            stream_fn: Some(stream),
            ..Default::default()
        }),
        session_manager: SessionManager::in_memory(&context.cwd.to_string_lossy(), None, None),
        settings_manager: SettingsManager::from_storage(
            Box::<InMemorySettingsStorage>::default(),
            false,
        ),
        cwd: context.cwd.to_string_lossy().into_owned(),
        agent_dir: Some(context.agent_dir.to_string_lossy().into_owned()),
        fallback_now: None,
        retry_random: None,
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: Default::default(),
        custom_tools: Vec::new(),
        model_runtime: Some(
            ModelRuntime::create_sync(CreateModelRuntimeOptions {
                providers: Some(Vec::new()),
                agent_dir: Some(context.agent_dir.clone()),
                models_path: Some(context.agent_dir.join("models.json")),
                auth_path: Some(context.agent_dir.join("auth.json")),
                allow_model_network: Some(false),
                refresh_on_create: Some(false),
                ..Default::default()
            })
            .expect("valid model runtime"),
        ),
        model_registry: None,
        uses_default_stream_function: Some(false),
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: Some(false),
    })
    .unwrap();
    context.session_manager = Arc::new(Session(Some(session.extension_context_actions())));
    session
}

/// Test seam for senpi#4050: fire the idle-Escape handlers a context registered, in order.
pub fn press_idle_escape(ui: &Ui) -> bool {
    let handlers = ui.idle_handlers.lock().unwrap().clone();
    handlers.iter().any(|handler| handler())
}

/// Test seam: arm a monitor wait on `monitor` for goal `goal_id` at `now_ms`.
pub fn arm_monitor_wait(
    monitor: &mut crate::monitor_continuation::MonitorAwareGoalContinuation,
    goal_id: &str,
    now_ms: f64,
) {
    let goal: crate::types::Goal = serde_json::from_value(serde_json::json!({
        "id": goal_id, "threadId": "s", "objective": "work", "status": "active",
        "tokensUsed": 0, "timeUsedSeconds": 0, "createdAt": 0, "updatedAt": 0
    }))
    .expect("goal fixture");
    monitor.sync_goal(Some(&goal));
    monitor.set_wake_source_count("task", 1.0, &[], now_ms, 30_000.0);
    monitor.arm_timer(
        crate::wait_progress::GoalWaitKind::Monitor,
        60_000.0,
        60_000.0,
        false,
        now_ms,
    );
}
