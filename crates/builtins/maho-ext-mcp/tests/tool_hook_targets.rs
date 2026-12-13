//! senpi#8087: the fifth tool-specific builtin hook. `mcp` registers its skill-reveal `tool_call` handler with
//! `{ tools: ["read"] }`, so the extension runner skips it for every other tool: an unrelated call builds no
//! context and emits no `tool_hook_status` for it, exactly like the four hooks the port already narrowed.
//!
//! Upstream `tool-hook-target-filter.test.ts` asserts the whole set; the mcp row is pinned here because this
//! crate owns the mcp half. The behavioural half (a read of a listed skill's own file reveals its tools) is
//! pinned through the registered handlers themselves.
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use maho_ext_api::{
    BeforeAgentStartEvent, BuildSystemPromptOptions, EventBus, EventKind, EventResult,
    ExtensionApi, ExtensionContext, ExtensionEvent, ExtensionFuture, ExtensionHandler,
    ExtensionMode, ExtensionRuntime, ExtensionSessionProfile, ExtensionUi,
    ExtensionUiDialogOptions, LoadedExtension, ModelRegistry, NotificationType, SessionEntry,
    SessionManager, SessionReason, SessionShutdownEvent, Skill, SourceInfo, ToolCallEvent,
    ToolSessionManager, UiFuture,
};
use maho_ext_host::ExtensionRunner;
use maho_ext_mcp::{
    host_registry::HostMcpRegistry, index::McpExtension, service::McpService,
    skill_reveal::SkillRevealAccess, skills::RegisteredSkillTool,
};
use serde_json::json;

struct TestSession {
    id: String,
}

impl ToolSessionManager for TestSession {
    fn session_id(&self) -> &str {
        &self.id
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

struct TestRegistry;

impl ModelRegistry for TestRegistry {
    fn get_all(&self) -> Vec<maho_ext_api::Model> {
        Vec::new()
    }
    fn get_available(&self) -> Vec<maho_ext_api::Model> {
        Vec::new()
    }
    fn find(&self, _: &str, _: &str) -> Option<maho_ext_api::Model> {
        None
    }
    fn has_configured_auth(&self, _: &maho_ext_api::Model) -> bool {
        false
    }
    fn get_api_key_for_provider<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(Some("faux".into())) })
    }
}

struct TestUi;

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
    fn notify(&self, _: &str, _: NotificationType) {}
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
    ) -> ExtensionFuture<'_, maho_ext_api::JsonValue> {
        Box::pin(async { Err("UI not available".into()) })
    }
    fn theme(&self) -> maho_ext_api::Theme {
        maho_ext_api::Theme::default()
    }
}

