use maho_ext_api::{EventKind, EventResult, Extension, ExtensionApi, SourceInfo};
use maho_ext_host::loader::NativeExtensionFactory;
use maho_omo_init_deep_advisor::component::InitDeepAdvisorComponent;
use maho_test_support::{faux::load_script, faux_session::FauxSession};
use std::sync::{Arc, Mutex};

/// Deferred macrotasks captured by the test hook (type alias keeps clippy
/// `type_complexity` quiet at both use sites).
type DeferredQueue = Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>;

struct ObservedComponent<T> {
    component: T,
    events: Arc<Mutex<Vec<&'static str>>>,
}

struct DeferredAdvisor {
    component: InitDeepAdvisorComponent,
    preflights: Arc<std::sync::atomic::AtomicUsize>,
}

impl Extension for DeferredAdvisor {
    fn register(&self, api: &mut ExtensionApi) {
        self.component.register(api);
        let handlers = api
            .registered
            .handlers
            .remove(&EventKind::BeforeAgentStart)
            .expect("startup handler");
        api.registered
            .handler_options
            .remove(&EventKind::BeforeAgentStart);
        for original in handlers {
            let preflights = Arc::clone(&self.preflights);
            api.on(
                EventKind::BeforeAgentStart,
                Arc::new(move |event, ctx| {
                    let original = Arc::clone(&original);
                    let preflights = Arc::clone(&preflights);
                    let mut ctx = ctx.clone();
                    let queued = Arc::new(Mutex::new(Vec::<Box<dyn FnOnce() + Send>>::new()));
                    let tasks = Arc::clone(&queued);
                    ctx.defer_macrotask = Some(Arc::new(move |task| {
                        tasks.lock().expect("queue").push(task)
                    }));
                    Box::pin(async move {
                        let result = original(event, &ctx).await;
                        assert_eq!(preflights.load(std::sync::atomic::Ordering::SeqCst), 0);
                        let tasks = std::mem::take(&mut *queued.lock().expect("queue"));
                        assert_eq!(tasks.len(), 1);
                        for task in tasks {
                            task();
                        }
                        assert_eq!(preflights.load(std::sync::atomic::Ordering::SeqCst), 1);
                        result
                    })
                }),
            );
        }
    }
}

#[tokio::test]
async fn registered_startup_defers_preflight_until_host_callback_runs() {
    let state = tempfile::tempdir().expect("private state");
    let preflights = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&preflights);
    let component = InitDeepAdvisorComponent {
        state_dir: state.path().into(),
        skills_root: state.path().join("skills"),
        env: None,
        process_start: 2.0,
        marker_mtime: Arc::new(move |_| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            None
        }),
    };
    let session = FauxSession::new(load_script("hello").expect("script")).with_native_extension(
        NativeExtensionFactory {
            path: "<deferred-advisor>".into(),
            source_info: SourceInfo::default(),
            extension: Box::new(DeferredAdvisor {
                component,
                preflights,
            }),
        },
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), session.run_native())
        .await
        .expect("bounded session")
        .expect("session");
}

impl<T: Extension> Extension for ObservedComponent<T> {
    fn register(&self, api: &mut ExtensionApi) {
        self.component.register(api);
        for kind in [
            EventKind::BeforeAgentStart,
            EventKind::TurnEnd,
            EventKind::SessionShutdown,
        ] {
            let events = Arc::clone(&self.events);
            api.on(
                kind,
                Arc::new(move |_, _| {
                    events.lock().expect("lifecycle events").push(kind.as_str());
                    Box::pin(async { Ok(EventResult::None) })
                }),
            );
        }
    }
}

#[tokio::test]
async fn faux_component_runs_real_session_startup_and_turn() {
    let state = tempfile::tempdir().expect("private component state");
    let events = Arc::new(Mutex::new(Vec::new()));
    let script = load_script("hello").expect("shared reference script");
    let prompt = script.prompt.clone();
    let response = script.responses[0].content.clone();
    let component = InitDeepAdvisorComponent {
        state_dir: state.path().into(),
        skills_root: state.path().join("skills"),
        env: None,
        marker_mtime: Arc::new(|_| None),
        process_start: 2.0,
    };
    let session = FauxSession::new(script).with_native_extension(NativeExtensionFactory {
        path: "<todo-46-init-deep-advisor>".into(),
        source_info: SourceInfo {
            source: "inline".into(),
            ..Default::default()
        },
        extension: Box::new(ObservedComponent {
            component,
            events: Arc::clone(&events),
        }),
    });
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), session.run_native())
        .await
        .expect("native component turn settles")
        .expect("native component session");
    let messages = output["messages"].as_array().expect("session messages");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["content"][0]["text"], prompt);
    assert_eq!(messages[1]["content"][0]["text"], response);
    let reference: serde_json::Value =
        serde_json::from_str(include_str!("reference_hello.json")).expect("generated reference");
    let expected = reference["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| {
            let message = &entry["message"];
            matches!(message["role"].as_str(), Some("user" | "assistant"))
                .then(|| message["content"].clone())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        messages
            .iter()
            .map(|message| message["content"].clone())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        *events.lock().expect("lifecycle events"),
        ["before_agent_start", "turn_end", "session_shutdown"]
    );
    assert!(
        std::fs::read_dir(state.path())
            .expect("component state")
            .next()
            .is_none()
    );
}

