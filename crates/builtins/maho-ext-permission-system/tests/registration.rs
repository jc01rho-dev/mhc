use crate::context_support::context_with_ui;
use maho_ext_api::{
    EventBus, EventKind, EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionEvent,
    ExtensionFailure, ExtensionMode, ExtensionRuntime, ExtensionSessionActions,
    ExtensionSessionProfile, ExtensionUi, ExtensionUiDialogOptions, FlagValue, JsonValue,
    LoadedExtension, Model, ModelRegistry, NotificationType, SessionEntry, SessionManager,
    SourceInfo, Theme, ToolCallEvent, ToolCallEventResult, ToolDefinition, ToolPermissionRequest,
    ToolResult, ToolSessionManager, UiFuture,
};
use maho_ext_permission_system::{PermissionSystem, cli::parse_permission_flag_entries};
use serde_json::json;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[test]
fn registers_policy_flags_and_lifecycle() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("permission", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    PermissionSystem.register(&mut api);
    assert_eq!(
        api.registered
            .flags
            .iter()
            .map(|flag| flag.name.as_str())
            .collect::<Vec<_>>(),
        vec!["permission", "permission-preset"]
    );
    for kind in [
        EventKind::SessionStart,
        EventKind::ToolCall,
        EventKind::SessionShutdown,
    ] {
        assert_eq!(api.registered.handlers[&kind].len(), 1);
    }
}

struct TestSession(String);
impl ToolSessionManager for TestSession {
    fn session_id(&self) -> &str {
        &self.0
    }
    fn session_file(&self) -> Option<&std::path::Path> {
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

struct TestModels;
impl ModelRegistry for TestModels {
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
    fn get_api_key_for_provider<'a>(
        &'a self,
        _: &'a str,
    ) -> maho_ext_api::ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}

#[derive(Default)]
struct TestUi {
    /// Every notification, in order.
    notices: Mutex<Vec<(String, NotificationType)>>,
    /// Runs while a permission prompt is open, which is then answered "Allow once"; unset answers `answer`.
    on_select: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// The choice a prompt gets when `on_select` is unset.
    answer: Mutex<Option<String>>,
    /// When set, answers each prompt by awaiting this hook instead of using `answer`.
    select_hook: Mutex<
        Option<
            Arc<
                dyn Fn() -> std::pin::Pin<
                        Box<dyn std::future::Future<Output = Option<String>> + Send>,
                    > + Send
                    + Sync,
            >,
        >,
    >,
    /// How many prompts reached `select`.
    prompts: AtomicUsize,
}
impl TestUi {
    fn notices(&self) -> Vec<(String, NotificationType)> {
        self.notices.lock().expect("notices").clone()
    }
    fn prompts(&self) -> usize {
        self.prompts.load(Ordering::SeqCst)
    }
}
impl ExtensionUi for TestUi {
    fn select<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        let hook = self.select_hook.lock().expect("select hook").clone();
        if let Some(hook) = hook {
            return Box::pin(async move { hook().await });
        }
        let answer = match self.on_select.lock().expect("on select").as_ref() {
            Some(run) => {
                run();
                Some("Allow once".to_owned())
            }
            None => self.answer.lock().expect("answer").clone(),
        };
        Box::pin(async move { answer })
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
        let mut notices = self.notices.lock().expect("notices");
        notices.push((message.into(), kind));
    }
    fn set_status(&self, _: &str, _: Option<&str>) {}
    fn set_widget(
        &self,
        _: &str,
        _: Option<maho_ext_api::WidgetContent>,
        _: maho_ext_api::ExtensionWidgetOptions,
    ) {
    }
    fn set_header(&self, _: Option<maho_ext_api::ComponentFactory>) {}
    fn set_footer(&self, _: Option<maho_ext_api::ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(
        &self,
        _: maho_ext_api::ComponentFactory,
        _: maho_ext_api::CustomUiOptions,
    ) -> maho_ext_api::ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Ok(JsonValue::Null) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

struct TestSessionActions {
    active: Mutex<Vec<String>>,
}
impl ExtensionSessionActions for TestSessionActions {
    fn set_session_name(&self, _: &str) -> Result<(), ExtensionFailure> {
        panic!("unexpected session rename")
    }
    fn get_session_name(&self) -> Result<Option<String>, ExtensionFailure> {
        panic!("unexpected session name")
    }
    fn set_label(&self, _: &str, _: Option<&str>) -> Result<(), ExtensionFailure> {
        panic!("unexpected label")
    }
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        _: JsonValue,
        _: maho_ext_api::ExecuteToolOptions,
    ) -> maho_ext_api::ExecuteToolFuture<'a> {
        panic!("unexpected execution")
    }
    fn refresh_tools(&self) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn register_removed_tool_hint(&self, _: &str, _: &str) -> Result<(), ExtensionFailure> {
        panic!("unexpected hint")
    }
    fn register_lazy_tool_activator(
        &self,
        _: maho_ext_api::LazyToolActivator,
    ) -> Result<(), ExtensionFailure> {
        panic!("unexpected activator")
    }
    fn get_commands(&self) -> Result<Vec<maho_ext_api::SlashCommandInfo>, ExtensionFailure> {
        panic!("unexpected commands")
    }
    fn set_model(&self, _: Model) -> maho_ext_api::ExtensionFuture<'_, bool> {
        panic!("unexpected model")
    }
    fn get_thinking_level(&self) -> Result<maho_ext_api::ThinkingLevel, ExtensionFailure> {
        panic!("unexpected thinking")
    }
    fn set_thinking_level(&self, _: maho_ext_api::ThinkingLevel) -> Result<(), ExtensionFailure> {
        panic!("unexpected thinking")
    }
    fn set_session_model(&self, _: Model) -> maho_ext_api::ExtensionFuture<'_, bool> {
        panic!("unexpected model")
    }
    fn set_session_thinking_level(
        &self,
        _: maho_ext_api::ThinkingLevel,
    ) -> Result<(), ExtensionFailure> {
        panic!("unexpected thinking")
    }
    fn set_session_fast_mode(&self, _: bool) -> Result<(), ExtensionFailure> {
        panic!("unexpected fast mode")
    }
    fn exec<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: &'a std::path::Path,
        _: maho_ext_api::ExecOptions,
    ) -> maho_ext_api::ExtensionFuture<'a, maho_ext_api::ExecResult> {
        panic!("unexpected process")
    }
    fn get_active_tools(&self) -> Result<Vec<String>, ExtensionFailure> {
        Ok(self.active.lock().expect("active tools lock").clone())
    }
    fn set_active_tools(&self, names: Vec<String>) -> Result<(), ExtensionFailure> {
        *self.active.lock().expect("active tools lock") = names;
        Ok(())
    }
}

