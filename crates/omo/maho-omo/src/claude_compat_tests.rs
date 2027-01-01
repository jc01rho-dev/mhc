//! Claude command routing regressions (upstream mhc 46e730e64e): a routed command's task is
//! cancelled by a session abort and posts no result, a `model:` command switches this session only,
//! and loading notes go to the debug log instead of stderr.

use super::*;
use maho_ext_api::{
    AbortSignal, AbortSource, AgentMessage, ApplyCompactionOptions, ApplyCompactionResult,
    AskUserSettings, AutocompleteProviderFactory, BeginCompactionOptions, BuildSystemPromptOptions,
    CompactOptions, CompactionResult, CompactionSettings, ComponentFactory, ContextUsage,
    CustomMessage, CustomUiOptions, EndCompactionOptions, ExecOptions, ExecResult,
    ExecuteToolError, ExecuteToolErrorCode, ExecuteToolFuture, ExecuteToolOptions,
    ExtensionActions, ExtensionContextActions, ExtensionEvent, ExtensionFuture,
    ExtensionKernelTools, ExtensionMode, ExtensionRuntime, ExtensionSessionActions,
    ExtensionSessionSettings, ExtensionUi, ExtensionUiDialogOptions, ExtensionWidgetOptions,
    FallbackRevertPolicy, ImageSettings, JsonValue, LazyToolActivator, LoadedHookSources,
    LookAtSettings, Model, ModelRegistry, NotificationType, PromptCacheKeepAliveSettings,
    ProviderRequestPreparation, RegisteredCommand, ReloadVetoDecision, RetryFallbackSettings,
    RetryFallbackStatus, ScopedModel, SendMessageOptions, ServiceTier, SessionEntry,
    SessionManager, SlashCommandInfo, Theme, ThinkingLevel, ToolInfo, ToolSessionManager, UiFuture,
    UpdateCompactionOptions, UserMessageContent, WidgetContent,
};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::sync::Notify;