/// omo 4f19d188d4: advisor arms on the first real prompt only.
#[tokio::test]
async fn advisor_registers_no_session_start_handler_and_arms_once_on_first_prompt() {
    use maho_ext_api::{
        BeforeAgentStartEvent, BuildSystemPromptOptions, CustomUiOptions, ExtensionContext,
        ExtensionEvent, ExtensionFuture, ExtensionMode, ExtensionSessionProfile, ExtensionUi,
        ExtensionWidgetOptions, JsonValue, Model, ModelRegistry, NotificationType, SessionEntry,
        SessionKind, SessionManager, Theme, ToolSessionManager, UiFuture,
    };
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
        fn get_api_key_for_provider<'a>(
            &'a self,
            _: &'a str,
        ) -> ExtensionFuture<'a, Option<String>> {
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
        fn custom(
            &self,
            _: ComponentFactory,
            _: CustomUiOptions,
        ) -> ExtensionFuture<'_, JsonValue> {
            Box::pin(async { Err("UI not available".into()) })
        }
        fn theme(&self) -> Theme {
            Theme::default()
        }
    }
    use maho_ext_api::{ComponentFactory, ExtensionUiDialogOptions, WidgetContent};

    let state = tempfile::tempdir().expect("state");
    // Real git repo so the preflight actually reaches the marker read.
    let repo = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(state.path())
        .status();
    assert!(matches!(repo, Ok(status) if status.success()));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let counting = InitDeepAdvisorComponent {
        state_dir: state.path().into(),
        skills_root: state.path().join("skills"),
        env: None,
        process_start: 2.0,
        marker_mtime: Arc::new(move |_| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(1.0)
        }),
    };
    // Captured defer hook: drain runs the deferred preflight synchronously
    // so the marker count is observable right after dispatch (no sleeping).
    let deferred: DeferredQueue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deferred_for_hook = Arc::clone(&deferred);
    let mut api = ExtensionApi::new(
        maho_ext_api::LoadedExtension::new("advisor", "/fixture".into(), SourceInfo::default()),
        ExtensionSessionProfile {
            session_kind: SessionKind::Interactive,
            ..Default::default()
        },
        maho_ext_api::EventBus::default(),
        maho_ext_api::ExtensionRuntime::default(),
    );
    counting.register(&mut api);
    assert!(
        !api.registered
            .handlers
            .contains_key(&EventKind::SessionStart),
        "session_start must never arm the advisor"
    );
    let handlers = api.registered.handlers[&EventKind::BeforeAgentStart].clone();
    assert!(
        api.registered.handler_options[&EventKind::BeforeAgentStart][0].preview_safe,
        "arming hook must be preview-safe"
    );
    let ctx = ExtensionContext {
        ui: Arc::new(TestUi),
        mode: ExtensionMode::Tui,
        has_ui: true,
        cwd: state.path().into(),
        agent_dir: state.path().into(),
        session_manager: Arc::new(TestSession),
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
        get_system_prompt_options_fn: Arc::new(BuildSystemPromptOptions::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: Some(Arc::new(move |task: Box<dyn FnOnce() + Send>| {
            deferred_for_hook.lock().expect("deferred").push(task);
        })),
        compaction_signal: Default::default(),
    };
    let mk = |trigger: &str, preview: bool| {
        ExtensionEvent::BeforeAgentStart(BeforeAgentStartEvent {
            prompt: "Fix the failing test".into(),
            trigger: trigger.into(),
            preview,
            images: None,
            system_prompt: "base".into(),
            system_prompt_options: BuildSystemPromptOptions::default(),
        })
    };
    let run_deferrals = |deferred: &DeferredQueue| {
        let tasks: Vec<_> = std::mem::take(&mut *deferred.lock().expect("deferred"));
        for task in tasks {
            task();
        }
    };
    // Preview and non-prompt triggers never arm, not even a deferred preflight.
    for (trigger, preview) in [("prompt", true), ("extension", false), ("delivery", false)] {
        let mut event = mk(trigger, preview);
        let result = handlers[0](&mut event, &ctx).await.expect("handler");
        assert!(matches!(result, EventResult::None));
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(deferred.lock().expect("deferred").is_empty());
    // First real prompt arms exactly once, and the deferred preflight runs.
    let mut event = mk("prompt", false);
    let result = handlers[0](&mut event, &ctx).await.expect("handler");
    assert!(matches!(result, EventResult::None));
    run_deferrals(&deferred);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    // A second real prompt in the same session never re-arms.
    let mut event = mk("prompt", false);
    let result = handlers[0](&mut event, &ctx).await.expect("handler");
    assert!(matches!(result, EventResult::None));
    run_deferrals(&deferred);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(deferred.lock().expect("deferred").is_empty());
}