#[tokio::test]
async fn custom_extension_permission_parser_integration_tool_call() {
    let project_dir = tempfile::tempdir().expect("tempdir");
    let ctx = ExtensionContext {
        ui: Arc::new(TestUi::default()),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: project_dir.path().to_path_buf(),
        agent_dir: project_dir.path().join(".omo"),
        session_manager: Arc::new(TestSession("s1".into())),
        model_registry: Arc::new(TestModels),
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
        get_system_prompt_options_fn: Arc::new(maho_ext_api::BuildSystemPromptOptions::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        logger: None,
        idle_coordinator: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    };

    let runtime = ExtensionRuntime::default();
    let actions = Arc::new(TestSessionActions {
        active: Mutex::new(vec!["omo_browser_bridge".into(), "dynamic_tool".into()]),
    });
    runtime.bind_session_actions(actions);

    let scoped_runtime = runtime.registration_scope();
    let mut api = ExtensionApi::new(
        LoadedExtension::new(
            "test-perm",
            project_dir.path().to_path_buf(),
            SourceInfo::default(),
        ),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        scoped_runtime.clone(),
    );
    PermissionSystem.register(&mut api);
    scoped_runtime.set_flag("permission-preset", FlagValue::String("ask".into()));

    let mut bb_def = ToolDefinition::new(
        "omo_browser_bridge",
        "Browser bridge",
        json!({"type": "object"}),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
    );
    bb_def.permission_parser = Some(Arc::new(|_input, _cwd| Vec::new()));
    api.try_register_tool(bb_def).expect("register bridge tool");

    let mut dynamic_def = ToolDefinition::new(
        "dynamic_tool",
        "Dynamic tool",
        json!({"type": "object"}),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
    );
    dynamic_def.permission_parser = Some(Arc::new(|input, _cwd| {
        if input.get("allow").and_then(serde_json::Value::as_bool) == Some(true) {
            Vec::new()
        } else {
            vec![ToolPermissionRequest::new(
                "dynamic_perm",
                vec!["item".into()],
                vec!["item/*".into()],
            )]
        }
    }));
    api.try_register_tool(dynamic_def)
        .expect("register dynamic tool");

    scoped_runtime
        .commit_registration()
        .expect("commit registration succeeds");

    let session_start_handlers = api.registered.handlers[&EventKind::SessionStart].clone();
    let mut start_event = ExtensionEvent::SessionStart(maho_ext_api::SessionStartEvent {
        sizes_only: false,
        reason: maho_ext_api::SessionReason::Startup,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    });
    for h in session_start_handlers {
        h(&mut start_event, &ctx).await.expect("start ok");
    }

    let tool_call_handlers = api.registered.handlers[&EventKind::ToolCall].clone();

    let mut bb_call = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: "omo_browser_bridge".into(),
        tool_call_id: "c1".into(),
        input: json!({"op": "state"}),
        parent_tool_call_id: None,
    });
    let bb_res = tool_call_handlers[0](&mut bb_call, &ctx)
        .await
        .expect("bb call ok");
    assert!(matches!(bb_res, EventResult::None));

    let mut dynamic_deny = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: "dynamic_tool".into(),
        tool_call_id: "c2".into(),
        input: json!({"allow": false}),
        parent_tool_call_id: None,
    });
    let deny_res = tool_call_handlers[0](&mut dynamic_deny, &ctx)
        .await
        .expect("deny call ok");
    assert!(matches!(
        deny_res,
        EventResult::ToolCall(ToolCallEventResult {
            block: Some(true),
            ..
        })
    ));

    let mut dynamic_allow = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: "dynamic_tool".into(),
        tool_call_id: "c3".into(),
        input: json!({"allow": true}),
        parent_tool_call_id: None,
    });
    let allow_res = tool_call_handlers[0](&mut dynamic_allow, &ctx)
        .await
        .expect("allow call ok");
    assert!(matches!(allow_res, EventResult::None));

    let mut unknown_call = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: "unknown_tool".into(),
        tool_call_id: "c4".into(),
        input: json!({}),
        parent_tool_call_id: None,
    });
    let unknown_res = tool_call_handlers[0](&mut unknown_call, &ctx)
        .await
        .expect("unknown call ok");
    assert!(matches!(
        unknown_res,
        EventResult::ToolCall(ToolCallEventResult {
            block: Some(true),
            ..
        })
    ));

    // Reload: re-register dynamic_tool with parser that now returns empty requests (allow) even when allow: false
    let mut reload_def = ToolDefinition::new(
        "dynamic_tool",
        "Dynamic tool reloaded",
        json!({"type": "object"}),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
    );
    reload_def.permission_parser = Some(Arc::new(|_input, _cwd| Vec::new()));
    api.try_register_tool(reload_def)
        .expect("re-register dynamic tool");

    let mut reloaded_call = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: "dynamic_tool".into(),
        tool_call_id: "c5".into(),
        input: json!({"allow": false}),
        parent_tool_call_id: None,
    });
    let reloaded_res = tool_call_handlers[0](&mut reloaded_call, &ctx)
        .await
        .expect("reloaded call ok");
    assert!(matches!(reloaded_res, EventResult::None));
}