struct TestUi(Mutex<Vec<(String, NotificationType)>>);
impl TestUi {
    fn notices(&self) -> Vec<(String, NotificationType)> {
        self.0.lock().expect("notices").clone()
    }
}
impl ExtensionUi for TestUi {
    fn select<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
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
        self.0
            .lock()
            .expect("notices")
            .push((message.to_owned(), kind));
    }
    fn set_status(&self, _: &str, _: Option<&str>) {}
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
        Box::pin(async { Err("UI not available".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
    fn add_autocomplete_provider(
        &self,
        _: AutocompleteProviderFactory,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
}

/// Message actions: records nothing and accepts everything, or refuses user messages when told to.
struct RecordingActions {
    refuse_user_messages: Arc<AtomicBool>,
}
impl ExtensionActions for RecordingActions {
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
        if self.refuse_user_messages.load(Ordering::SeqCst) {
            return Err(ExtensionFailure::new("send refused"));
        }
        Ok(())
    }
    fn append_entry(&self, _: &str, _: Option<JsonValue>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        // The routed path calls `execute_tool` directly; no tool listing is needed.
        Ok(Vec::new())
    }
}

/// The session model is mutable state the extension reads through `ExtensionContextActions`
/// and switches through `ExtensionSessionActions`, like the real host session.
struct TestSession {
    switches: Arc<Switches>,
}
impl ToolSessionManager for TestSession {
    fn session_id(&self) -> &str {
        "session"
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}
impl SessionManager for TestSession {
    fn extension_context_actions(&self) -> Option<&dyn ExtensionContextActions> {
        Some(self)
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
impl ExtensionContextActions for TestSession {
    fn get_model(&self) -> Option<Model> {
        self.switches.current.lock().expect("switches").clone()
    }
    fn get_service_tier(&self) -> Option<ServiceTier> {
        None
    }
    fn get_scoped_models(&self) -> Vec<ScopedModel> {
        Vec::new()
    }
    fn get_agent_dir(&self) -> PathBuf {
        "/tmp/agent".into()
    }
    fn is_idle(&self) -> bool {
        true
    }
    fn is_project_trusted(&self) -> bool {
        true
    }
    fn get_signal(&self) -> Option<AbortSignal> {
        None
    }
    fn abort(&self, _: Option<AbortSource>) {}
    fn has_pending_messages(&self) -> bool {
        false
    }
    fn request_reload(&self) -> ExtensionFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn is_compacting(&self) -> bool {
        false
    }
    fn check_reload_veto(&self) -> ExtensionFuture<'_, ReloadVetoDecision> {
        Box::pin(async {
            Ok(ReloadVetoDecision {
                cancelled: false,
                reason: None,
            })
        })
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
    ) -> ExtensionFuture<'_, ProviderRequestPreparation> {
        Box::pin(async { Err(ExtensionFailure::new("unused provider request")) })
    }
    fn begin_compaction(&self, _: BeginCompactionOptions) -> Option<AbortSignal> {
        None
    }
    fn update_compaction(&self, _: UpdateCompactionOptions) {}
    fn end_compaction(&self, _: EndCompactionOptions) {}
    fn get_message_revision(&self) -> u64 {
        0
    }
    fn apply_compaction(
        &self,
        _: CompactionResult,
        _: ApplyCompactionOptions,
    ) -> ExtensionFuture<'_, ApplyCompactionResult> {
        Box::pin(async { Ok(ApplyCompactionResult::Applied) })
    }
    fn get_system_prompt(&self) -> String {
        String::new()
    }
    fn get_system_prompt_options(&self) -> BuildSystemPromptOptions {
        BuildSystemPromptOptions::default()
    }
    fn get_loaded_hook_sources(&self) -> LoadedHookSources {
        LoadedHookSources {
            cwd: "/tmp".into(),
            agent_dir: "/tmp/agent".into(),
            global_hooks_path: "/tmp/global".into(),
            project_hooks_path: "/tmp/project".into(),
            global_settings_hooks: None,
            project_settings_hooks: None,
            global_hook_source_paths: Vec::new(),
            project_hook_source_paths: Vec::new(),
            pre_session_hook_source_paths: Vec::new(),
            runtime_hook_source_paths: Vec::new(),
        }
    }
    fn kernel_tools(&self) -> Option<&dyn ExtensionKernelTools> {
        None
    }
}
impl ExtensionSessionSettings for TestSession {
    fn get_retry_fallback_settings(&self) -> RetryFallbackSettings {
        RetryFallbackSettings {
            model_fallback: false,
            chains: Default::default(),
            revert_policy: FallbackRevertPolicy::Never,
        }
    }
    fn set_fallback_chain<'a>(&'a self, _: &'a str, _: &'a [String]) -> ExtensionFuture<'a, ()> {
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

fn model(id: &str, provider: &str) -> Model {
    serde_json::from_value(serde_json::json!({
        "id": id, "name": id, "provider": provider, "api": "faux", "baseUrl": "",
        "reasoning": true, "input": ["text"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 4096, "maxTokens": 1024
    }))
    .expect("model")
}

struct Registry(Vec<Model>);
impl ModelRegistry for Registry {
    fn get_all(&self) -> Vec<Model> {
        self.0.clone()
    }
    fn get_available(&self) -> Vec<Model> {
        self.0.clone()
    }
    fn find(&self, provider: &str, id: &str) -> Option<Model> {
        self.0
            .iter()
            .find(|model| model.provider == provider && model.id == id)
            .cloned()
    }
    fn has_configured_auth(&self, _: &Model) -> bool {
        true
    }
    fn get_api_key_for_provider<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}

/// Records which model-switch entry point the extension used and holds the live session model.
#[derive(Default)]
struct Switches {
    session: Mutex<Vec<String>>,
    persisted: Mutex<Vec<String>>,
    current: Mutex<Option<Model>>,
}

/// A session whose `task` tool blocks until its call is aborted.
struct Actions {
    switches: Arc<Switches>,
    task_entered: Arc<Notify>,
    task_cancelled: Arc<Notify>,
    task_runs: Arc<AtomicUsize>,
}
impl ExtensionSessionActions for Actions {
    fn set_session_name(&self, _: &str) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_session_name(&self) -> Result<Option<String>, ExtensionFailure> {
        Ok(None)
    }
    fn set_label(&self, _: &str, _: Option<&str>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn execute_tool<'a>(
        &'a self,
        name: &'a str,
        _: JsonValue,
        options: ExecuteToolOptions,
    ) -> ExecuteToolFuture<'a> {
        let signal = options.signal.expect("a routed task carries a signal");
        self.task_runs.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            self.task_entered.notify_one();
            signal.cancelled().await;
            self.task_cancelled.notify_one();
            Err(ExecuteToolError {
                code: ExecuteToolErrorCode::Blocked,
                tool_name: name.into(),
                message: "cancelled".into(),
                active_tools: Vec::new(),
            })
        })
    }
    fn get_active_tools(&self) -> Result<Vec<String>, ExtensionFailure> {
        Ok(vec!["task".into()])
    }
    fn set_active_tools(&self, _: Vec<String>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn refresh_tools(&self) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn register_removed_tool_hint(&self, _: &str, _: &str) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn register_lazy_tool_activator(&self, _: LazyToolActivator) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_commands(&self) -> Result<Vec<SlashCommandInfo>, ExtensionFailure> {
        Ok(Vec::new())
    }
    fn set_model(&self, model: Model) -> ExtensionFuture<'_, bool> {
        self.switches
            .persisted
            .lock()
            .expect("switches")
            .push(model.id.clone());
        *self.switches.current.lock().expect("switches") = Some(model);
        Box::pin(async { Ok(true) })
    }
    fn get_thinking_level(&self) -> Result<ThinkingLevel, ExtensionFailure> {
        Ok(ThinkingLevel::Minimal)
    }
    fn set_thinking_level(&self, _: ThinkingLevel) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn set_session_model(&self, model: Model) -> ExtensionFuture<'_, bool> {
        self.switches
            .session
            .lock()
            .expect("switches")
            .push(model.id.clone());
        *self.switches.current.lock().expect("switches") = Some(model);
        Box::pin(async { Ok(true) })
    }
    fn set_session_thinking_level(&self, _: ThinkingLevel) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn set_session_fast_mode(&self, _: bool) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn exec<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: &'a Path,
        _: ExecOptions,
    ) -> ExtensionFuture<'a, ExecResult> {
        Box::pin(async { Err(ExtensionFailure::new("unexpected exec")) })
    }
}

