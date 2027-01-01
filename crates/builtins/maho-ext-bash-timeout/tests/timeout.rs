use maho_ext_api::*;
use maho_ext_bash_timeout::{
    BashTimeout, BashTimeoutDefaults, BashToolKind, apply_bash_timeout, bash_timeout_diet_note,
    bash_timeout_policy, build_bash_timeout_prompt, resolve_bash_timeout_defaults,
};
use serde_json::json;
use std::sync::Arc;

#[test]
fn defaults_when_absent() {
    assert_eq!(
        resolve_bash_timeout_defaults(None, None).default_seconds,
        1800
    );
}
#[test]
fn maximum_when_absent() {
    assert_eq!(resolve_bash_timeout_defaults(None, None).max_seconds, 1800);
}
#[test]
fn default_when_configured() {
    assert_eq!(
        resolve_bash_timeout_defaults(Some("30"), None).default_seconds,
        30
    );
}
#[test]
fn maximum_when_configured() {
    assert_eq!(
        resolve_bash_timeout_defaults(None, Some("3600")).max_seconds,
        3600
    );
}
#[test]
fn default_when_invalid() {
    for value in ["garbage", "0", "-1"] {
        assert_eq!(
            resolve_bash_timeout_defaults(Some(value), None).default_seconds,
            1800
        );
    }
}
#[test]
fn maximum_when_invalid() {
    for value in ["garbage", "0"] {
        assert_eq!(
            resolve_bash_timeout_defaults(None, Some(value)).max_seconds,
            1800
        );
    }
}
#[test]
fn maximum_when_below_default() {
    assert_eq!(
        resolve_bash_timeout_defaults(Some("500"), Some("100")).max_seconds,
        500
    );
}
#[test]
fn injected_when_missing() {
    assert_eq!(
        apply_bash_timeout(
            &json!({"command":"echo hi"}),
            resolve_bash_timeout_defaults(None, None)
        ),
        json!({"command":"echo hi","timeout":1800})
    );
}
#[test]
fn preserved_when_below_maximum() {
    let p = json!({"command":"noop","timeout":30});
    assert_eq!(
        apply_bash_timeout(&p, resolve_bash_timeout_defaults(None, None)),
        p
    );
}
#[test]
fn preserved_when_above_maximum() {
    let p = json!({"command":"noop","timeout":9999});
    assert_eq!(
        apply_bash_timeout(&p, resolve_bash_timeout_defaults(None, None)),
        p
    );
}
#[test]
fn preserved_when_milliseconds() {
    let p = json!({"command":"noop","timeout":30000});
    assert_eq!(
        apply_bash_timeout(&p, resolve_bash_timeout_defaults(None, None)),
        p
    );
}
#[test]
fn injected_when_nonpositive() {
    for value in [0, -5] {
        assert_eq!(
            apply_bash_timeout(
                &json!({"command":"noop","timeout":value}),
                resolve_bash_timeout_defaults(None, None)
            )["timeout"],
            1800
        );
    }
}
#[test]
fn immutable_when_injected() {
    let p = json!({"command":"noop"});
    let before = p.clone();
    let _result = apply_bash_timeout(&p, resolve_bash_timeout_defaults(None, None));
    assert_eq!(p, before);
}
#[test]
fn preserved_when_non_object() {
    let defaults = resolve_bash_timeout_defaults(None, None);
    assert_eq!(apply_bash_timeout(&json!(null), defaults), json!(null));
    assert_eq!(
        apply_bash_timeout(&json!("echo hi"), defaults),
        json!("echo hi")
    );
}

#[test]
fn eval_only_policy_names_the_callable_bash_helper() {
    let prompt = build_bash_timeout_prompt(resolve_bash_timeout_defaults(None, None), None, true);
    assert!(
        prompt.contains("runs ONLY inside eval cells as `tool.bash({ command: \"...\" })`"),
        "{prompt}"
    );
    assert!(!prompt.contains("The `bash` tool's `timeout` parameter is"));
}

#[test]
fn direct_policy_names_the_bash_tool() {
    let prompt = build_bash_timeout_prompt(resolve_bash_timeout_defaults(None, None), None, false);
    assert!(
        prompt.contains("The `bash` tool's `timeout` parameter is"),
        "{prompt}"
    );
    assert!(!prompt.contains("tool.bash("));
}

#[test]
fn the_policy_keeps_its_defaults_and_detach_note_in_both_forms() {
    let defaults = resolve_bash_timeout_defaults(Some("60"), Some("120"));
    let eval_only = build_bash_timeout_prompt(defaults, Some(30.0), true);
    let direct = build_bash_timeout_prompt(defaults, Some(30.0), false);
    for prompt in [&eval_only, &direct] {
        assert!(
            prompt.contains("- Default timeout: 60s (1 min)."),
            "{prompt}"
        );
        assert!(
            prompt.contains("- Recommended maximum timeout: 120s (2 min)."),
            "{prompt}"
        );
        assert!(prompt.contains("~30s window"), "{prompt}");
    }
}