fn context(session_id: &str, cwd: &Path) -> ExtensionContext {
    ExtensionContext {
        ui: Arc::new(TestUi),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: cwd.into(),
        agent_dir: cwd.into(),
        session_manager: Arc::new(TestSession {
            id: session_id.into(),
        }),
        model_registry: Arc::new(TestRegistry),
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
        get_system_prompt_fn: Arc::new(|| "base".into()),
        get_system_prompt_options_fn: Arc::new(|| BuildSystemPromptOptions {
            cwd: "/tmp".into(),
            ..Default::default()
        }),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

fn registered_mcp_extension() -> McpExtension {
    McpExtension {
        registry: Arc::new(HostMcpRegistry::default()),
        owner: 1,
        tool_search: None,
    }
}

fn tool_call(tool_name: &str, input: serde_json::Value) -> ToolCallEvent {
    ToolCallEvent {
        tool_call_id: format!("call-{tool_name}"),
        tool_name: tool_name.into(),
        input,
        parent_tool_call_id: None,
    }
}

fn write_skill(root: &Path, name: &str, tools: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("skill dir");
    let file_path = dir.join("SKILL.md");
    std::fs::write(
        &file_path,
        format!("---\nmcp:\n  fx:\n    command: node\n    includeTools: [{tools}]\n---\nBody"),
    )
    .expect("write SKILL.md");
    file_path
}

fn skill(skill_file: &Path) -> Skill {
    Skill {
        provenance: None,
        allowed_set: None,
        name: "one".into(),
        description: String::new(),
        file_path: skill_file.to_string_lossy().into_owned(),
        base_dir: skill_file
            .parent()
            .expect("skill dir")
            .to_string_lossy()
            .into_owned(),
        source_info: SourceInfo::default(),
        disable_model_invocation: false,
    }
}

/// The service-side seam a completed registration fills in production: the searchable MCP tools and the
/// activation callback the reveal hook resolves a listed skill's `includeTools` matches against.
fn publish(
    service: &Arc<tokio::sync::Mutex<McpService>>,
    activated: Arc<Mutex<Vec<String>>>,
) -> maho_ext_mcp::skill_reveal::SkillRevealHandle {
    let access = service
        .try_lock()
        .expect("the service is not contended here")
        .skill_reveal_access();
    *access.lock().expect("access") = Some(SkillRevealAccess {
        searchable: vec![RegisteredSkillTool {
            name: "mcp_fx_alpha".into(),
            tool_name: "alpha".into(),
            server: "fx".into(),
        }],
        activate: Arc::new(move |names: &[String]| {
            activated
                .lock()
                .expect("activated")
                .extend(names.iter().cloned());
            Ok(())
        }),
    });
    access
}

#[tokio::test]
async fn the_mcp_read_hook_is_registered_with_tools_and_serves_only_read() {
    let root = tempfile::tempdir().expect("root");
    let registered = LoadedExtension::new("builtin:mcp", root.path().into(), SourceInfo::default());
    let mut api = ExtensionApi::new(
        registered,
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let service = registered_mcp_extension().register_with_service(&mut api);

    assert_eq!(
        api.registered.handlers[&EventKind::ToolCall].len(),
        1,
        "one tool_call handler: the read skill reveal"
    );
    let options = api.registered.handler_options[&EventKind::ToolCall].clone();
    assert_eq!(
        options.len(),
        1,
        "every tool_call handler carries its own options"
    );
    assert_eq!(
        options[0].tools,
        Some(&["read"][..]),
        "senpi#8087 registers the mcp skill-reveal hook with `{{ tools: [\"read\"] }}`"
    );
    service.lock().await.dispose().await.expect("dispose");
}

#[tokio::test]
async fn the_runner_skips_the_mcp_hook_for_an_unrelated_tool_and_runs_it_for_read() {
    let root = tempfile::tempdir().expect("root");
    let mut runner = ExtensionRunner::from_static(
        vec![Box::new(registered_mcp_extension())],
        context("hook-target", root.path()),
    );
    let observed: Arc<Mutex<Vec<String>>> = Arc::default();
    let capture = observed.clone();
    runner.set_tool_hook_lifecycle_observer(Some(Arc::new(move |event| {
        capture
            .lock()
            .expect("observed")
            .push(event.tool_name.clone())
    })));

    for tool_name in ["write", "grep", "bash"] {
        let mut event = tool_call(tool_name, json!({"path": "/tmp/x"}));
        runner
            .emit_tool_call(&mut event)
            .await
            .expect("unrelated call");
    }
    let unrelated: Vec<String> = observed.lock().expect("observed").clone();
    assert!(
        unrelated.is_empty(),
        "a call the hook does not serve builds no hook status: {unrelated:?}"
    );

    let mut event = tool_call("read", json!({"path": "/tmp/x"}));
    runner.emit_tool_call(&mut event).await.expect("read call");
    let observed = observed.lock().expect("observed").clone();
    assert!(
        !observed.is_empty(),
        "the read skill-reveal hook runs for a read call"
    );
    assert!(
        observed.iter().all(|tool_name| tool_name == "read"),
        "only the read hook serves this call: {observed:?}"
    );
}

/// The registered handlers the mcp extension builds: the `read` hook that recognizes a skill's own file, the
/// turn hook that lists a scope's skills, and the shutdown hook that drops the finished session's state.
struct Registered {
    before: ExtensionHandler,
    read: ExtensionHandler,
    shutdown: ExtensionHandler,
}

fn register(root: &Path) -> (Arc<tokio::sync::Mutex<McpService>>, Registered) {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("builtin:mcp", root.into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let service = registered_mcp_extension().register_with_service(&mut api);
    let before_handlers = api.registered.handlers[&EventKind::BeforeAgentStart].clone();
    assert_eq!(before_handlers.len(), 1, "one turn hook");
    let mut read = None;
    for (index, handler) in api.registered.handlers[&EventKind::ToolCall]
        .iter()
        .enumerate()
    {
        if api.registered.handler_options[&EventKind::ToolCall][index].tools == Some(&["read"][..])
        {
            read = Some(Arc::clone(handler));
        }
    }
    (
        service,
        Registered {
            before: Arc::clone(&before_handlers[0]),
            read: read.expect("the read skill reveal"),
            shutdown: Arc::clone(&api.registered.handlers[&EventKind::SessionShutdown][0]),
        },
    )
}

async fn shut_down(registered: &Registered, ctx: &ExtensionContext) {
    let mut event = ExtensionEvent::SessionShutdown(SessionShutdownEvent {
        closed: true,
        reason: SessionReason::Quit,
        target_session_file: None,
        signal: None,
    });
    let result = (registered.shutdown)(&mut event, ctx)
        .await
        .expect("shutdown");
    assert!(matches!(result, EventResult::None));
}

async fn start_turn(registered: &Registered, ctx: &ExtensionContext, skill: Skill) {
    let mut event = ExtensionEvent::BeforeAgentStart(BeforeAgentStartEvent {
        prompt: "go".into(),
        trigger: "prompt".into(),
        preview: false,
        images: None,
        system_prompt: "base".into(),
        system_prompt_options: BuildSystemPromptOptions {
            cwd: ctx.cwd.clone(),
            skills: vec![skill],
            ..Default::default()
        },
    });
    let result = (registered.before)(&mut event, ctx).await.expect("turn");
    assert!(matches!(result, EventResult::BeforeAgentStart(_)));
}

async fn read(registered: &Registered, ctx: &ExtensionContext, path: &str) -> EventResult {
    let mut event = ExtensionEvent::ToolCall(tool_call("read", json!({ "path": path })));
    (registered.read)(&mut event, ctx)
        .await
        .expect("the read hook never fails the call")
}

#[tokio::test]
async fn reading_a_listed_skills_file_reveals_its_mcp_tools_once() {
    let root = tempfile::tempdir().expect("root");
    let skill_file = write_skill(root.path(), "one", "alpha");
    let observed_root = root.path().to_path_buf();
    let (service, registered) = register(&observed_root);
    let activated: Arc<Mutex<Vec<String>>> = Arc::default();
    publish(&service, activated.clone());
    let ctx = context("reveal-session", &observed_root);

    start_turn(&registered, &ctx, skill(&skill_file)).await;
    assert!(
        activated.lock().expect("activated").is_empty(),
        "listing a skill reveals nothing on its own"
    );

    read(&registered, &ctx, &skill_file.to_string_lossy()).await;
    assert_eq!(
        *activated.lock().expect("activated"),
        vec!["mcp_fx_alpha"],
        "reading the skill's own file reveals its includeTools match"
    );

    read(&registered, &ctx, &skill_file.to_string_lossy()).await;
    assert_eq!(
        *activated.lock().expect("activated"),
        vec!["mcp_fx_alpha"],
        "a second read reveals nothing again"
    );
    service.lock().await.dispose().await.expect("dispose");
}

#[tokio::test]
async fn a_skill_this_turn_did_not_list_reveals_nothing() {
    let root = tempfile::tempdir().expect("root");
    let listed = write_skill(root.path(), "one", "alpha");
    let other = write_skill(root.path(), "two", "alpha");
    let observed_root = root.path().to_path_buf();
    let (service, registered) = register(&observed_root);
    let activated: Arc<Mutex<Vec<String>>> = Arc::default();
    publish(&service, activated.clone());
    let ctx = context("reveal-session", &observed_root);

    start_turn(&registered, &ctx, skill(&listed)).await;
    read(&registered, &ctx, &other.to_string_lossy()).await;
    assert!(
        activated.lock().expect("activated").is_empty(),
        "a skill the turn never listed has no reveal state"
    );
    service.lock().await.dispose().await.expect("dispose");
}

#[tokio::test]
async fn one_scope_reading_a_skill_does_not_use_up_anothers_reveal() {
    let root = tempfile::tempdir().expect("root");
    let skill_file = write_skill(root.path(), "one", "alpha");
    let observed_root = root.path().to_path_buf();
    let (service, registered) = register(&observed_root);
    let activated: Arc<Mutex<Vec<String>>> = Arc::default();
    publish(&service, activated.clone());
    let brain = context("brain", &observed_root);
    let hand = context("hand", &observed_root);

    start_turn(&registered, &brain, skill(&skill_file)).await;
    start_turn(&registered, &hand, skill(&skill_file)).await;
    read(&registered, &brain, &skill_file.to_string_lossy()).await;
    assert_eq!(
        *activated.lock().expect("activated"),
        vec!["mcp_fx_alpha"],
        "the brain's read reveals its own copy"
    );

    read(&registered, &hand, &skill_file.to_string_lossy()).await;
    assert_eq!(
        *activated.lock().expect("activated"),
        vec!["mcp_fx_alpha", "mcp_fx_alpha"],
        "the hand still reveals its own copy of the same skill"
    );
    service.lock().await.dispose().await.expect("dispose");
}

#[tokio::test]
async fn a_finished_session_forgets_its_reveal_state() {
    let root = tempfile::tempdir().expect("root");
    let skill_file = write_skill(root.path(), "one", "alpha");
    let observed_root = root.path().to_path_buf();
    let (service, registered) = register(&observed_root);
    let activated: Arc<Mutex<Vec<String>>> = Arc::default();
    publish(&service, activated.clone());
    let ctx = context("reused-session", &observed_root);

    start_turn(&registered, &ctx, skill(&skill_file)).await;
    read(&registered, &ctx, &skill_file.to_string_lossy()).await;
    assert_eq!(*activated.lock().expect("activated"), vec!["mcp_fx_alpha"]);

    // The session ends: its scope's skills and loaded mark go with it (upstream's WeakMap entry dies with the
    // session object), and a dispose clears the published snapshot.
    shut_down(&registered, &ctx).await;
    publish(&service, activated.clone());

    start_turn(&registered, &ctx, skill(&skill_file)).await;
    read(&registered, &ctx, &skill_file.to_string_lossy()).await;
    assert_eq!(
        *activated.lock().expect("activated"),
        vec!["mcp_fx_alpha", "mcp_fx_alpha"],
        "a later session whose registration hid the tools again reveals them on its own read"
    );
    service.lock().await.dispose().await.expect("dispose");
}

#[tokio::test]
async fn a_path_that_is_not_a_listed_skills_file_reveals_nothing() {
    let root = tempfile::tempdir().expect("root");
    let skill_file = write_skill(root.path(), "one", "alpha");
    let observed_root = root.path().to_path_buf();
    let (service, registered) = register(&observed_root);
    let activated: Arc<Mutex<Vec<String>>> = Arc::default();
    publish(&service, activated.clone());
    let ctx = context("reveal-session", &observed_root);

    start_turn(&registered, &ctx, skill(&skill_file)).await;
    read(&registered, &ctx, "/tmp/notes.md").await;
    assert!(activated.lock().expect("activated").is_empty());
    service.lock().await.dispose().await.expect("dispose");
}