struct Harness {
    _root: tempfile::TempDir,
    api: ExtensionApi,
    ui: Arc<TestUi>,
    switches: Arc<Switches>,
    task_entered: Arc<Notify>,
    task_cancelled: Arc<Notify>,
    task_runs: Arc<AtomicUsize>,
    refuse_user_messages: Arc<AtomicBool>,
}

impl Harness {
    /// Registers `commands` on a runtime whose session can run a blocking `task`.
    fn new(commands: compat::CommandRecord) -> Self {
        let root = tempfile::tempdir().expect("root");
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).expect("cwd");
        let runtime = ExtensionRuntime::default();
        let switches = Arc::new(Switches::default());
        *switches.current.lock().expect("switches") = Some(model("first", "faux"));
        let task_entered = Arc::new(Notify::new());
        let task_cancelled = Arc::new(Notify::new());
        let task_runs = Arc::new(AtomicUsize::new(0));
        runtime.bind_session_actions(Arc::new(Actions {
            switches: Arc::clone(&switches),
            task_entered: Arc::clone(&task_entered),
            task_cancelled: Arc::clone(&task_cancelled),
            task_runs: Arc::clone(&task_runs),
        }));
        let mut api = ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("compat-test", cwd, Default::default()),
            Default::default(),
            Default::default(),
            runtime,
        );
        let refuse_user_messages = Arc::new(AtomicBool::new(false));
        api.runtime.bind(Arc::new(RecordingActions {
            refuse_user_messages: Arc::clone(&refuse_user_messages),
        }));
        NativeClaudeResources {
            commands,
            mcp_servers: BTreeMap::new(),
            skill_paths: Vec::new(),
            notes: Vec::new(),
            debug_log: None,
            overrides: ModelOverrides::default(),
        }
        .register(&mut api);
        let ui = Arc::new(TestUi(Mutex::new(Vec::new())));
        Self {
            _root: root,
            api,
            ui,
            switches,
            task_entered,
            task_cancelled,
            task_runs,
            refuse_user_messages,
        }
    }

    fn command(&self, name: &str) -> RegisteredCommand {
        self.api
            .registered
            .commands
            .iter()
            .find(|command| command.name == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} registered"))
    }

    fn current_model_id(&self) -> Option<String> {
        self.switches
            .current
            .lock()
            .expect("switches")
            .as_ref()
            .map(|model| model.id.clone())
    }

    /// Drives the extension's registered `agent_settled` handler, as the host does when a turn ends.
    async fn settle(&self, context: &ExtensionContext) {
        let handler = self
            .api
            .registered
            .handlers
            .get(&EventKind::AgentSettled)
            .and_then(|handlers| handlers.first())
            .cloned()
            .expect("AgentSettled handler registered");
        let mut event = ExtensionEvent::AgentSettled {
            fallback_exhausted: None,
        };
        handler(&mut event, context)
            .await
            .expect("AgentSettled handler succeeds");
    }

    /// Switches the session model through the host's session action, as a manual `/model` does.
    async fn set_session_model(&self, id: &str) {
        assert!(
            self.api
                .set_session_model(model(id, "faux"))
                .await
                .expect("session model switch"),
            "the session accepted the model switch"
        );
    }

    fn context(&self, signal: Option<AbortSignal>) -> ExtensionContext {
        ExtensionContext {
            ui: self.ui.clone(),
            mode: ExtensionMode::Print,
            has_ui: false,
            cwd: self._root.path().join("project"),
            agent_dir: self._root.path().to_path_buf(),
            session_manager: Arc::new(TestSession {
                switches: Arc::clone(&self.switches),
            }),
            model_registry: Arc::new(Registry(vec![
                model("first", "faux"),
                model("second", "faux"),
                model("third", "faux"),
            ])),
            model: None,
            thinking_level: None,
            service_tier: None,
            effective_service_tier: None,
            scoped_models: Vec::new(),
            goal_store_file: None,
            loaded_extension_paths: Vec::new(),
            signal,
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
}

fn command(model: Option<&str>, agent: Option<&str>, subtask: bool) -> compat::CommandDefinition {
    compat::CommandDefinition {
        template: "Run $ARGUMENTS".into(),
        model: model.map(str::to_owned),
        agent: agent.map(str::to_owned),
        subtask: Some(subtask),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_session_abort_cancels_a_routed_command_and_posts_no_result() {
    // Given a command routed to a blocking task and a command-context signal
    let harness = Harness::new(BTreeMap::from([(
        "audit".into(),
        command(None, Some("explore"), false),
    )]));
    let handler = harness.command("audit").handler;
    let signal = AbortSignal::default();
    let context = harness.context(Some(signal.clone()));

    // Arm both waits before the task can notify, so neither wakeup is lost.
    let entered = harness.task_entered.notified();
    let cancelled = harness.task_cancelled.notified();
    tokio::pin!(entered);
    tokio::pin!(cancelled);

    // When the command runs and the session is aborted while its task runs
    let running = handler("src/lib.rs", &context);
    tokio::pin!(running);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::select! {
            () = &mut entered => {}
            result = &mut running => panic!("the command ended before its task started: {result:?}"),
        }
    })
    .await
    .expect("the task started");
    signal.abort();

    // Then the task sees the abort and the command ends without a failure. The command keeps
    // running while the task is cancelled, so it must be polled alongside the wait for the
    // cancellation: a wait that stops polling the command would never let it observe the abort.
    // The command owns the task's abort signal: once it finishes, the task must have been
    // cancelled. Both futures are awaited together so the command keeps polling the task while
    // the task's cancellation notification is in flight (the notification is not a happens-before
    // barrier for the command returning).
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (result, ()) = tokio::join!(&mut running, cancelled);
        result
    })
    .await
    .expect("the command ended");
    result.expect("an aborted command is not a failure");
    assert_eq!(harness.task_runs.load(Ordering::SeqCst), 1);
    assert!(
        harness.ui.notices().is_empty(),
        "{:?}",
        harness.ui.notices()
    );
}

