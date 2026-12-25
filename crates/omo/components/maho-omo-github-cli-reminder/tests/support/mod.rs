use std::{path::Path, sync::Arc};

use maho_ext_api::*;

pub struct TestSession {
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

/// One skill as the session's listing carries it (upstream `getCommands()`'s `skill:<name>`
/// entry): name, SKILL.md path and the directory its relative paths resolve against.
pub fn listed_skill(name: &str) -> Skill {
    let file_path = format!("/tmp/skills/{name}/SKILL.md");
    Skill {
        provenance: None,
        allowed_set: None,
        name: name.to_owned(),
        description: format!("{name} skill"),
        file_path,
        base_dir: format!("/tmp/skills/{name}"),
        source_info: SourceInfo {
            path: format!("/tmp/skills/{name}/SKILL.md"),
            ..Default::default()
        },
        disable_model_invocation: false,
    }
}

/// A context whose session lists the skills `skills` and nothing else; an empty list models a host
/// that offers no skill listing at all (upstream `getCommands === undefined`).
pub fn context_with_skills(cwd: &str, session_id: &str, skills: Vec<Skill>) -> ExtensionContext {
    let options = BuildSystemPromptOptions {
        cwd: cwd.into(),
        skills,
        ..Default::default()
    };
    ExtensionContext {
        ui: Arc::new(TestUi),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: cwd.into(),
        agent_dir: "/tmp/agent".into(),
        session_manager: Arc::new(TestSession {
            id: session_id.to_owned(),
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
        get_system_prompt_options_fn: Arc::new(move || options.clone()),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

/// Upstream `setup()` lists `github` by default, so a session that can load the skill is reminded.
pub fn context_with_cwd_and_session(cwd: &str, session_id: &str) -> ExtensionContext {
    context_with_skills(cwd, session_id, vec![listed_skill("github")])
}

pub fn context() -> ExtensionContext {
    context_with_cwd_and_session("/tmp", "session")
}
