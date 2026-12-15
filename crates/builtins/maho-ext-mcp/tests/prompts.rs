use maho_ext_api::*;
use maho_ext_mcp::prompts::{McpPromptServer, PromptServersHandle, register_mcp_prompt_commands};
use serde_json::json;
use std::{collections::BTreeSet, sync::Arc, time::Duration};

#[test]
fn one_prompt_message_does_not_add_a_role_prefix() {
    assert_eq!(
        maho_ext_mcp::prompts::flatten_prompt_messages(&[
            json!({"role":"user","content":{"type":"text","text":"hello"}})
        ]),
        "hello"
    );
}

#[test]
fn multiple_prompt_messages_keep_roles_and_nontext_content() {
    assert_eq!(
        maho_ext_mcp::prompts::flatten_prompt_messages(&[
            json!({"role":"user","content":{"text":"hello"}}),
            json!({"role":"assistant","content":{"type":"image","data":"encoded"}})
        ]),
        "user: hello\n\nassistant: {\"type\":\"image\",\"data\":\"encoded\"}"
    );
}

/// senpi#7249: `registerMcpPromptCommands` skips a command the registrar already holds, so re-running
/// it on a later catalog generation only adds the prompts that generation brought. The registrar is a
/// `WeakMap` per `pi` upstream and a per-session set here; both keep a repeated registration idempotent.
fn registrar() -> (ExtensionApi, BTreeSet<String>) {
    (
        ExtensionApi::new(
            LoadedExtension::new(
                "<builtin:mcp>",
                std::path::PathBuf::from("/tmp"),
                SourceInfo::default(),
            ),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        ),
        BTreeSet::new(),
    )
}

fn prompt_server(server: &str, prompts: Vec<serde_json::Value>) -> McpPromptServer {
    // The notice path returns before touching the connection, so the logger only needs to exist.
    let log_dir = std::env::temp_dir();
    McpPromptServer {
        server: server.into(),
        connection: maho_ext_mcp::connection::ServerConnection::new(
            server,
            Default::default(),
            None,
            Arc::new(std::sync::Mutex::new(
                maho_ext_mcp::log::McpLogger::new(server, &log_dir, None).unwrap(),
            )),
        ),
        request_timeout: Duration::from_secs(1),
        prompts,
        request_origin: None,
        ensure_fresh: None,
        bind_presentation: None,
    }
}

/// senpi#7249 "registers a prompt that appears in a later catalog generation": a prompt absent at
/// attach becomes a command when a later generation carries it, and a second pass adds nothing.
#[test]
fn a_prompt_from_a_later_catalog_generation_still_becomes_a_command() {
    let (mut api, mut registered) = registrar();
    let live: PromptServersHandle = Arc::new(std::sync::Mutex::new(Vec::new()));
    assert!(
        register_mcp_prompt_commands(&mut api, &[], &mut registered, &live).is_empty(),
        "an empty catalog registers no command"
    );
    let arrived = vec![prompt_server(
        "fx",
        vec![json!({"name":"late","arguments":[]})],
    )];
    let added = register_mcp_prompt_commands(&mut api, &arrived, &mut registered, &live);
    assert_eq!(added, vec!["mcp:fx:late"]);
    assert!(
        api.registered
            .commands
            .iter()
            .any(|command| command.name == "mcp:fx:late"),
        "the later prompt is a registered command"
    );
    assert!(
        register_mcp_prompt_commands(&mut api, &arrived, &mut registered, &live).is_empty(),
        "a repeated registration adds nothing"
    );
    assert_eq!(
        api.registered
            .commands
            .iter()
            .filter(|command| command.name == "mcp:fx:late")
            .count(),
        1,
        "the command is not duplicated"
    );
}

/// senpi#7249 "reports a prompt the server no longer offers instead of calling it": the handler
/// resolves its prompt from the live catalog when it runs, so a catalog that dropped the prompt
/// produces a notice and never a `prompts/get` (the connection here has no transport at all, so a
/// call would fail instead of noticing).
#[tokio::test]
async fn a_prompt_the_live_catalog_dropped_is_reported_instead_of_called() {
    let (mut api, mut registered) = registrar();
    let live: PromptServersHandle = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = prompt_server("fx", vec![json!({"name":"gone","arguments":[]})]);
    *live.lock().unwrap() = vec![server.clone()];
    let added = register_mcp_prompt_commands(&mut api, &[server], &mut registered, &live);
    assert_eq!(added, vec!["mcp:fx:gone"]);
    *live.lock().unwrap() = Vec::new();
    let handler = api
        .registered
        .commands
        .iter()
        .find(|command| command.name == "mcp:fx:gone")
        .map(|command| command.handler.clone())
        .expect("the command is registered");
    let ui = Arc::new(RecordingUi::default());
    let ctx = extension_context(ui.clone());
    handler("", &ctx)
        .await
        .expect("the gone-prompt command answers without failing");
    let notes = ui.notes.lock().unwrap().clone();
    assert_eq!(
        notes,
        vec![(
            "MCP prompt gone is no longer offered by fx.".to_owned(),
            NotificationType::Warning
        )],
        "the command says the prompt is gone and never reaches the server"
    );
}

struct RecordingUi {
    notes: std::sync::Mutex<Vec<(String, NotificationType)>>,
}

impl Default for RecordingUi {
    fn default() -> Self {
        Self {
            notes: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl ExtensionUi for RecordingUi {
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
        self.notes.lock().unwrap().push((message.into(), kind));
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
    fn custom(
        &self,
        _: ComponentFactory,
        _: CustomUiOptions,
    ) -> ExtensionFuture<'_, serde_json::Value> {
        Box::pin(async { Err("UI not available".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

fn extension_context(ui: Arc<RecordingUi>) -> ExtensionContext {
    ExtensionContext {
        ui,
        mode: ExtensionMode::Print,
        has_ui: true,
        cwd: std::path::PathBuf::from("/tmp"),
        agent_dir: std::path::PathBuf::from("/tmp"),
        session_manager: Arc::new(NoopSession),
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
        get_system_prompt_options_fn: Arc::new(Default::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

struct TestRegistry;

impl ModelRegistry for TestRegistry {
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

struct NoopSession;

impl ToolSessionManager for NoopSession {
    fn session_id(&self) -> &str {
        "session"
    }
    fn session_file(&self) -> Option<&std::path::Path> {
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