#[tokio::test]
async fn a_pre_aborted_context_starts_the_task_aborted() {
    // Given a context signal that is already aborted
    let harness = Harness::new(BTreeMap::from([(
        "audit".into(),
        command(None, Some("explore"), false),
    )]));
    let signal = AbortSignal::default();
    signal.abort();

    // When the command runs, then the routed task starts cancelled rather than live
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        (harness.command("audit").handler)("src", &harness.context(Some(signal))),
    )
    .await
    .expect("the command ended")
    .expect("an aborted command is not a failure");
    assert_eq!(harness.task_runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_model_override_switches_the_session_not_the_saved_default() {
    // Given a direct command whose model names an available model
    let harness = Harness::new(BTreeMap::from([(
        "big".into(),
        command(Some("faux/second"), None, false),
    )]));

    // When /big runs
    (harness.command("big").handler)("x", &harness.context(None))
        .await
        .expect("command");

    // Then the session-scoped switch ran and the persisting one did not
    assert_eq!(
        *harness.switches.session.lock().expect("switches"),
        vec!["second".to_owned()]
    );
    assert!(
        harness
            .switches
            .persisted
            .lock()
            .expect("switches")
            .is_empty(),
        "the saved default model must not change"
    );
}

#[test]
fn loading_notes_go_to_the_injected_debug_log() {
    // Given a plugin install path that no longer exists, so discovery records an error, and an
    // in-memory debug-log sink (tests never share the process-wide debug log).
    let root = tempfile::tempdir().expect("root");
    let home = root.path().join("home");
    let claude = home.join(".claude");
    let cwd = root.path().join("project");
    std::fs::create_dir_all(claude.join("plugins")).expect("plugins");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::write(
        claude.join("plugins/installed_plugins.json"),
        serde_json::json!({
            "version": 1,
            "plugins": {
                "gone@test": {
                    "installPath": root.path().join("missing"),
                    "scope": "user",
                    "version": "1"
                }
            }
        })
        .to_string(),
    )
    .expect("database");
    let notes = Arc::new(Mutex::new(Vec::new()));
    let mut resources = NativeClaudeResources::load(&cwd, &home, &claude).expect("resources");
    resources.debug_log = Some(DebugLog::in_memory(Arc::clone(&notes)));

    // When the resources register
    resources.register(&mut ExtensionApi::new(
        maho_ext_api::LoadedExtension::new("compat-test", cwd, Default::default()),
        Default::default(),
        Default::default(),
        ExtensionRuntime::default(),
    ));

    // Then the plugin error is one note in that log naming the plugin and the reason
    let log = notes.lock().expect("notes").clone();
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].contains("Claude plugin gone@test"), "{log:?}");
    assert!(
        log[0].contains("installation path does not exist"),
        "{log:?}"
    );
}