/// The three handler branches: no bash tool attaches nothing, a handler-only host keeps the policy, and
/// core bash describes no foreground window.
#[test]
fn bash_tool_kind_decides_the_policy_attachment() {
    let defaults = BashTimeoutDefaults {
        default_seconds: 1800,
        max_seconds: 1800,
    };
    assert_eq!(
        bash_timeout_policy(BashToolKind::Missing, defaults, false),
        None
    );
    let unknown = bash_timeout_policy(BashToolKind::Unknown, defaults, false).expect("kept");
    assert!(unknown.contains("Foreground blocking stops"));
    let core = bash_timeout_policy(BashToolKind::Core, defaults, false).expect("core keeps policy");
    assert!(!core.contains("Foreground blocking"));
    let other = bash_timeout_policy(
        BashToolKind::Other {
            foreground_window_seconds: 45.,
        },
        defaults,
        true,
    )
    .expect("other keeps policy");
    assert!(other.contains("45s window"));
    assert!(other.contains("tool.bash"));
}

/// The summary (diet) view carries one line: the deadline core bash applies (senpi#5345).
#[test]
fn the_diet_note_names_the_applied_deadline() {
    let defaults = resolve_bash_timeout_defaults(Some("45"), None);
    assert_eq!(
        bash_timeout_diet_note(defaults),
        "Bash commands without an explicit timeout are killed after 45s."
    );
    assert_eq!(
        bash_timeout_diet_note(resolve_bash_timeout_defaults(None, None)),
        "Bash commands without an explicit timeout are killed after 1800s."
    );
}

