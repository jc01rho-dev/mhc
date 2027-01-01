use idle_injection::{IdleInjection, IdleInjectionSource};
use maho_ext_api::{
    DeliverAs, EventBus, Extension, ExtensionApi, ExtensionContext, ExtensionMode,
    ExtensionRuntime, ExtensionSessionProfile, ExtensionUi, ExtensionUiDialogOptions, FlagValue,
    JsonValue, LoadedExtension, Model, ModelRegistry, NotificationType, SessionEntry,
    SessionManager, SourceInfo, Theme, ToolDefinition, ToolSessionManager, UiFuture,
};
use maho_omo::{
    DeferredScheduler, Delivery, IdleInjectionDelivery, IdleInjectionMessage, IdleInjectionQueue,
    TurnBarrier,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
pub struct FakeComponent {
    register: Box<dyn Fn(&mut ExtensionApi) + Send + Sync>,
}

impl FakeComponent {
    pub fn new(register: impl Fn(&mut ExtensionApi) + Send + Sync + 'static) -> Self {
        Self {
            register: Box::new(register),
        }
    }
}

impl Extension for FakeComponent {
    fn register(&self, api: &mut ExtensionApi) {
        (self.register)(api);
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
    ) -> maho_ext_api::ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Ok(JsonValue::Null) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

pub fn test_context(session_id: &str) -> ExtensionContext {
    ExtensionContext {
        ui: Arc::new(TestUi),
        mode: ExtensionMode::Tui,
        has_ui: true,
        cwd: std::path::PathBuf::from("/workspace"),
        agent_dir: std::path::PathBuf::from("/workspace/.omo"),
        session_manager: Arc::new(TestSession(session_id.to_string())),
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
    }
}

pub fn new_api() -> ExtensionApi {
    ExtensionApi::new(
        LoadedExtension::new("test", PathBuf::from("/repo"), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    )
}

pub fn flag_names(api: &ExtensionApi) -> Vec<String> {
    api.registered
        .flags
        .iter()
        .map(|flag| flag.name.clone())
        .collect()
}

pub fn tool_names(api: &ExtensionApi) -> Vec<String> {
    api.registered
        .tools
        .iter()
        .map(|tool| tool.definition.name.clone())
        .collect()
}

pub fn command_names(api: &ExtensionApi) -> Vec<String> {
    api.registered
        .commands
        .iter()
        .map(|command| command.name.clone())
        .collect()
}

pub fn fake_tool(name: &str) -> ToolDefinition {
    ToolDefinition::new(
        name,
        "test tool",
        serde_json::json!({ "type": "object" }),
        Arc::new(|_call| Box::pin(async { Ok(maho_ext_api::ToolResult::text("ok")) })),
    )
}

pub fn set_boolean_flag(api: &mut ExtensionApi, name: &str, value: bool) {
    api.set_flag(name, FlagValue::Boolean(value));
}

#[derive(Clone, Debug, PartialEq)]
pub struct Delivered {
    pub message: IdleInjectionMessage,
    pub deliver_as: DeliverAs,
}

#[derive(Clone, Default)]
pub struct DeliveryLog {
    calls: Arc<Mutex<Vec<Delivered>>>,
}

impl DeliveryLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn calls(&self) -> Vec<Delivered> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn delivery(&self) -> IdleInjectionDelivery {
        let calls = Arc::clone(&self.calls);
        Arc::new(move |message, deliver_as| {
            calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(Delivered {
                    message: message.clone(),
                    deliver_as,
                });
            Delivery::Delivered
        })
    }
}

pub fn injection(key: &str, source: IdleInjectionSource, content: &str) -> IdleInjection {
    IdleInjection {
        key: key.to_owned(),
        source,
        custom_type: None,
        content: content.to_owned(),
        display: None,
        details: None,
        // Upstream default: an entry is non-passive unless it says otherwise.
        passive: Some(false),
        on_flushed: None,
        on_delivery_failed: None,
    }
}

/// A `passive: true` entry: rides a non-passive flush, never causes one.
pub fn passive_injection(key: &str, source: IdleInjectionSource, content: &str) -> IdleInjection {
    IdleInjection {
        passive: Some(true),
        ..injection(key, source, content)
    }
}

/// A coordinator whose deferred flush is captured (upstream's manual `scheduleFlush`).
pub fn manual_coordinator() -> (IdleInjectionQueue, DeliveryLog, DeferredScheduler) {
    let log = DeliveryLog::new();
    let scheduler = DeferredScheduler::manual(TurnBarrier::new());
    let coordinator = IdleInjectionQueue::new(log.delivery(), scheduler.clone(), scheduler.clone());
    (coordinator, log, scheduler)
}

pub fn manual_runtime_options(
    logger: Arc<dyn maho_ext_api::ComponentLogger>,
) -> maho_omo::OmoRuntimeOptions {
    maho_omo::OmoRuntimeOptions {
        logger: Some(logger),
        flush_scheduler: Some(DeferredScheduler::manual(TurnBarrier::new())),
        soon_scheduler: Some(DeferredScheduler::manual(TurnBarrier::new())),
        defer_macrotask: None,
    }
}