#[tokio::test]
async fn a_model_override_reverts_when_the_turn_settles() {
    // Given a direct command whose model names an available model, and a session on another model
    let harness = Harness::new(BTreeMap::from([(
        "big".into(),
        command(Some("faux/second"), None, false),
    )]));
    let context = harness.context(None);

    // When /big runs, then the turn starts on the command's model
    (harness.command("big").handler)("x", &context)
        .await
        .expect("command");
    assert_eq!(
        *harness.switches.session.lock().expect("switches"),
        vec!["second".to_owned()]
    );
    assert_eq!(harness.current_model_id().as_deref(), Some("second"));

    // When the turn settles, then the session switches back to the model it had before
    harness.settle(&context).await;
    assert_eq!(
        *harness.switches.session.lock().expect("switches"),
        vec!["second".to_owned(), "first".to_owned()]
    );
    assert_eq!(harness.current_model_id().as_deref(), Some("first"));

    // A second settlement does not switch again: the pending revert was consumed
    harness.settle(&context).await;
    assert_eq!(
        *harness.switches.session.lock().expect("switches"),
        vec!["second".to_owned(), "first".to_owned()]
    );
}

#[tokio::test]
async fn a_model_override_keeps_a_model_the_user_picked_meanwhile() {
    // Given a command turn that switched the session to faux/second
    let harness = Harness::new(BTreeMap::from([(
        "big".into(),
        command(Some("faux/second"), None, false),
    )]));
    let context = harness.context(None);
    (harness.command("big").handler)("x", &context)
        .await
        .expect("command");

    // When the user switches to another model while that turn runs
    harness.set_session_model("first").await;

    // Then the settlement does not undo the user's choice
    harness.settle(&context).await;
    assert_eq!(
        *harness.switches.session.lock().expect("switches"),
        vec!["second".to_owned(), "first".to_owned()]
    );
    assert_eq!(harness.current_model_id().as_deref(), Some("first"));
}