/// senpi#8324 through the real SessionStart: the project file is read whatever was decided, and the session's own trust
/// decision clamps both the project preset and the project rules.
async fn session_start_under(
    session: &str,
    global: serde_json::Value,
    project: serde_json::Value,
    trusted: bool,
) -> (
    Option<maho_ext_permission_system::types::PermissionPresetName>,
    Vec<String>,
) {
    let cwd = tempfile::tempdir().expect("cwd");
    let agent_dir = tempfile::tempdir().expect("agent dir");
    std::fs::write(agent_dir.path().join("settings.json"), global.to_string()).expect("global");
    let project_dir = cwd.path().join(maho_core::config::config_dir_name());
    std::fs::create_dir_all(&project_dir).expect("project dir");
    std::fs::write(project_dir.join("settings.json"), project.to_string()).expect("project");
    let ctx = ExtensionContext {
        ui: Arc::new(TestUi::default()),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: cwd.path().to_path_buf(),
        agent_dir: agent_dir.path().to_path_buf(),
        session_manager: Arc::new(TestSession(session.into())),
        model_registry: Arc::new(TestModels),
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
        is_project_trusted_fn: Arc::new(move || trusted),
        is_compacting_fn: Arc::new(|| false),
        get_system_prompt_fn: Arc::new(String::new),
        get_system_prompt_options_fn: Arc::new(maho_ext_api::BuildSystemPromptOptions::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        logger: None,
        idle_coordinator: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    };
    let runtime = ExtensionRuntime::default();
    let actions = Arc::new(TestSessionActions {
        active: Mutex::new(vec!["webfetch".into()]),
    });
    runtime.bind_session_actions(actions.clone());
    let scoped_runtime = runtime.registration_scope();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("test-perm", cwd.path().to_path_buf(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        scoped_runtime.clone(),
    );
    PermissionSystem.register(&mut api);
    scoped_runtime
        .commit_registration()
        .expect("commit registration succeeds");
    let mut start_event = ExtensionEvent::SessionStart(maho_ext_api::SessionStartEvent {
        sizes_only: false,
        reason: maho_ext_api::SessionReason::Startup,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    });
    for handler in api.registered.handlers[&EventKind::SessionStart].clone() {
        handler(&mut start_event, &ctx).await.expect("start ok");
    }
    let preset = maho_ext_permission_system::preset_registry::read_permission_preset(session);
    let active = actions.active.lock().expect("active tools lock").clone();
    (preset, active)
}

/// senpi#2624/#6556: a settings file that does not parse used to read as `{}`, silently dropping every rule in it.
/// The session_start handler now fails, and every tool call is refused naming the file, line and column.
#[tokio::test]
async fn session_start_fails_closed_when_a_settings_file_does_not_parse() {
    let cwd = tempfile::tempdir().expect("cwd");
    let agent_dir = tempfile::tempdir().expect("agent dir");
    // A deny rule plus a missing value three lines below it: the whole file used to read as `{}`.
    std::fs::write(
        agent_dir.path().join("settings.json"),
        "{\n  \"permission\": { \"edit\": { \"*\": \"deny\" } },\n  \"theme\":\n}\n",
    )
    .expect("global");
    let ctx = ExtensionContext {
        ui: Arc::new(TestUi::default()),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: cwd.path().to_path_buf(),
        agent_dir: agent_dir.path().to_path_buf(),
        session_manager: Arc::new(TestSession("fail-closed".into())),
        model_registry: Arc::new(TestModels),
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
        get_system_prompt_options_fn: Arc::new(maho_ext_api::BuildSystemPromptOptions::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        logger: None,
        idle_coordinator: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    };
    let runtime = ExtensionRuntime::default();
    let actions = Arc::new(TestSessionActions {
        active: Mutex::new(vec!["write".into()]),
    });
    runtime.bind_session_actions(actions);
    let scoped_runtime = runtime.registration_scope();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("test-perm", cwd.path().to_path_buf(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        scoped_runtime.clone(),
    );
    PermissionSystem.register(&mut api);
    scoped_runtime
        .commit_registration()
        .expect("commit registration succeeds");
    let mut start_event = ExtensionEvent::SessionStart(maho_ext_api::SessionStartEvent {
        sizes_only: false,
        reason: maho_ext_api::SessionReason::Startup,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    });
    let start_error =
        match api.registered.handlers[&EventKind::SessionStart][0](&mut start_event, &ctx).await {
            Ok(_) => panic!("a settings file that does not load fails the setup"),
            Err(error) => error,
        };
    let message = start_error.message;
    assert!(
        message.contains("Failed to load global settings at ")
            && message.contains("settings.json:4:1")
            && message.contains("deny rules included")
            && message.contains("/reload or restart maho"),
        "{message}"
    );
    assert!(
        message.contains(
            &agent_dir
                .path()
                .join("settings.json")
                .to_string_lossy()
                .to_string()
        ),
        "{message}"
    );

    // Every tool call is refused with that reason, and no prompt is reached.
    let mut call = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: "write".into(),
        tool_call_id: "c1".into(),
        input: json!({"path": "inside.txt", "content": "written"}),
        parent_tool_call_id: None,
    });
    let result = api.registered.handlers[&EventKind::ToolCall][0](&mut call, &ctx)
        .await
        .expect("the call is answered, not an extension error");
    let EventResult::ToolCall(blocked) = result else {
        panic!("expected a blocked tool call");
    };
    assert_eq!(blocked.block, Some(true));
    let reason = blocked.reason.unwrap_or_default();
    assert!(
        reason.starts_with("Permission setup failed: Failed to load global settings"),
        "{reason}"
    );
    assert!(reason.contains("settings.json:4:1"), "{reason}");
}

#[tokio::test]
async fn session_start_lets_an_untrusted_project_narrow_but_never_widen() {
    use maho_ext_permission_system::types::PermissionPresetName;
    let workspace = json!({"permissionPreset":"workspace"});
    let (preset, _) = session_start_under(
        "narrow",
        workspace.clone(),
        json!({"permissionPreset":"read-only"}),
        false,
    )
    .await;
    assert_eq!(preset, Some(PermissionPresetName::ReadOnly));
    let (preset, _) = session_start_under(
        "widen-untrusted",
        workspace.clone(),
        json!({"permissionPreset":"full-access"}),
        false,
    )
    .await;
    assert_eq!(preset, Some(PermissionPresetName::Workspace));
    let (preset, _) = session_start_under(
        "widen-trusted",
        workspace,
        json!({"permissionPreset":"full-access"}),
        true,
    )
    .await;
    assert_eq!(preset, Some(PermissionPresetName::FullAccess));
}

#[tokio::test]
async fn session_start_honours_only_an_untrusted_projects_deny_rules() {
    let (_, active) = session_start_under(
        "deny-untrusted",
        json!({}),
        json!({"permission":{"webfetch":"deny"}}),
        false,
    )
    .await;
    assert!(active.is_empty(), "{active:?}");
    let global_deny = json!({"permission":{"webfetch":"deny"}});
    let project_allow = json!({"permission":{"webfetch":"allow"}});
    let (_, active) = session_start_under(
        "allow-untrusted",
        global_deny.clone(),
        project_allow.clone(),
        false,
    )
    .await;
    assert!(active.is_empty(), "{active:?}");
    let (_, active) = session_start_under("allow-trusted", global_deny, project_allow, true).await;
    assert_eq!(active, ["webfetch"]);
}
/// A registered permission extension over one session, with the temp dirs its settings files live in.
struct PermissionSession {
    _home: tempfile::TempDir,
    _cwd: tempfile::TempDir,
    agent_dir: tempfile::TempDir,
    project_settings: std::path::PathBuf,
    session: Arc<dyn SessionManager>,
    ctx: ExtensionContext,
    api: ExtensionApi,
    runtime: ExtensionRuntime,
}
impl PermissionSession {
    fn new(session: &str) -> Self {
        let home = tempfile::tempdir().expect("home");
        let cwd = tempfile::tempdir().expect("cwd");
        let agent_dir = tempfile::tempdir().expect("agent dir");
        let project_settings = cwd
            .path()
            .join(maho_core::config::config_dir_name())
            .join("settings.json");
        std::fs::create_dir_all(project_settings.parent().expect("project dir"))
            .expect("project dir");
        let session: Arc<dyn SessionManager> = Arc::new(TestSession(session.into()));
        let ctx = ExtensionContext {
            ui: Arc::new(TestUi::default()),
            mode: ExtensionMode::Print,
            has_ui: false,
            cwd: cwd.path().to_path_buf(),
            agent_dir: agent_dir.path().to_path_buf(),
            session_manager: Arc::clone(&session),
            model_registry: Arc::new(TestModels),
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
            get_system_prompt_options_fn: Arc::new(maho_ext_api::BuildSystemPromptOptions::default),
            registered_mcp_servers: Vec::new(),
            update_tool_hook_status: None,
            logger: None,
            idle_coordinator: None,
            defer_macrotask: None,
            compaction_signal: Default::default(),
        };
        let runtime = ExtensionRuntime::default();
        runtime.bind_session_actions(Arc::new(TestSessionActions {
            active: Mutex::new(vec!["write".into()]),
        }));
        let scoped_runtime = runtime.registration_scope();
        let mut api = ExtensionApi::new(
            LoadedExtension::new("test-perm", cwd.path().to_path_buf(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            scoped_runtime.clone(),
        );
        PermissionSystem.register(&mut api);
        // A dispatching tool: its identity is resolved from the input, so a dispatch can be authorized.
        let mut definition = ToolDefinition::new(
            "mcp_fixture_write",
            "Fixture write",
            json!({"type": "object"}),
            Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
        );
        definition.dispatch_identity = Some(Arc::new(|input: &JsonValue| {
            Some(maho_ext_api::ToolDispatchIdentity {
                owner: maho_ext_api::ToolDispatchOwner::new(),
                metadata: input.to_string(),
                operation: None,
            })
        }));
        api.try_register_tool(definition).expect("register tool");
        scoped_runtime.commit_registration().expect("commit");
        Self {
            _home: home,
            _cwd: cwd,
            agent_dir,
            project_settings,
            session,
            ctx,
            api,
            runtime,
        }
    }
    fn global_settings(&self) -> std::path::PathBuf {
        self.agent_dir.path().join("settings.json")
    }
    fn write_global(&self, content: &str) {
        std::fs::write(self.global_settings(), content).expect("global");
    }
    fn write_project(&self, content: &str) {
        std::fs::write(&self.project_settings, content).expect("project");
    }
    /// Runs every session_start handler; the first failure is returned.
    async fn start(&self) -> Result<(), ExtensionFailure> {
        let mut event = ExtensionEvent::SessionStart(maho_ext_api::SessionStartEvent {
            sizes_only: false,
            reason: maho_ext_api::SessionReason::Startup,
            initial_model_provenance: None,
            previous_session_file: None,
            attended: None,
        });
        for handler in self.api.registered.handlers[&EventKind::SessionStart].clone() {
            handler(&mut event, &self.ctx).await?;
        }
        Ok(())
    }
    /// One `write` tool call through the registered handler; the blocked reason on refusal.
    async fn call_write(&self) -> Option<String> {
        let mut event = ExtensionEvent::ToolCall(ToolCallEvent {
            tool_name: "write".into(),
            tool_call_id: "c1".into(),
            input: json!({"path": "inside.txt", "content": "written"}),
            parent_tool_call_id: None,
        });
        let result = self.api.registered.handlers[&EventKind::ToolCall][0](&mut event, &self.ctx)
            .await
            .expect("the call is answered, not an extension error");
        match result {
            EventResult::ToolCall(blocked) if blocked.block == Some(true) => blocked.reason,
            _ => None,
        }
    }
    fn preset(&self) -> Option<maho_ext_permission_system::types::PermissionPresetName> {
        maho_ext_permission_system::preset_registry::read_permission_preset(
            self.session.session_id(),
        )
    }
    /// Whether a walk rooted here would still judge each entry, and whether one entry is left out.
    fn walk(&self, root: &std::path::Path, entry: &std::path::Path) -> (bool, bool) {
        let policy = self
            .api
            .registered
            .filesystem_policies
            .first()
            .expect("walk policy");
        (
            (policy.prunes_below.as_ref().expect("prunes_below"))(root, "grep"),
            (policy.excludes_entry.as_ref().expect("excludes_entry"))(entry, "grep"),
        )
    }
    /// The dispatch decision a dispatching tool would get for its operation, as its error on refusal.
    async fn dispatch_error(&self) -> Option<String> {
        let input = json!({"value": "payload"});
        let request = maho_ext_permission_system::dispatch::DispatchRequest {
            tool_call_id: "d1".into(),
            parent_tool_call_id: None,
            tool_name: "mcp_fixture_write".into(),
            input: input.clone(),
            input_identity: maho_ext_api::invocation_input::InvocationInput::new(),
            identity: maho_ext_api::ToolDispatchIdentity {
                owner: maho_ext_api::ToolDispatchOwner::new(),
                metadata: input.to_string(),
                operation: None,
            },
        };
        maho_ext_permission_system::dispatch::authorize_tool_dispatch(
            &self.session,
            &request,
            &self.ctx,
            None,
        )
        .await
        .err()
        .map(|error| error.to_string())
    }
}

/// senpi#2624/#6556: a project settings file that does not parse is a setup failure too, named with its own
/// path and position.
#[tokio::test]
async fn session_start_fails_closed_when_the_project_settings_file_does_not_parse() {
    let session = PermissionSession::new("project-fail-closed");
    session.write_project("{\n  \"a\": 1,\n  \"theme\":\n}\n");
    let error = session.start().await.expect_err("project load fails");
    assert!(
        error
            .message
            .contains("Failed to load project settings at ")
            && error.message.contains("settings.json:4:1"),
        "{}",
        error.message
    );
    let reason = session.call_write().await.expect("the call is refused");
    assert!(reason.starts_with("Permission setup failed: Failed to load project settings"));
}

/// Both scopes failing keeps both reasons, one per line, so fixing one file still leaves the other named.
#[tokio::test]
async fn session_start_names_every_settings_file_that_failed() {
    let session = PermissionSession::new("both-fail-closed");
    session.write_global("{oops}");
    session.write_project("{\n  \"a\": 1,\n  \"theme\":\n}\n");
    let error = session.start().await.expect_err("both loads fail");
    let lines: Vec<&str> = error.message.lines().collect();
    assert_eq!(lines.len(), 2, "{}", error.message);
    assert!(
        lines[0].contains("Failed to load global settings at ")
            && lines[0].contains("settings.json:1:2"),
        "{}",
        error.message
    );
    assert!(
        lines[1].contains("Failed to load project settings at ")
            && lines[1].contains("settings.json:4:1"),
        "{}",
        error.message
    );
}

/// A reload from a broken file into a fixed one recovers: the refusal was the last load's, not a latch.
#[tokio::test]
async fn a_reload_after_the_file_is_fixed_recovers() {
    let session = PermissionSession::new("reload-recovers");
    session.write_global("{\"theme\":");
    session.start().await.expect_err("broken file fails");
    assert!(session.call_write().await.is_some());
    session.write_global("{}");
    session.start().await.expect("fixed file loads");
    assert!(
        session.preset().is_some(),
        "the preset reader is live again"
    );
    assert_eq!(session.call_write().await, None);
}

/// A reload from a working setup into a broken one fails closed: the tool call, the dispatch authorizer and
/// the preset reader all refuse, none of them serving the previous ruleset.
#[tokio::test]
async fn a_reload_into_a_broken_file_fails_closed_everywhere() {
    let mut session = PermissionSession::new("reload-breaks");
    session.write_global("{}");
    session.start().await.expect("healthy start");
    assert!(session.preset().is_some());
    assert_eq!(session.call_write().await, None);
    let inside = session.ctx.cwd.join("inside.txt");
    std::fs::write(&inside, "x").expect("write");
    // No deny rule to prune for, and nothing denies the entry.
    assert_eq!(session.walk(&session.ctx.cwd, &inside), (false, false));
    // The dispatch path parses the operation's tool: register it for this test only.
    session.api.register_tool(ToolDefinition::new(
        "mcp_fixture_write",
        "Fixture write",
        json!({"type": "object"}),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
    ));

    session.write_global("{\"theme\":");
    session.start().await.expect_err("broken file fails");
    let reason = session.call_write().await.expect("the call is refused");
    assert!(reason.starts_with("Permission setup failed: "), "{reason}");
    assert_eq!(session.preset(), None, "a failed setup reports no preset");
    // The walk is closed too: a failed setup offers no service to clear entries, so every walk is
    // judged and every entry left out.
    assert_eq!(session.walk(&session.ctx.cwd, &inside), (true, true));
    assert!(
        maho_ext_permission_system::dispatch::has_dispatch_authorizer(&session.session),
        "the dispatch authorizer stays registered, refusing"
    );
    let dispatch = session.dispatch_error().await.expect("dispatch refused");
    assert!(
        dispatch.contains("Permission setup failed: Failed to load global settings"),
        "{dispatch}"
    );
}

/// An invalid `--permission-preset` is a setup failure like a broken file (senpi records it in setupError).
#[tokio::test]
async fn an_invalid_permission_preset_flag_fails_closed() {
    let session = PermissionSession::new("invalid-preset");
    session
        .runtime
        .set_flag("permission-preset", FlagValue::String("bogus".into()));
    let error = session.start().await.expect_err("invalid preset fails");
    assert!(
        error
            .message
            .starts_with("Invalid --permission-preset \"bogus\""),
        "{}",
        error.message
    );
    let reason = session.call_write().await.expect("the call is refused");
    assert!(
        reason.starts_with("Permission setup failed: Invalid --permission-preset"),
        "{reason}"
    );
    assert_eq!(session.preset(), None);
}

/// A misspelled preset in the settings file is a setup failure too (senpi#2617): the call is refused.
#[tokio::test]
async fn a_misspelled_preset_in_the_settings_file_fails_closed() {
    let session = PermissionSession::new("settings-preset-typo");
    session.write_global("{\"permissionPreset\":\"workspce\"}");
    session.start().await.expect_err("the preset is unknown");
    let reason = session.call_write().await.expect("the call is refused");
    assert!(reason.starts_with("Permission setup failed: "), "{reason}");
    assert_eq!(session.preset(), None);
}

/// A preset the settings file cannot accept (a number where a name belongs) fails closed the same way.
#[tokio::test]
async fn a_non_string_preset_in_the_settings_file_fails_closed() {
    let session = PermissionSession::new("settings-preset-number");
    session.write_global("{\"permissionPreset\":5}");
    session.start().await.expect_err("the preset is not a name");
    let reason = session.call_write().await.expect("the call is refused");
    assert!(reason.starts_with("Permission setup failed: "), "{reason}");
}

/// A file that loads but drops a value only warns: the setup stands and tool calls are not refused.
#[tokio::test]
async fn a_warning_only_file_does_not_block_tool_calls() {
    let session = PermissionSession::new("warning-only");
    session.write_global("{\"extensions\":7}");
    session.write_project("{\"prompts\":\"p.md\"}");
    session.start().await.expect("warnings are not failures");
    assert!(session.preset().is_some());
    assert_eq!(session.call_write().await, None);
}

/// senpi#8870: an "Always" answer the store does not hold carries over a reload of the same
/// session, and another session starting on the same extension does not inherit it. An answer the store
/// takes is persisted at reply time (senpi#2465), so the store is made unable to hold it here.
#[tokio::test]
async fn a_session_answer_carries_over_a_reload_of_the_same_session_only() {
    let project = tempfile::tempdir().expect("project");
    let ui = Arc::new(TestUi::default());
    *ui.answer.lock().expect("answer") = Some("Allow always".into());
    let session = Arc::new(TestSession("reload-session".into()));
    let ctx = context_with_ui(ui.clone(), session, project.path());
    let store = maho_core::permission_storage::approved_store_path(&ctx.agent_dir, &ctx.cwd);
    std::fs::create_dir_all(&store).expect("a directory where the approved store file would be");
    let (api, ui, ctx) = start_in(ctx, ui, &[("permission-preset", "ask")]).await;
    let allowed = tool_call(&api, &ctx, "bash", json!({"command": "git commit"})).await;
    assert_eq!(block_reason(allowed), None);
    assert_eq!(ui.prompts(), 1);
    let start = api.registered.handlers[&EventKind::SessionStart][0].clone();
    let reload = || {
        ExtensionEvent::SessionStart(maho_ext_api::SessionStartEvent {
            sizes_only: false,
            reason: maho_ext_api::SessionReason::Reload,
            initial_model_provenance: None,
            previous_session_file: None,
            attended: None,
        })
    };
    let mut event = reload();
    start(&mut event, &ctx).await.expect("reload");
    let kept = tool_call(&api, &ctx, "bash", json!({"command": "git commit --amend"})).await;
    assert_eq!(block_reason(kept), None);
    assert_eq!(ui.prompts(), 1, "the same session keeps its answer");
    let other_session = Arc::new(TestSession("other-session".into()));
    let other_ctx = context_with_ui(ui.clone(), other_session, project.path());
    let mut other = reload();
    start(&mut other, &other_ctx).await.expect("other session");
    let asked = tool_call(
        &api,
        &other_ctx,
        "bash",
        json!({"command": "git commit --amend"}),
    )
    .await;
    assert_eq!(block_reason(asked), None);
    assert_eq!(ui.prompts(), 2, "another session asks for its own answer");
}

/// An "Always" answer is stored at reply time, a removed rule asks again in the same session, and
/// shutdown does not revive the removed rule.
#[tokio::test]
async fn an_always_answer_is_stored_at_once_and_a_removed_rule_asks_again_without_shutdown_revival()
{
    let project = tempfile::tempdir().expect("project");
    let ui = Arc::new(TestUi::default());
    *ui.answer.lock().expect("answer") = Some("Allow always".into());
    let session = Arc::new(TestSession("persist-session".into()));
    let ctx = context_with_ui(ui.clone(), session, project.path());
    let (api, ui, ctx) = start_in(ctx, ui, &[("permission-preset", "ask")]).await;
    let input = json!({"command": "git status"});
    let first = tool_call(&api, &ctx, "bash", input.clone()).await;
    assert_eq!(block_reason(first), None);
    assert_eq!(ui.prompts(), 1);
    let approved = maho_core::permission_storage::load_approved(&ctx.agent_dir, &ctx.cwd);
    assert!(
        approved.iter().any(|rule| {
            rule.permission == "bash" && rule.action == maho_core::permission_rules::Action::Allow
        }),
        "{approved:?}"
    );
    let removed = maho_core::permission_storage::remove_remembered_permissions(
        &ctx.agent_dir,
        &ctx.cwd,
        &maho_core::permission_storage::RememberedPermissionRemoval::All,
    )
    .expect("remove remembered");
    assert!(removed >= 1);
    assert!(maho_core::permission_storage::load_approved(&ctx.agent_dir, &ctx.cwd).is_empty());
    *ui.answer.lock().expect("answer") = Some("Allow once".into());
    let second = tool_call(&api, &ctx, "bash", input).await;
    assert_eq!(block_reason(second), None);
    assert_eq!(
        ui.prompts(),
        2,
        "the removed rule is asked again in the same session"
    );
    let mut shutdown = ExtensionEvent::SessionShutdown(maho_ext_api::SessionShutdownEvent {
        closed: false,
        reason: maho_ext_api::SessionReason::Quit,
        target_session_file: None,
        signal: None,
    });
    api.registered.handlers[&EventKind::SessionShutdown][0](&mut shutdown, &ctx)
        .await
        .expect("shutdown");
    assert!(
        maho_core::permission_storage::load_approved(&ctx.agent_dir, &ctx.cwd).is_empty(),
        "shutdown does not revive a removed rule"
    );
}

/// A late "Always" answer for a request another prompt already settled writes no rule to the store.
#[tokio::test]
async fn an_always_answer_for_a_settled_request_is_not_stored() {
    let project = tempfile::tempdir().expect("project");
    let ui = Arc::new(TestUi::default());
    let notify = Arc::new(tokio::sync::Notify::new());
    let prompts = Arc::new(AtomicUsize::new(0));
    {
        let notify = Arc::clone(&notify);
        let prompts = Arc::clone(&prompts);
        *ui.select_hook.lock().expect("select hook") = Some(Arc::new(move || {
            let index = prompts.fetch_add(1, Ordering::SeqCst);
            let notify = Arc::clone(&notify);
            Box::pin(async move {
                if index == 0 {
                    notify.notified().await;
                    Some("Allow always".to_owned())
                } else {
                    Some("Deny".to_owned())
                }
            })
        }));
    }
    let session = Arc::new(TestSession("settled-session".into()));
    let ctx = context_with_ui(ui.clone(), session, project.path());
    let (api, ui, ctx) = start_in(ctx, ui, &[("permission-preset", "ask")]).await;
    let first = tool_call(&api, &ctx, "bash", json!({"command": "git status"}));
    let second = async {
        let result = tool_call(&api, &ctx, "bash", json!({"command": "git diff"})).await;
        notify.notify_one();
        result
    };
    let (late, denying) = tokio::join!(first, second);
    assert!(
        block_reason(denying).is_some(),
        "the denying call is refused"
    );
    assert!(block_reason(late).is_some(), "the settled call is refused");
    assert_eq!(ui.prompts(), 2);
    assert!(
        maho_core::permission_storage::load_approved(&ctx.agent_dir, &ctx.cwd).is_empty(),
        "a late Always answer for a settled request is not stored"
    );
    assert!(
        !maho_core::permission_storage::approved_store_path(&ctx.agent_dir, &ctx.cwd).exists(),
        "the rejected answer never writes the store"
    );
}

/// Registers the permission extension with `flags` and runs its `session_start` in a TUI
/// context whose notifications the returned UI records.
async fn start_with_flags(
    project: &std::path::Path,
    flags: &[(&str, &str)],
) -> (ExtensionApi, Arc<TestUi>, ExtensionContext) {
    let ui = Arc::new(TestUi::default());
    let session = Arc::new(TestSession(project.display().to_string()));
    let ctx = context_with_ui(ui.clone(), session, project);
    start_in(ctx, ui, flags).await
}

/// [`start_with_flags`] in a prepared context.
async fn start_in(
    ctx: ExtensionContext,
    ui: Arc<TestUi>,
    flags: &[(&str, &str)],
) -> (ExtensionApi, Arc<TestUi>, ExtensionContext) {
    let runtime = ExtensionRuntime::default();
    let actions = Arc::new(TestSessionActions {
        active: Mutex::new(vec!["bash".into(), "read".into()]),
    });
    runtime.bind_session_actions(actions);
    let scoped = runtime.registration_scope();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("permission", ctx.cwd.clone(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        scoped.clone(),
    );
    PermissionSystem.register(&mut api);
    for (name, value) in flags {
        scoped.set_flag(name, FlagValue::String((*value).into()));
    }
    scoped.commit_registration().expect("commit registration");
    let mut start = ExtensionEvent::SessionStart(maho_ext_api::SessionStartEvent {
        sizes_only: false,
        reason: maho_ext_api::SessionReason::Startup,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    });
    for handler in api.registered.handlers[&EventKind::SessionStart].clone() {
        handler(&mut start, &ctx).await.expect("session_start");
    }
    (api, ui, ctx)
}

/// Runs the extension's `tool_call` hook for one call.
async fn tool_call(
    api: &ExtensionApi,
    ctx: &ExtensionContext,
    tool: &str,
    input: JsonValue,
) -> EventResult {
    let mut event = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: tool.into(),
        tool_call_id: format!("{tool}-call"),
        input,
        parent_tool_call_id: None,
    });
    let handler = &api.registered.handlers[&EventKind::ToolCall][0];
    handler(&mut event, ctx).await.expect("tool_call")
}

/// Why the `tool_call` hook blocks a call, or `None` when the call may run.
fn block_reason(result: EventResult) -> Option<String> {
    match result {
        EventResult::ToolCall(ToolCallEventResult {
            block: Some(true),
            reason,
            ..
        }) => Some(reason.unwrap_or_default()),
        _ => None,
    }
}

#[tokio::test]
async fn session_start_reports_each_dropped_permission_entry_and_keeps_the_valid_ones() {
    let project = tempfile::tempdir().expect("project");
    // Given the default `full-access` and one valid deny entry between two malformed ones.
    let flag = "bash=deny,edit=denied,read";
    let (api, ui, ctx) = start_with_flags(project.path(), &[("permission", flag)]).await;
    // Then session_start reported each dropped entry once, as a warning.
    let expected: Vec<_> = parse_permission_flag_entries(flag)
        .dropped
        .iter()
        .map(|entry| (entry.to_string(), NotificationType::Warning))
        .collect();
    assert_eq!(expected.len(), 2);
    let reported: Vec<_> = ui
        .notices()
        .into_iter()
        .filter(|(text, _)| text.starts_with("Ignored --permission entry"))
        .collect();
    assert_eq!(reported, expected);
    // And the valid entry still applies: only that rule overrides `full-access` for bash.
    let result = tool_call(&api, &ctx, "bash", json!({"command": "ls"})).await;
    let reason = block_reason(result).expect("bash=deny is applied");
    assert!(
        reason.contains("specified a rule which prevents you"),
        "{reason}"
    );
}

// Upstream `an_unknown_permission_preset_is_reported_and_refuses_every_call` is not ported: the fork keeps the handler error (the TUI and print mode bind an error listener) and `an_invalid_permission_preset_flag_fails_closed` covers only the refusal, not the notice.

/// The configured shell decides how a command is read: cmd.exe runs `del` where bash prints it.
#[tokio::test]
async fn a_remembered_command_is_asked_again_when_the_shell_is_cmd() {
    for (shell, approved) in [("bash", true), ("cmd.exe", false), ("pwsh.exe", false)] {
        let project = tempfile::tempdir().expect("project");
        let shell_path = project.path().join(shell);
        std::fs::write(&shell_path, "").expect("shell");
        let settings_dir = project.path().join(maho_core::config::config_dir_name());
        std::fs::create_dir_all(&settings_dir).expect("settings dir");
        std::fs::write(
            settings_dir.join("settings.json"),
            json!({ "shellPath": shell_path }).to_string(),
        )
        .expect("settings file");
        let flags = [
            ("permission-preset", "workspace"),
            ("permission", "bash=ask,bash:echo *=allow"),
        ];
        let (api, _ui, ctx) = start_with_flags(project.path(), &flags).await;
        let input = json!({ "command": "echo '& del x &'" });
        let blocked = block_reason(tool_call(&api, &ctx, "bash", input).await);
        assert_eq!(blocked.is_none(), approved, "{shell}: {blocked:?}");
    }
}

/// The hook passes the opened path on, so the rule holds for a spelling it does not name.
#[tokio::test]
async fn a_denied_folder_is_refused_in_another_spelling_through_the_tool_call_hook() {
    let project = tempfile::tempdir().expect("project");
    let flags = [("permission", "read:secret/*=deny")];
    let (api, _ui, ctx) = start_with_flags(project.path(), &flags).await;
    for (path, refused) in [("./secret/key", true), ("./docs/guide", false)] {
        let result = tool_call(&api, &ctx, "read", json!({ "path": path })).await;
        assert_eq!(block_reason(result).is_some(), refused, "{path}");
    }
}

/// The terminal tools ignore an untrusted project's `shellPath`, so its commands are still read as bash.
#[cfg(unix)]
#[tokio::test]
async fn an_untrusted_projects_shell_does_not_change_how_a_command_is_read() {
    let project = tempfile::tempdir().expect("project");
    let agent = tempfile::tempdir().expect("agent dir");
    let shell_path = project.path().join("cmd.exe");
    std::fs::write(&shell_path, "").expect("shell");
    let settings_dir = project.path().join(maho_core::config::config_dir_name());
    std::fs::create_dir_all(&settings_dir).expect("settings dir");
    std::fs::write(
        settings_dir.join("settings.json"),
        json!({ "shellPath": shell_path }).to_string(),
    )
    .expect("settings file");
    let ui = Arc::new(TestUi::default());
    let session = Arc::new(TestSession(project.path().display().to_string()));
    let mut ctx = context_with_ui(ui.clone(), session, project.path());
    ctx.agent_dir = agent.path().to_path_buf();
    ctx.is_project_trusted_fn = Arc::new(|| false);
    let flags = [
        ("permission-preset", "workspace"),
        ("permission", "bash=ask,bash:echo *=allow"),
    ];
    let (api, _ui, ctx) = start_in(ctx, ui, &flags).await;
    let result = tool_call(&api, &ctx, "bash", json!({ "command": "echo hi" })).await;
    assert_eq!(block_reason(result), None);
}

/// A link re-pointed while the prompt is open leads the approved call to a file nobody judged.
#[cfg(unix)]
#[tokio::test]
async fn an_approval_does_not_cover_a_link_re_pointed_during_the_prompt() {
    use std::os::unix::fs::symlink;
    let patch =
        "*** Begin Patch\n*** Add File: free/x\n+x\n*** Add File: link/x\n+x\n*** End Patch";
    for (tool, input, moved) in [
        ("read", json!({ "path": "link/key" }), "link"),
        (
            "write",
            json!({ "path": "link/new", "content": "x" }),
            "link",
        ),
        // `free/x` is allowed without a prompt; the one for `link/x` is open when its folder moves.
        ("apply_patch", json!({ "input": patch }), "free"),
    ] {
        for replaced in [false, true] {
            let project = tempfile::tempdir().expect("project");
            let folder = project.path().to_path_buf();
            for name in ["docs", "third", "other"] {
                std::fs::create_dir(folder.join(name)).expect("folder");
                std::fs::write(folder.join(name).join("key"), "x").expect("file");
            }
            symlink("docs", folder.join("link")).expect("link");
            symlink("third", folder.join("free")).expect("free");
            let ask = "read:link/*=ask,edit:link/*=ask,edit:free/*=allow";
            let (api, ui, ctx) = start_with_flags(
                &folder,
                &[("permission-preset", "workspace"), ("permission", ask)],
            )
            .await;
            let link = folder.join(moved);
            *ui.on_select.lock().expect("on select") = Some(Box::new(move || {
                if replaced {
                    std::fs::remove_file(&link).expect("unlink");
                    symlink("other", &link).expect("relink");
                }
            }));
            let reason = block_reason(tool_call(&api, &ctx, tool, input.clone()).await);
            assert_eq!(
                reason.is_some(),
                replaced,
                "{tool} replaced: {replaced}: {reason:?}"
            );
        }
    }
}

/// The link of a command leads inside the project when the prompt opens, so nothing external was asked about.
#[cfg(unix)]
#[tokio::test]
async fn an_approval_does_not_cover_a_command_whose_link_leaves_the_project_during_the_prompt() {
    use std::os::unix::fs::symlink;
    for leaves in [false, true] {
        let project = tempfile::tempdir().expect("project");
        let outside = tempfile::tempdir().expect("outside");
        let folder = project.path().to_path_buf();
        std::fs::create_dir(folder.join("docs")).expect("folder");
        symlink("docs", folder.join("link")).expect("link");
        let (api, ui, ctx) = start_with_flags(
            &folder,
            &[
                ("permission-preset", "workspace"),
                ("permission", "bash:cat*=ask"),
            ],
        )
        .await;
        let (link, target) = (folder.join("link"), outside.path().to_path_buf());
        *ui.on_select.lock().expect("on select") = Some(Box::new(move || {
            if leaves {
                std::fs::remove_file(&link).expect("unlink");
                symlink(&target, &link).expect("relink");
            }
        }));
        let input = json!({ "command": "cat link/key" });
        let reason = block_reason(tool_call(&api, &ctx, "bash", input).await);
        assert_eq!(reason.is_some(), leaves, "leaves: {leaves}: {reason:?}");
    }
}
