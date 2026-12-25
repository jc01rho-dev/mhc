use maho_ext_api::*;
use maho_ext_builtin_loose::redraws::Redraws;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

#[test]
fn tui_command_registers_with_the_pinned_description() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("redraws", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    Redraws {
        full_redraws: Arc::new(|_| 0),
    }
    .register(&mut api);
    let command = api
        .registered
        .commands
        .iter()
        .find(|command| command.name == "tui")
        .expect("tui command");
    assert_eq!(command.description.as_deref(), Some("Show TUI stats"));
    assert!(command.argument_hint.is_none());
    assert!(
        api.registered.handlers.is_empty(),
        "the redraws builtin registers no lifecycle handlers"
    );
}

#[test]
fn redraw_command_registers_with_the_pinned_description() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("redraws", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    Redraws {
        full_redraws: Arc::new(|_| 0),
    }
    .register(&mut api);
    let command = api
        .registered
        .commands
        .iter()
        .find(|command| command.name == "redraw")
        .expect("redraw command");
    assert_eq!(
        command.description.as_deref(),
        Some("Redraw the whole screen, scrollback included")
    );
    assert!(command.argument_hint.is_none());
    assert!(
        api.registered.handlers.is_empty(),
        "the redraws builtin registers no lifecycle handlers"
    );
}

#[derive(Default)]
struct TrackingHost {
    renders: AtomicU64,
    invalidates: AtomicU64,
    full_redraws: AtomicU64,
}

impl TrackingHost {
    fn renders(&self) -> u64 {
        self.renders.load(Ordering::SeqCst)
    }
    fn invalidates(&self) -> u64 {
        self.invalidates.load(Ordering::SeqCst)
    }
    fn full_redraws(&self) -> u64 {
        self.full_redraws.load(Ordering::SeqCst)
    }
    fn reset(&self) {
        self.renders.store(0, Ordering::SeqCst);
        self.invalidates.store(0, Ordering::SeqCst);
        self.full_redraws.store(0, Ordering::SeqCst);
    }
}

impl ExtensionTuiHost for TrackingHost {
    fn request_render(&self) {
        self.renders.fetch_add(1, Ordering::SeqCst);
    }
    fn dimensions(&self) -> (u16, u16) {
        (120, 36)
    }
    fn invalidate(&self) {
        self.invalidates.fetch_add(1, Ordering::SeqCst);
    }
    fn request_full_redraw(&self) {
        self.renders.fetch_add(1, Ordering::SeqCst);
        self.full_redraws.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct RedrawUi {
    host: TrackingHost,
    custom_ready: AtomicBool,
    custom_done: AtomicBool,
}

impl ExtensionUi for RedrawUi {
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
    fn custom_factory(
        &self,
        factory: CustomComponentFactory,
        _: CustomUiFactoryOptions,
    ) -> ExtensionFuture<'_, JsonValue> {
        let theme = Theme::default();
        let keys =
            maho_tui::keybindings::KeybindingsManager::new(Default::default(), Default::default());
        let done_called = Arc::new(AtomicBool::new(false));
        let done_flag = Arc::clone(&done_called);
        let done: CustomUiDone =
            std::rc::Rc::new(move |_: JsonValue| done_flag.store(true, Ordering::SeqCst));
        let mut future = factory(&self.host, &theme, &keys, done);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let ready = match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(Ok(_component)) => true,
            std::task::Poll::Ready(Err(error)) => return Box::pin(async move { Err(error) }),
            std::task::Poll::Pending => false,
        };
        self.custom_ready.store(ready, Ordering::SeqCst);
        self.custom_done
            .store(done_called.load(Ordering::SeqCst), Ordering::SeqCst);
        Box::pin(async { Ok(JsonValue::Null) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

struct FixtureSession;
impl ToolSessionManager for FixtureSession {
    fn session_id(&self) -> &str {
        "session"
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}
impl SessionManager for FixtureSession {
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

struct FixtureRegistry;
impl ModelRegistry for FixtureRegistry {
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

fn context(ui: Arc<RedrawUi>) -> ExtensionContext {
    ExtensionContext {
        ui,
        mode: ExtensionMode::Tui,
        has_ui: true,
        cwd: "/tmp".into(),
        agent_dir: "/tmp/agent".into(),
        session_manager: Arc::new(FixtureSession),
        model_registry: Arc::new(FixtureRegistry),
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

#[tokio::test]
async fn redraw_command_invalidates_and_requests_full_redraw_only_in_tui_mode() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("redraws", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    Redraws {
        full_redraws: Arc::new(|_| 0),
    }
    .register(&mut api);
    let handler = api
        .registered
        .commands
        .iter()
        .find(|command| command.name == "redraw")
        .expect("redraw command")
        .handler
        .clone();

    let ui = Arc::new(RedrawUi::default());
    let ctx = context(Arc::clone(&ui));
    handler("", &ctx).await.expect("tui redraw");
    assert_eq!(ui.host.invalidates(), 1);
    assert_eq!(ui.host.full_redraws(), 1);
    assert_eq!(ui.host.renders(), 1);
    assert!(
        ui.custom_ready.load(Ordering::SeqCst),
        "the borrowed component is created"
    );
    assert!(
        ui.custom_done.load(Ordering::SeqCst),
        "the borrowed component completes before the repaint"
    );

    ui.host.reset();
    ui.custom_ready.store(false, Ordering::SeqCst);
    ui.custom_done.store(false, Ordering::SeqCst);
    let mut print = context(Arc::clone(&ui));
    print.mode = ExtensionMode::Print;
    handler("", &print).await.expect("print mode is a no-op");
    assert_eq!(ui.host.invalidates(), 0);
    assert_eq!(ui.host.full_redraws(), 0);
    assert_eq!(ui.host.renders(), 0);
    assert!(!ui.custom_ready.load(Ordering::SeqCst));

    let mut no_ui = context(Arc::clone(&ui));
    no_ui.has_ui = false;
    handler("", &no_ui).await.expect("no-UI mode is a no-op");
    assert_eq!(ui.host.invalidates(), 0);
    assert_eq!(ui.host.full_redraws(), 0);
    assert_eq!(ui.host.renders(), 0);
    assert!(!ui.custom_ready.load(Ordering::SeqCst));
}