#[tokio::test]
async fn a_refused_send_reverts_the_override_its_command_installed() {
    let harness = Harness::new(BTreeMap::from([(
        "big".into(),
        command(Some("faux/second"), None, false),
    )]));
    harness.refuse_user_messages.store(true, Ordering::SeqCst);

    let result = (harness.command("big").handler)("x", &harness.context(None)).await;

    assert!(result.is_err());
    assert_eq!(harness.current_model_id().as_deref(), Some("first"));
}

#[tokio::test]
async fn a_refused_command_without_a_model_keeps_another_turns_override() {
    // Given a running turn on its command's model
    let harness = Harness::new(BTreeMap::from([
        ("big".into(), command(Some("faux/second"), None, false)),
        ("plain".into(), command(None, None, false)),
    ]));
    let context = harness.context(None);
    (harness.command("big").handler)("x", &context)
        .await
        .expect("command");

    // When a command that names no model cannot send its message
    harness.refuse_user_messages.store(true, Ordering::SeqCst);
    let result = (harness.command("plain").handler)("x", &context).await;

    // Then the running turn keeps its model, and its own settlement still reverts it
    assert!(result.is_err());
    assert_eq!(harness.current_model_id().as_deref(), Some("second"));
    harness.settle(&context).await;
    assert_eq!(harness.current_model_id().as_deref(), Some("first"));
}

#[tokio::test]
async fn overrides_in_a_row_return_to_the_original_model() {
    let harness = Harness::new(BTreeMap::from([
        ("big".into(), command(Some("faux/second"), None, false)),
        ("other".into(), command(Some("faux/third"), None, false)),
    ]));
    let context = harness.context(None);

    // The second command starts before the first one's settlement is handled
    for name in ["big", "other"] {
        (harness.command(name).handler)("x", &context)
            .await
            .expect("command");
    }
    assert_eq!(harness.current_model_id().as_deref(), Some("third"));

    harness.settle(&context).await;
    assert_eq!(harness.current_model_id().as_deref(), Some("first"));
}

// Restored from the inline test module (moved here when the tests were split out).
#[test]
fn native_resources_load_project_overrides_without_opencode_discovery() -> std::io::Result<()> {
    // Given
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let claude = home.join(".claude");
    let cwd = root.path().join("project");
    for path in [
        claude.join("commands"),
        cwd.join(".claude/commands"),
        cwd.join(".claude/skills/example"),
        cwd.join(".opencode/commands"),
    ] {
        std::fs::create_dir_all(path)?;
    }
    std::fs::write(claude.join("commands/shared.md"), "user")?;
    std::fs::write(
        cwd.join(".claude/commands/shared.md"),
        "---\nargument-hint: file\n---\nproject",
    )?;
    std::fs::write(cwd.join(".opencode/commands/ignored.md"), "ignored")?;
    std::fs::write(
        cwd.join(".mcp.json"),
        r#"{"mcpServers":{"local":{"command":"native","args":["serve"]}}}"#,
    )?;
    // When
    let resources = NativeClaudeResources::load(&cwd, &home, &claude)?;
    // Then
    assert_eq!(resources.commands.len(), 1);
    assert_eq!(
        resources.commands["shared"].argument_hint.as_deref(),
        Some("file")
    );
    assert_eq!(resources.skill_paths, vec![cwd.join(".claude/skills")]);
    let declaration = mcp_declaration(resources.mcp_servers["local"].clone());
    assert_eq!(declaration.command.as_deref(), Some("native"));
    assert_eq!(declaration.args, Some(vec!["serve".into()]));
    Ok(())
}