struct TestSession;
impl ToolSessionManager for TestSession {
    fn session_id(&self) -> &str {
        "session"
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

/// The active preset comes from the model's own promptPreset; no settings file is read from the
/// real user directory because the context's agent directory is a temporary one.
struct PresetRegistry(Option<&'static str>);
impl ModelRegistry for PresetRegistry {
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
    fn prompt_preset(&self, _: &Model) -> Option<String> {
        self.0.map(str::to_owned)
    }
    fn get_api_key_for_provider<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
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
}

/// The session's tool list the handler reads through its live extension api.
struct SessionTools(Vec<ToolInfo>);
impl ExtensionActions for SessionTools {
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
        Ok(self.0.clone())
    }
}

fn fixture_model(api: &str) -> Model {
    serde_json::from_value(json!({
        "id": "fixture",
        "name": "fixture",
        "api": api,
        "provider": "fixture",
        "baseUrl": "http://unused.invalid",
        "reasoning": false,
        "input": ["text"],
        "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0},
        "contextWindow": 1000,
        "maxTokens": 100
    }))
    .expect("model")
}

fn bash_tool(parameters: serde_json::Value) -> ToolInfo {
    ToolInfo {
        name: "bash".into(),
        label: "bash".into(),
        description: String::new(),
        parameters,
        prompt_guidelines: None,
        source_info: SourceInfo::default(),
        exposure: ToolExposure::Direct,
        search_text: None,
        search_keywords: Vec::new(),
        search_group: None,
        allow_lazy_activation: true,
        kernel_prelude: None,
        eval_only: false,
    }
}

fn registered_bash_timeout(tools: Vec<ToolInfo>) -> ExtensionApi {
    let runtime = ExtensionRuntime::default();
    runtime.bind(Arc::new(SessionTools(tools)));
    let mut api = ExtensionApi::new(
        LoadedExtension::new("bash-timeout", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime,
    );
    BashTimeout.register(&mut api);
    api
}

fn handler_context(
    temp: &tempfile::TempDir,
    preset: Option<&'static str>,
    model: Option<Model>,
) -> ExtensionContext {
    ExtensionContext {
        ui: Arc::new(TestUi),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: temp.path().into(),
        agent_dir: temp.path().join("agent"),
        session_manager: Arc::new(TestSession),
        model_registry: Arc::new(PresetRegistry(preset)),
        model,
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
        get_system_prompt_options_fn: Arc::new(|| BuildSystemPromptOptions::default()),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

async fn run_before_agent_start(
    api: &ExtensionApi,
    ctx: &ExtensionContext,
    system_prompt: &str,
) -> EventResult {
    let mut event = ExtensionEvent::BeforeAgentStart(BeforeAgentStartEvent {
        prompt: "hello".into(),
        trigger: "prompt".into(),
        preview: false,
        images: None,
        system_prompt: system_prompt.into(),
        system_prompt_options: (ctx.get_system_prompt_options_fn)(),
    });
    let handler = &api.registered.handlers[&EventKind::BeforeAgentStart][0];
    handler(&mut event, ctx).await.expect("the handler")
}

fn registered_defaults() -> BashTimeoutDefaults {
    resolve_bash_timeout_defaults(
        std::env::var("PI_BASH_DEFAULT_TIMEOUT_SECONDS")
            .ok()
            .as_deref(),
        std::env::var("PI_BASH_MAX_TIMEOUT_SECONDS").ok().as_deref(),
    )
}

fn appended_prompt(result: EventResult) -> String {
    match result {
        EventResult::BeforeAgentStart(result) => result.system_prompt.expect("a system prompt"),
        _ => panic!("expected a system prompt from the handler"),
    }
}

/// A preset that renders the full shared sections keeps the whole timeout policy, for core bash
/// and for any other bash alike.
#[tokio::test]
async fn a_full_shared_sections_preset_keeps_the_bash_timeout_policy() {
    let temp = tempfile::tempdir().unwrap();
    let other =
        registered_bash_timeout(vec![bash_tool(json!({"type": "object", "properties": {}}))]);
    let ctx = handler_context(
        &temp,
        Some("claude-opus-4-6"),
        Some(fixture_model("openai-completions")),
    );
    let prompt = appended_prompt(run_before_agent_start(&other, &ctx, "base").await);
    assert!(prompt.starts_with("base"), "{prompt}");
    assert!(prompt.contains("## Bash Tool Timeout Policy"), "{prompt}");
    assert!(prompt.contains("Foreground blocking stops"), "{prompt}");

    let core = registered_bash_timeout(vec![bash_tool(maho_tools::bash::core_bash_parameters())]);
    let prompt = appended_prompt(run_before_agent_start(&core, &ctx, "base").await);
    assert!(prompt.contains("## Bash Tool Timeout Policy"), "{prompt}");
    assert!(!prompt.contains("Foreground blocking stops"), "{prompt}");
    assert!(
        !prompt.contains("without an explicit timeout are killed after"),
        "{prompt}"
    );
}

/// The diet preset folds the timeout facts into the terminal section: with a bash other than core
/// bash there is nothing to attach, and with core bash only the one-line diet note is attached.
#[tokio::test]
async fn a_diet_preset_attaches_nothing_for_other_bash_and_only_the_note_for_core_bash() {
    let temp = tempfile::tempdir().unwrap();
    let other =
        registered_bash_timeout(vec![bash_tool(json!({"type": "object", "properties": {}}))]);
    let ctx = handler_context(
        &temp,
        Some("gpt-6-astra"),
        Some(fixture_model("openai-completions")),
    );
    assert!(matches!(
        run_before_agent_start(&other, &ctx, "base").await,
        EventResult::None
    ));

    let core = registered_bash_timeout(vec![bash_tool(maho_tools::bash::core_bash_parameters())]);
    let prompt = appended_prompt(run_before_agent_start(&core, &ctx, "base").await);
    assert_eq!(
        prompt,
        format!("base\n{}", bash_timeout_diet_note(registered_defaults()))
    );
    assert!(!prompt.contains("## Bash Tool Timeout Policy"), "{prompt}");
}

/// The diet preset outranks the Anthropic bash branch, which belongs to the full shared-section
/// policy; the Anthropic branch itself still outranks the generic policy inside a full preset.
#[test]
fn anthropic_bash_does_not_outrank_the_diet_preset() {
    let output = std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args(["--exact", "anthropic_bash_priority_child", "--nocapture"])
        .env("MAHO_BASH_TIMEOUT_ANTHROPIC_CHILD", "1")
        .env("PI_ANTHROPIC_BASH", "1")
        .output()
        .expect("the child test");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The body of anthropic_bash_does_not_outrank_the_diet_preset, in a process whose environment
/// enables the Anthropic bash section.
#[tokio::test]
async fn anthropic_bash_priority_child() {
    if std::env::var_os("MAHO_BASH_TIMEOUT_ANTHROPIC_CHILD").is_none() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let anthropic = Some(fixture_model("anthropic-messages"));
    let other =
        || registered_bash_timeout(vec![bash_tool(json!({"type": "object", "properties": {}}))]);
    let core =
        || registered_bash_timeout(vec![bash_tool(maho_tools::bash::core_bash_parameters())]);

    let diet = handler_context(&temp, Some("gpt-6-astra"), anthropic.clone());
    assert!(matches!(
        run_before_agent_start(&other(), &diet, "base").await,
        EventResult::None
    ));
    let prompt = appended_prompt(run_before_agent_start(&core(), &diet, "base").await);
    assert_eq!(
        prompt,
        format!("base\n{}", bash_timeout_diet_note(registered_defaults()))
    );
    assert!(!prompt.contains("## Bash Tool Timeout Policy"), "{prompt}");

    let full = handler_context(&temp, Some("claude-opus-4-6"), anthropic);
    for api in [other(), core()] {
        let prompt = appended_prompt(run_before_agent_start(&api, &full, "base").await);
        assert!(prompt.contains("## Bash Tool Timeout Policy"), "{prompt}");
        assert!(!prompt.contains("Foreground blocking stops"), "{prompt}");
    }
}
