//! Claude command routing regressions (upstream mhc 46e730e64e): a routed command's task is
//! cancelled by a session abort and posts no result, a `model:` command switches this session only,
//! and loading notes go to the debug log instead of stderr.

use super::*;
use maho_ext_api::{
    ExecuteToolError, ExecuteToolErrorCode, ExecuteToolFuture, ExecuteToolOptions,
    ExtensionActions, ExtensionSessionActions, ExtensionUi, ExtensionUiDialogOptions, Model,
    ModelRegistry, NotificationType, SessionEntry, SessionManager, SlashCommandInfo, ThinkingLevel,
    ToolInfo, ToolSessionManager, UiFuture,
};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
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

/// Message actions: records nothing, accepts everything (the routed path only reads them).
struct RecordingActions;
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

struct TestSession;
impl ToolSessionManager for TestSession {
    fn session_id(&self) -> &str {
        "session"
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}
impl SessionManager for TestSession {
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

/// Records which model-switch entry point the extension used.
#[derive(Default)]
struct Switches {
    session: Mutex<Vec<String>>,
    persisted: Mutex<Vec<String>>,
}

/// A session whose `task` tool blocks until its call is aborted.
struct Actions {
    switches: Arc<Switches>,
    task_entered: Arc<Notify>,
    task_cancelled: Arc<Notify>,
    task_runs: AtomicUsize,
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
            .push(model.id);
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
            .push(model.id);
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
}

impl Harness {
    /// Registers `commands` on a runtime whose session can run a blocking `task`.
    fn new(commands: compat::CommandRecord) -> Self {
        let root = tempfile::tempdir().expect("root");
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).expect("cwd");
        let runtime = ExtensionRuntime::default();
        let switches = Arc::new(Switches::default());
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
        api.runtime.bind(Arc::new(RecordingActions));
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

    fn context(&self, signal: Option<AbortSignal>) -> ExtensionContext {
        ExtensionContext {
            ui: self.ui.clone(),
            mode: ExtensionMode::Print,
            has_ui: false,
            cwd: self._root.path().join("project"),
            agent_dir: self._root.path().to_path_buf(),
            session_manager: Arc::new(TestSession),
            model_registry: Arc::new(Registry(vec![
                model("first", "faux"),
                model("second", "faux"),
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

    // When the command runs and the session is aborted while its task runs
    let running = handler("src/lib.rs", &context);
    tokio::pin!(running);
    tokio::select! {
        () = &mut entered => {}
        result = &mut running => panic!("the command ended before its task started: {result:?}"),
    }
    signal.abort();

    // Then the task sees the abort and the command ends without a failure
    tokio::time::timeout(std::time::Duration::from_secs(10), cancelled)
        .await
        .expect("the task was cancelled");
    tokio::time::timeout(std::time::Duration::from_secs(10), running)
        .await
        .expect("the command ended")
        .expect("an aborted command is not a failure");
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
    let api = harness.api.clone();

    // When /big runs, then the turn starts on the command's model
    (harness.command("big").handler)("x", &context)
        .await
        .expect("command");
    assert_eq!(
        *harness.switches.session.lock().expect("switches"),
        vec!["second".to_owned()]
    );
    assert!(harness.overrides().take_pending_for_test().is_some());

    // When the turn settles, then the session switches back to the model it had before
    harness.settle(&api, &context).await;
    assert_eq!(
        *harness.switches.session.lock().expect("switches"),
        vec!["second".to_owned(), "first".to_owned()]
    );
    assert!(harness.overrides().take_pending_for_test().is_none());
}

#[tokio::test]
async fn a_model_override_keeps_a_model_the_user_picked_meanwhile() {
    // Given a command turn that switched the session to faux/second
    let harness = Harness::new(BTreeMap::from([(
        "big".into(),
        command(Some("faux/second"), None, false),
    )]));
    let context = harness.context(None);
    let api = harness.api.clone();
    (harness.command("big").handler)("x", &context)
        .await
        .expect("command");

    // When the user switches to another model while that turn runs
    harness.set_session_model("first");

    // Then the settlement does not undo the user's choice
    harness.settle(&api, &context).await;
    assert_eq!(
        *harness.switches.session.lock().expect("switches"),
        vec!["second".to_owned(), "first".to_owned()]
    );
}