#[test]
fn remote_mcp_keeps_native_oauth_and_disabled_state() {
    // Given
    let config = compat::McpServerConfig::Remote {
        url: "https://example.test/mcp".into(),
        headers: Some(BTreeMap::from([("X-Test".into(), "value".into())])),
        oauth: Some(compat::McpOAuthConfig {
            client_id: Some("native".into()),
            scopes: Some(vec!["read".into()]),
        }),
        enabled: false,
    };
    // When
    let declaration = mcp_declaration(config);
    // Then
    assert_eq!(declaration.transport, Some(McpTransport::Http));
    assert_eq!(declaration.enabled, Some(false));
    let oauth = declaration.oauth.expect("OAuth declaration");
    assert_eq!(oauth.client_id.as_deref(), Some("native"));
    assert_eq!(oauth.scopes, Some(vec!["read".into()]));
}

#[test]
fn loaded_commands_and_mcps_reach_the_native_host_registration() {
    // Given
    let resources = NativeClaudeResources {
        commands: BTreeMap::from([(
            "demo:run".into(),
            compat::CommandDefinition {
                argument_hint: Some("path".into()),
                template: "$ARGUMENTS".into(),
                ..Default::default()
            },
        )]),
        mcp_servers: BTreeMap::from([(
            "demo:mcp".into(),
            compat::McpServerConfig::Local {
                command: vec!["native".into(), "serve".into()],
                environment: None,
                enabled: true,
            },
        )]),
        skill_paths: Vec::new(),
        notes: Vec::new(),
        debug_log: None,
        overrides: ModelOverrides::default(),
    };
    let mut api = ExtensionApi::new(
        maho_ext_api::LoadedExtension::new(
            "compat-test",
            PathBuf::from("/repo"),
            Default::default(),
        ),
        Default::default(),
        Default::default(),
        Default::default(),
    );
    // When
    resources.register(&mut api);
    // Then
    assert_eq!(api.registered.commands.len(), 1);
    assert_eq!(api.registered.commands[0].name, "demo:run");
    assert_eq!(
        api.registered.commands[0].argument_hint.as_deref(),
        Some("path")
    );
    assert_eq!(api.registered.mcp_servers.len(), 1);
    assert_eq!(
        api.registered.mcp_servers[0].config.command.as_deref(),
        Some("native")
    );
}

#[test]
fn installed_plugin_commands_skills_and_mcps_enter_native_resources() -> std::io::Result<()> {
    // Given
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let claude = home.join(".claude");
    let cwd = root.path().join("project");
    let plugin = root.path().join("plugin");
    for path in [
        claude.join("plugins"),
        cwd.clone(),
        plugin.join("commands"),
        plugin.join("skills/check"),
    ] {
        std::fs::create_dir_all(path)?;
    }
    std::fs::write(
        claude.join("plugins/installed_plugins.json"),
        serde_json::json!({
            "version":1,"plugins":{"demo@test":{"installPath":plugin,"scope":"user","version":"1"}}
        })
        .to_string(),
    )?;
    std::fs::write(plugin.join("commands/run.md"), "Run")?;
    std::fs::write(
        plugin.join("skills/check/SKILL.md"),
        "---\nname: check\ndescription: Check\n---\nCheck",
    )?;
    std::fs::write(
        plugin.join(".mcp.json"),
        r#"{"mcpServers":{"local":{"command":"native"}}}"#,
    )?;
    // When
    let resources = NativeClaudeResources::load(&cwd, &home, &claude)?;
    // Then
    assert!(resources.commands.contains_key("demo:run"));
    assert!(resources.commands.contains_key("demo:check"));
    assert_eq!(resources.skill_paths, vec![plugin.join("skills")]);
    assert_eq!(resources.mcp_servers.len(), 1);
    Ok(())
}
