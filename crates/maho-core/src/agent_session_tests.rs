use super::*;
use serde_json::json;

fn conversation_entries(entries: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    entries
        .into_iter()
        .filter(|e| {
            e.get("type").and_then(serde_json::Value::as_str) != Some("custom")
                || !matches!(
                    e.get("customType").and_then(serde_json::Value::as_str),
                    Some("session-lifecycle" | "work-custody" | "child-lifecycle")
                )
        })
        .collect()
}

#[test]
fn extension_message_update_event_omits_partial_but_keeps_tool_block_name() {
    use maho_ai::types::AssistantMessageEvent as Event;
    let partial: maho_ai::types::AssistantMessage = serde_json::from_value(serde_json::json!({
        "content": [{"type": "text", "text": "long text"}, {"type": "toolCall", "id": "call", "name": "edit", "arguments": {"path": "a"}}],
        "api": "faux", "provider": "faux", "model": "faux",
        "usage": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}},
        "stopReason": "stop", "timestamp": 0,
    })).expect("partial");
    let text = extension_assistant_message_event(&Event::TextDelta {
        content_index: 0,
        delta: "d".into(),
        partial: partial.clone(),
    });
    assert_eq!(
        text,
        serde_json::json!({"type": "text_delta", "contentIndex": 0, "delta": "d"})
    );
    let tool = extension_assistant_message_event(&Event::ToolcallDelta {
        content_index: 1,
        delta: "{}".into(),
        partial: partial.clone(),
    });
    assert_eq!(tool["partial"]["content"][1]["name"], "edit");
    assert_eq!(tool["partial"]["content"][1]["type"], "toolCall");
    assert!(tool["partial"]["content"][0].is_null());
    let missing = extension_assistant_message_event(&Event::ToolcallDelta {
        content_index: 0,
        delta: "{}".into(),
        partial: partial.clone(),
    });
    assert_eq!(missing["partial"]["content"], serde_json::json!([]));
    let start = extension_assistant_message_event(&Event::Start {
        partial: partial.clone(),
    });
    assert_eq!(
        start,
        serde_json::to_value(Event::Start { partial }).expect("start")
    );
}

struct TestExtensionUi;
impl maho_ext_api::ExtensionUi for TestExtensionUi {
    fn select<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn input<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn notify(&self, _: &str, _: maho_ext_api::NotificationType) {}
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
    ) -> maho_ext_api::ExtensionFuture<'_, Value> {
        Box::pin(async { Err("UI unavailable".into()) })
    }
    fn theme(&self) -> maho_ext_api::Theme {
        Default::default()
    }
}
struct TestExtensionRegistry;
impl maho_ext_api::ModelRegistry for TestExtensionRegistry {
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
fn test_extension_context(session: &AgentSession) -> maho_ext_api::ExtensionContext {
    maho_ext_api::ExtensionContext {
        ui: Arc::new(TestExtensionUi),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: session.cwd().into(),
        agent_dir: session.agent_dir().into(),
        session_manager: Arc::new(SessionContextManager::new(session)),
        model_registry: Arc::new(TestExtensionRegistry),
        model: Some(session.model()),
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
        get_system_prompt_options_fn: Arc::new(Default::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

#[tokio::test]
async fn extension_shortcuts_skip_reserved_builtins_and_keep_free_keys() {
    let session = test_session();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:shortcuts>",
        session.cwd().into(),
        Default::default(),
    );
    for key in ["Escape", "alt+k"] {
        extension.shortcuts.insert(
            key.into(),
            maho_ext_api::ExtensionShortcut {
                shortcut: key.into(),
                description: Some(key.into()),
                handler: Arc::new(|_| Box::pin(async { Ok(()) })),
                extension_path: "<inline:shortcuts>".into(),
            },
        );
    }
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let resolved = crate::keybindings::KeybindingsManager::new(Default::default(), None)
        .get_effective_config();
    let (shortcuts, diagnostics) = session.extension_shortcuts(&resolved).await;
    assert_eq!(
        shortcuts.keys().map(String::as_str).collect::<Vec<_>>(),
        ["alt+k"]
    );
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(session.extension_shortcut_context().await.is_some());
}

#[tokio::test]
async fn extension_session_views_project_cached_usage_totals() {
    // Given
    use maho_ext_api::SessionManager as _;
    let session = test_session();
    let mut assistant = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    assistant.usage.input = 25;
    assistant.usage.cache_read = 75;
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::to_value(assistant).expect("assistant JSON"))
    });
    let expected = session.with_session_manager(|manager| manager.extension_usage_totals());
    let bound = SessionContextManager::new(&session);
    let weak = ExtensionSessionManagerView {
        session: Arc::downgrade(&session.inner),
        id: session.session_id(),
        file: None,
    };
    let sdk = crate::sdk::extension_context::create(&session);
    // When
    let bound_totals = bound.get_usage_totals();
    let sdk_totals = sdk.session_manager.get_usage_totals();
    // Then
    assert_eq!(bound_totals, Some(expected.clone()));
    assert_eq!(weak.get_usage_totals(), Some(expected.clone()));
    assert_eq!(sdk_totals, Some(expected));
    assert_eq!(
        sdk_totals.expect("cached totals")["latestCacheHitRate"],
        serde_json::json!(75.0)
    );
    session.dispose().await;
}

static VIEW_FOLD_ADDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn view_fold_initial() -> serde_json::Value {
    json!({ "entries": [] })
}

fn view_fold_add(state: &mut serde_json::Value, entry: &serde_json::Value) {
    VIEW_FOLD_ADDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Some(entries) = state["entries"].as_array_mut() {
        entries.push(entry.clone());
    }
}

/// senpi#7600: the extension's session view hands a keyed fold to the real manager, so a second call folds only the
/// entries appended since, and the state it ends at is what the view's own entry walk yields.
#[tokio::test]
async fn extension_session_view_keeps_a_keyed_history_fold_between_calls() {
    // Given
    use maho_ext_api::SessionManager as _;
    let session = test_session();
    let view = ExtensionSessionManagerView {
        session: Arc::downgrade(&session.inner),
        id: session.session_id(),
        file: None,
    };
    let append = |text: &str| {
        session.with_session_manager_mut(|manager| {
            manager.append_message(json!({ "role": "user", "content": text }))
        })
    };
    append("first");
    append("second");
    let key = 0x7602;
    // When
    let first = view.reduce_history_memoized(key, view_fold_initial, view_fold_add);
    let folded_first = VIEW_FOLD_ADDS.load(std::sync::atomic::Ordering::SeqCst);
    append("third");
    let second = view.reduce_history_memoized(key, view_fold_initial, view_fold_add);
    let folded_second = VIEW_FOLD_ADDS.load(std::sync::atomic::Ordering::SeqCst);
    let mut walked = Vec::new();
    view.for_each_entry(&mut |entry| walked.push(entry.data));
    let listed: Vec<_> = view
        .get_entries()
        .into_iter()
        .map(|entry| entry.data)
        .collect();
    // Then
    assert_eq!(
        first["entries"].as_array().expect("entries").len(),
        folded_first
    );
    assert!(walked.len() > folded_first, "the append added an entry");
    assert_eq!(
        folded_second,
        walked.len(),
        "each entry is folded once across both calls, so the second call folded only the appended ones"
    );
    assert_eq!(
        second["entries"],
        json!(walked),
        "the memoized state ends where the view's own entry walk does"
    );
    assert_eq!(walked, listed);
    session.dispose().await;
}

#[tokio::test]
async fn cancelling_session_stream_awaits_pending_header_setup_destruction() {
    // Given
    struct Capture(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Capture {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let session = retry_session(Vec::new(), 0);
    let mut runtime = session.model_runtime().clone();
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("configured faux auth");
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let capture = dropped.clone();
    let (entered, observed) = tokio::sync::oneshot::channel();
    let entered = Arc::new(Mutex::new(Some(entered)));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:pending-headers>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeProviderHeaders,
        vec![Arc::new(move |_, _| {
            let capture = Capture(capture.clone());
            let entered = lock(&entered).take();
            Box::pin(async move {
                let _capture = capture;
                if let Some(entered) = entered {
                    entered.send(()).expect("setup observer");
                }
                std::future::pending().await
            })
        })],
    );
    session
        .set_extension_runner(ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session.install_default_stream_function();
    let stream = session.agent.stream_function()(
        &session.model(),
        &maho_ai::types::Context::default(),
        None,
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), observed)
        .await
        .expect("bounded setup entry")
        .expect("setup entered");
    // When
    tokio::time::timeout(std::time::Duration::from_secs(5), stream.cancel())
        .await
        .expect("bounded awaited cancellation")
        .expect("cancel");
    // Then
    assert!(dropped.load(Ordering::SeqCst));
    assert!(session.with_session_manager(|manager| manager.entries().is_empty()));
    session.dispose().await;
}

#[test]
fn a_sign_in_required_cause_reaches_clients_with_its_account_labels() {
    // senpi#7214: a local sign-in requirement is published as `sign_in_required` with the affected account
    // labels, never as the provider rejecting these credentials.
    let mut assistant = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    assistant.stop_reason = StopReason::Error;
    assistant.error_cause = Some(maho_ai::types::AssistantErrorCause::SignInRequired {
        account_names: vec!["alpha".into()],
    });
    let messages = vec![AgentMessage::from(maho_ai::types::Message::Assistant(
        std::sync::Arc::new(assistant),
    ))];

    let failure = crate::provider_failure::provider_failure_of(&messages, None).expect("failure");

    assert_eq!(
        failure.category,
        crate::provider_failure::ProviderFailureCategory::SignInRequired
    );
    assert_eq!(failure.account_names, Some(vec!["alpha".to_owned()]));
    assert_eq!(
        (failure.reason.as_str(), failure.action.as_str()),
        (
            "the provider requires a new sign-in",
            "sign in again with the provider"
        )
    );
}

#[tokio::test]
async fn message_end_replacement_retains_typed_error_cause_through_persistence() {
    // Given
    let session = test_session();
    let cause = maho_ai::types::AssistantErrorCause::UsageLimit {
        scope: maho_ai::types::UsageLimitScope::Account,
    };
    let mut assistant = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    assistant.stop_reason = StopReason::Error;
    assistant.error_cause = Some(cause.clone());
    let original = AgentMessage::from(maho_ai::types::Message::Assistant(std::sync::Arc::new(
        assistant,
    )));
    session.agent.set_messages(vec![original.clone()]);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:advice>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::MessageEnd,
        vec![Arc::new(|event, _| {
            let mut message = match event {
                maho_ext_api::ExtensionEvent::MessageEnd { message } => message.clone(),
                _ => unreachable!(),
            };
            if let AgentMessage::Llm(maho_ai::types::Message::Assistant(assistant)) = &mut message {
                let assistant = std::sync::Arc::make_mut(assistant);
                assistant.error_message = Some("replacement advice".into());
                assistant.error_cause = None;
            }
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::MessageEnd {
                    message: Some(message),
                })
            })
        })],
    );
    session
        .set_extension_runner(ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    // When
    session
        .process_agent_event(
            maho_agent::types::AgentEvent::MessageEnd { message: original },
            maho_ai::utils::abort::AbortController::new().signal(),
        )
        .await;
    // Then
    assert_eq!(
        session.messages()[0]
            .as_assistant()
            .expect("assistant")
            .error_cause,
        Some(cause.clone())
    );
    session
        .rebuild_session_context()
        .expect("restore projected assistant");
    assert_eq!(
        session.messages()[0]
            .as_assistant()
            .expect("restored assistant")
            .error_cause,
        Some(cause)
    );
    session.dispose().await;
}

#[tokio::test]
async fn memory_reporters_follow_factory_load_order_and_live_registration() {
    // Given
    struct Reporter(usize);
    impl maho_ext_api::Extension for Reporter {
        fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
            let bytes = self.0;
            api.register_memory_reporter(
                "cache",
                Arc::new(move || [("bytes".into(), bytes)].into()),
            )
            .expect("register reporter");
        }
    }
    let session = test_session();
    assert!(session.extension_memory_reporters().is_empty());
    let runner = ExtensionRunner::from_static(
        vec![Box::new(Reporter(17)), Box::new(Reporter(29))],
        test_extension_context(&session),
    );
    let runtime = runner.runtime.clone();
    let first_path = runner.extensions[0].identity.path.clone();
    session.set_extension_runner(runner).await;
    runtime
        .register_memory_reporter(
            &first_path,
            "cache",
            Arc::new(|| [("bytes".into(), 31)].into()),
        )
        .expect("replace reporter");
    // When
    let figures: Vec<_> = session
        .extension_memory_reporters()
        .into_iter()
        .map(|named| (named.name, (named.reporter)()["bytes"]))
        .collect();
    // Then
    assert_eq!(figures, vec![("cache".into(), 31), ("cache".into(), 29)]);
    session.dispose().await;
}

#[tokio::test]
async fn sequential_nested_call_can_reenter_without_waiting_on_its_own_queue() {
    // Given
    let session = test_session();
    session
        .agent
        .set_tool_execution(maho_agent::types::ToolExecutionMode::Sequential);
    let mut leaf = test_tool("leaf");
    leaf.execute = Arc::new(|id, _, _, _| {
        Box::pin(async move {
            assert!(id.ends_with("/1/1"));
            AgentToolResult::text("leaf")
        })
    });
    session.register_tool_definition(test_definition("leaf"), empty_source_info(), leaf);
    for (name, child) in [("middle", "leaf"), ("root", "middle")] {
        let weak = session.weak_accessor();
        let mut tool = test_tool(name);
        tool.execution_mode = Some(maho_agent::types::ToolExecutionMode::Sequential);
        tool.execute = Arc::new(move |_, _, _, _| {
            let session = weak().expect("live session");
            Box::pin(async move {
                session
                    .execute_tool(child, serde_json::json!({}), Default::default())
                    .await
                    .expect("child");
                AgentToolResult::text("parent")
            })
        });
        session.register_tool_definition(test_definition(name), empty_source_info(), tool);
    }
    session.set_active_tools_by_name(vec!["root".into(), "middle".into(), "leaf".into()]);
    // When
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.execute_tool("root", serde_json::json!({}), Default::default()),
    )
    .await
    .expect("reentrant queue")
    .expect("root");
    // Then
    let nested = result.nested_calls.expect("actual children");
    assert!(nested.complete);
    assert_eq!(nested.calls.len(), 2);
    assert_eq!(nested.calls[1].id, format!("{}/1", nested.calls[0].id));
    session.dispose().await;
}

#[tokio::test]
async fn nested_call_records_its_stage_times_and_an_empty_slowest_handler_list() {
    // Given
    let session = test_session();
    let mut leaf = test_tool("leaf");
    leaf.execute = Arc::new(|_, _, _, _| Box::pin(async { AgentToolResult::text("leaf") }));
    session.register_tool_definition(test_definition("leaf"), empty_source_info(), leaf);
    let weak = session.weak_accessor();
    let mut root = test_tool("root");
    root.execute = Arc::new(move |_, _, _, _| {
        let session = weak().expect("live session");
        Box::pin(async move {
            session
                .execute_tool("leaf", serde_json::json!({}), Default::default())
                .await
                .expect("leaf");
            AgentToolResult::text("root")
        })
    });
    session.register_tool_definition(test_definition("root"), empty_source_info(), root);
    session.set_active_tools_by_name(vec!["root".into(), "leaf".into()]);
    // When
    let result = session
        .execute_tool("root", serde_json::json!({}), Default::default())
        .await
        .expect("root");
    // Then
    let nested = result.nested_calls.expect("nested record");
    let call = &nested.calls[0];
    let total = call.duration_ms.expect("duration");
    let stages = [call.preflight_ms, call.execute_ms, call.after_ms];
    assert!(stages.iter().all(Option::is_some));
    assert_eq!(stages.iter().flatten().sum::<u64>(), total);
    assert_eq!(call.slowest_handlers, Some(Vec::new()));
    session.dispose().await;
}

#[tokio::test]
async fn a_task_carrying_the_parent_invocation_records_its_tool_calls_on_the_parent() {
    // Given
    let session = test_session();
    let mut leaf = test_tool("leaf");
    leaf.execute = Arc::new(|_, _, _, _| Box::pin(async { AgentToolResult::text("leaf") }));
    session.register_tool_definition(test_definition("leaf"), empty_source_info(), leaf);
    let weak = session.weak_accessor();
    let mut root = test_tool("root");
    root.execute = Arc::new(move |_, _, _, _| {
        let session = weak().expect("live session");
        Box::pin(async move {
            let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
            let parent =
                maho_ext_api::current_parent_invocation().expect("the running tool's invocation");
            let spawned = tokio::spawn(maho_ext_api::with_parent_invocation(parent, async move {
                maho_ext_api::ExtensionSessionActions::execute_tool(
                    &actions,
                    "leaf",
                    serde_json::json!({}),
                    Default::default(),
                )
                .await
                .is_ok()
            }))
            .await
            .expect("spawned call");
            assert!(spawned);
            AgentToolResult::text("root")
        })
    });
    session.register_tool_definition(test_definition("root"), empty_source_info(), root);
    session.set_active_tools_by_name(vec!["root".into(), "leaf".into()]);
    // When
    let result = session
        .execute_tool("root", serde_json::json!({}), Default::default())
        .await
        .expect("root");
    // Then
    let nested = result
        .nested_calls
        .expect("the spawned call is on the parent");
    assert_eq!(nested.calls.len(), 1);
    assert_eq!(nested.calls[0].name, "leaf");
    assert!(nested.calls[0].id.ends_with("/1"));
    session.dispose().await;
}

#[tokio::test]
async fn a_carried_call_inside_a_sequential_nested_call_does_not_wait_on_its_own_queue() {
    // Given
    let session = test_session();
    session
        .agent
        .set_tool_execution(maho_agent::types::ToolExecutionMode::Sequential);
    let mut leaf = test_tool("leaf");
    leaf.execute = Arc::new(|_, _, _, _| Box::pin(async { AgentToolResult::text("leaf") }));
    session.register_tool_definition(test_definition("leaf"), empty_source_info(), leaf);
    for (name, child) in [("middle", "leaf"), ("root", "middle")] {
        let weak = session.weak_accessor();
        let mut tool = test_tool(name);
        tool.execute = Arc::new(move |_, _, _, _| {
            let session = weak().expect("live session");
            Box::pin(async move {
                let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
                let parent = maho_ext_api::current_parent_invocation()
                    .expect("the running tool's invocation");
                let called =
                    tokio::spawn(maho_ext_api::with_parent_invocation(parent, async move {
                        maho_ext_api::ExtensionSessionActions::execute_tool(
                            &actions,
                            child,
                            serde_json::json!({}),
                            Default::default(),
                        )
                        .await
                        .is_ok()
                    }))
                    .await
                    .expect("spawned call");
                assert!(called);
                AgentToolResult::text(name)
            })
        });
        session.register_tool_definition(test_definition(name), empty_source_info(), tool);
    }
    session.set_active_tools_by_name(vec!["root".into(), "middle".into(), "leaf".into()]);
    // When
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.execute_tool("root", serde_json::json!({}), Default::default()),
    )
    .await
    .expect("the carried calls finish")
    .expect("root");
    // Then
    let nested = result.nested_calls.expect("nested record");
    assert_eq!(nested.calls.len(), 2);
    assert_eq!(nested.calls[1].id, format!("{}/1", nested.calls[0].id));
    session.dispose().await;
}

fn register_tools_for_activation_policy(session: &AgentSession) {
    let builtin = SourceInfo {
        source: "builtin".to_owned(),
        ..empty_source_info()
    };
    session.register_tool_definition(test_definition("read"), builtin.clone(), test_tool("read"));
    session.register_tool_definition(test_definition("extra"), builtin, test_tool("extra"));
    session.register_tool_definition(
        test_definition("custom"),
        empty_source_info(),
        test_tool("custom"),
    );
}

fn sorted_active_tools(session: &AgentSession) -> Vec<String> {
    let mut active = session.get_active_tool_names();
    active.sort();
    active
}

#[tokio::test]
async fn an_unasked_activation_enables_only_default_already_active_or_non_builtin_tools() {
    // Given
    let session = test_session();
    register_tools_for_activation_policy(&session);
    session.state().default_tool_names = Some(BTreeSet::from(["read".to_owned()]));
    session.set_active_tools_by_name(vec!["read".into()]);
    let all = || vec!["read".to_owned(), "extra".to_owned(), "custom".to_owned()];
    // When
    session.set_active_tools_by_name_with_options(all(), true);
    let respected = sorted_active_tools(&session);
    session.set_active_tools_by_name_with_options(all(), false);
    let unrestricted = sorted_active_tools(&session);
    // Then
    assert_eq!(respected, ["custom", "read"]);
    assert_eq!(unrestricted, ["custom", "extra", "read"]);
    session.dispose().await;
}

#[tokio::test]
async fn no_builtin_tools_leaves_an_unasked_activation_only_non_builtin_tools() {
    // Given
    let session = test_session();
    register_tools_for_activation_policy(&session);
    session.set_no_builtin_tools(true);
    session.set_active_tools_by_name(Vec::new());
    // When
    session.set_active_tools_by_name_with_options(
        vec!["read".into(), "extra".into(), "custom".into()],
        true,
    );
    // Then
    assert_eq!(sorted_active_tools(&session), ["custom"]);
    session.dispose().await;
}

#[tokio::test]
async fn nested_execute_tool_records_real_calls_and_persists_parent_result() {
    // Given
    let mut assistant = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![maho_ai::types::ContentBlock::ToolCall(
        maho_ai::types::ToolCall {
            id: "parent".into(),
            name: "outer".into(),
            arguments: Map::new(),
            ..Default::default()
        },
    )];
    let session = retry_session(
        vec![
            assistant,
            maho_ai::providers::faux::faux_assistant_message("done", Default::default()),
        ],
        0,
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::Agent(event) = event {
            lock(&captured).push(event.clone());
        }
    }));
    let mut inner = test_tool("inner");
    inner.execution_mode = Some(maho_agent::types::ToolExecutionMode::Sequential);
    inner.execute = Arc::new(|id, _, _, update| {
        Box::pin(async move {
            assert_eq!(id, "parent/1");
            if let Some(update) = update {
                update(AgentToolResult::text("progress"));
            }
            let mut result = AgentToolResult::text("inner");
            result.usage = Some(maho_ai::types::Usage {
                context_usage: None,
                input: 7,
                total_tokens: 7,
                ..Default::default()
            });
            result
        })
    });
    session.register_tool_definition(test_definition("inner"), empty_source_info(), inner);
    let weak = session.weak_accessor();
    let mut outer = test_tool("outer");
    outer.execute = Arc::new(move |_, _, _, _| {
        let session = weak().expect("live parent session");
        Box::pin(async move {
            session
                .execute_tool("inner", serde_json::json!({}), Default::default())
                .await
                .expect("nested execution");
            AgentToolResult::text("outer")
        })
    });
    session.register_tool_definition(test_definition("outer"), empty_source_info(), outer);
    session.set_active_tools_by_name(vec!["outer".into(), "inner".into()]);
    // When
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("input", Default::default()),
    )
    .await
    .expect("bounded nested turn")
    .expect("prompt");
    // Then
    let results: Vec<_> = session
        .messages()
        .into_iter()
        .filter_map(|message| match message {
            AgentMessage::Llm(maho_ai::types::Message::ToolResult(result)) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1);
    let nested = results[0]
        .nested_calls
        .as_ref()
        .expect("real nested record");
    assert!(nested.complete);
    assert_eq!(nested.calls.len(), 1);
    assert_eq!(nested.calls[0].id, "parent/1");
    assert_eq!(nested.calls[0].name, "inner");
    assert_eq!(
        nested.calls[0].status,
        maho_ai::types::NestedToolCallStatus::Ok
    );
    assert_eq!(results[0].usage.expect("nested usage").input, 7);
    let nested_events: Vec<_> = lock(&events)
        .iter()
        .filter_map(|event| match event {
            maho_agent::types::AgentEvent::ToolExecutionStart {
                tool_call_id,
                parent_tool_call_id: Some(parent),
                ..
            } => Some(("start", tool_call_id.clone(), parent.clone())),
            maho_agent::types::AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                parent_tool_call_id: Some(parent),
                ..
            } => Some(("update", tool_call_id.clone(), parent.clone())),
            maho_agent::types::AgentEvent::ToolExecutionEnd {
                tool_call_id,
                parent_tool_call_id: Some(parent),
                ..
            } => Some(("end", tool_call_id.clone(), parent.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        nested_events,
        vec![
            ("start", "parent/1".into(), "parent".into()),
            ("update", "parent/1".into(), "parent".into()),
            ("end", "parent/1".into(), "parent".into())
        ]
    );
    let persisted = session
        .with_session_manager(|manager| manager.entries())
        .into_iter()
        .find(|entry| entry["message"]["toolCallId"] == "parent")
        .expect("persisted parent");
    assert_eq!(
        persisted["message"]["nestedCalls"],
        serde_json::to_value(nested).expect("nested JSON")
    );
    session
        .rebuild_session_context()
        .expect("restore transcript");
    assert!(session.messages().iter().any(|message| matches!(message,
        AgentMessage::Llm(maho_ai::types::Message::ToolResult(result)) if result.nested_calls.as_ref() == Some(nested))));
    session.dispose().await;
}

#[tokio::test]
async fn nested_ids_stay_unique_after_the_caller_record_is_taken() {
    let assistant = maho_ai::providers::faux::faux_assistant_message("idle", Default::default());
    let session = retry_session(vec![assistant], 0);
    session.register_tool_definition(
        test_definition("echo"),
        empty_source_info(),
        test_tool("echo"),
    );
    session.set_active_tools_by_name(vec!["echo".to_owned()]);
    let signal = maho_ext_api::AbortSignal::default();
    let first = session
        .execute_nested_tool_call("call", "echo", serde_json::json!({}), signal.clone())
        .await
        .expect("first nested");
    assert_eq!(first.tool_call.id, "call/1");
    lock(&session.inner.nested_host_calls).remove("call");
    let late = session
        .execute_nested_tool_call("call", "echo", serde_json::json!({}), signal)
        .await
        .expect("late nested");
    assert_eq!(late.tool_call.id, "call/2");
    session.dispose().await;
}

#[tokio::test]
async fn native_provider_tool_calls_dispatch_call_and_result_hooks() {
    let mut assistant = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![maho_ai::types::ContentBlock::ToolCall(
        maho_ai::types::ToolCall {
            id: "call".to_owned(),
            name: "echo".to_owned(),
            arguments: Map::new(),
            ..Default::default()
        },
    )];
    let session = retry_session(
        vec![
            assistant,
            maho_ai::providers::faux::faux_assistant_message("done", Default::default()),
        ],
        0,
    );
    session.register_tool_definition(
        test_definition("echo"),
        empty_source_info(),
        test_tool("echo"),
    );
    session.set_active_tools_by_name(vec!["echo".to_owned()]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:hooks>",
        session.cwd().into(),
        Default::default(),
    );
    for kind in [
        maho_ext_api::EventKind::Context,
        maho_ext_api::EventKind::ToolCall,
        maho_ext_api::EventKind::ToolResult,
    ] {
        let seen = seen.clone();
        let session = Arc::downgrade(&session.inner);
        extension.handlers.insert(
            kind,
            vec![Arc::new(move |event, _| {
                let seen = seen.clone();
                let session = AgentSession {
                    inner: session.upgrade().expect("live callback session"),
                };
                Box::pin(async move {
                    assert!(session.has_extension_handlers(kind).await);
                    lock(&seen).push(kind);
                    if let maho_ext_api::ExtensionEvent::ToolResult(_) = event {
                        Ok(maho_ext_api::EventResult::ToolResult(
                            maho_ext_api::ToolResultEventResult {
                                content: Some(vec![maho_tools::definition::ToolContent::text(
                                    "rewritten",
                                )]),
                                ..Default::default()
                            },
                        ))
                    } else {
                        Ok(maho_ext_api::EventResult::None)
                    }
                })
            })],
        );
    }
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let prompt = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("input", Default::default()),
    )
    .await;
    let messages = session.messages();
    session.dispose().await;
    prompt
        .expect("bounded reentrant provider callbacks")
        .expect("prompt");
    assert_eq!(
        *lock(&seen),
        [
            maho_ext_api::EventKind::Context,
            maho_ext_api::EventKind::ToolCall,
            maho_ext_api::EventKind::ToolResult,
            maho_ext_api::EventKind::Context
        ]
    );
    let result = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::Llm(maho_ai::types::Message::ToolResult(result)) => Some(result),
            _ => None,
        })
        .expect("tool result");
    assert_eq!(
        maho_ai::utils::text::content_text(&result.content, ""),
        "rewritten"
    );
}

#[tokio::test]
async fn agent_loop_resolves_registered_search_tool_on_first_call() {
    let mut assistant = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![maho_ai::types::ContentBlock::ToolCall(
        maho_ai::types::ToolCall {
            id: "lazy-call".to_owned(),
            name: "mcp_fake_echo".to_owned(),
            arguments: Map::new(),
            ..Default::default()
        },
    )];
    let session = retry_session(
        vec![
            assistant,
            maho_ai::providers::faux::faux_assistant_message("done", Default::default()),
        ],
        0,
    );
    let mut definition = test_definition("mcp_fake_echo");
    definition.exposure = Some(ToolExposure::Search);
    definition.allow_lazy_activation = Some(true);
    let mut tool = test_tool("mcp_fake_echo");
    tool.execute =
        Arc::new(|_, _, _, _| Box::pin(async { AgentToolResult::text("mcp_fake_echo") }));
    session.register_tool_definition(definition, empty_source_info(), tool);
    assert!(
        !session
            .get_active_tool_names()
            .iter()
            .any(|name| name == "mcp_fake_echo")
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("input", Default::default()),
    )
    .await
    .expect("bounded lazy tool turn")
    .expect("prompt");
    let messages = session.messages();
    let result = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::Llm(maho_ai::types::Message::ToolResult(result)) => Some(result),
            _ => None,
        })
        .expect("first-call tool result");
    assert_eq!(
        maho_ai::utils::text::content_text(&result.content, ""),
        "mcp_fake_echo"
    );
    assert!(
        session
            .get_active_tool_names()
            .iter()
            .any(|name| name == "mcp_fake_echo")
    );
    session.dispose().await;
}

#[tokio::test]
async fn after_tool_call_without_runner_converts_bmp_and_preserves_result_metadata() {
    use base64::Engine;

    let bmp = {
        let mut bytes = vec![0; 58];
        bytes[0..2].copy_from_slice(b"BM");
        bytes[2..6].copy_from_slice(&58_u32.to_le_bytes());
        bytes[10..14].copy_from_slice(&54_u32.to_le_bytes());
        bytes[14..18].copy_from_slice(&40_u32.to_le_bytes());
        bytes[18..22].copy_from_slice(&1_i32.to_le_bytes());
        bytes[22..26].copy_from_slice(&1_i32.to_le_bytes());
        bytes[26..28].copy_from_slice(&1_u16.to_le_bytes());
        bytes[28..30].copy_from_slice(&24_u16.to_le_bytes());
        bytes[34..38].copy_from_slice(&4_u32.to_le_bytes());
        bytes[56] = 0xff;
        bytes
    };
    let mut assistant = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![maho_ai::types::ContentBlock::ToolCall(
        maho_ai::types::ToolCall {
            id: "image-call".to_owned(),
            name: "image_result".to_owned(),
            arguments: Map::new(),
            ..Default::default()
        },
    )];
    let session = retry_session(
        vec![
            assistant,
            maho_ai::providers::faux::faux_assistant_message("done", Default::default()),
        ],
        0,
    );
    session.register_tool_definition(
        test_definition("image_result"),
        empty_source_info(),
        test_tool("image_result"),
    );
    session.set_active_tools_by_name(vec!["image_result".to_owned()]);
    let mut tool = test_tool("image_result");
    tool.execute = Arc::new(move |_, _, _, _| {
        let data = base64::engine::general_purpose::STANDARD.encode(&bmp);
        Box::pin(async move {
            let mut result = AgentToolResult::text("tool output");
            result.content = vec![maho_ai::types::ContentBlock::Image(
                maho_ai::types::ImageContent {
                    data,
                    mime_type: "image/bmp".to_owned(),
                },
            )];
            result.details = serde_json::json!({"source":"tool"});
            result.is_error = Some(true);
            result.usage = Some(maho_ai::types::Usage {
                input: 7,
                output: 3,
                ..Default::default()
            });
            result
        })
    });
    session.register_tool_definition(test_definition("image_result"), empty_source_info(), tool);
    session.set_active_tools_by_name(vec!["image_result".to_owned()]);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("input", Default::default()),
    )
    .await
    .expect("bounded tool turn")
    .expect("prompt");
    let result = session
        .messages()
        .iter()
        .find_map(|message| match message {
            AgentMessage::Llm(maho_ai::types::Message::ToolResult(result)) => Some(result.clone()),
            _ => None,
        })
        .expect("tool result");
    session.dispose().await;
    assert_eq!(result.details, Some(serde_json::json!({"source":"tool"})));
    assert!(result.is_error);
    assert_eq!(
        result.usage,
        Some(maho_ai::types::Usage {
            input: 7,
            output: 3,
            ..Default::default()
        })
    );
    assert!(
        matches!(&result.content[0], maho_ai::types::ContentBlock::Image(image) if image.mime_type == "image/png")
    );
}

#[tokio::test]
async fn after_tool_call_without_runner_resizes_oversized_png_only_when_enabled() {
    use base64::Engine;
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&2001_u32.to_be_bytes());
    ihdr.extend_from_slice(&1_u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
    let raw = std::iter::once(0)
        .chain(std::iter::repeat_n(0_u8, 2001))
        .collect::<Vec<_>>();
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&raw).expect("write image fixture");
    let compressed = encoder.finish().expect("finish image fixture");
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let png_chunk = |kind: &[u8; 4], body: &[u8]| {
        let mut chunk = Vec::with_capacity(body.len() + 12);
        chunk.extend_from_slice(&(body.len() as u32).to_be_bytes());
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(body);
        let mut crc = !0_u32;
        for byte in kind.iter().chain(body) {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0_u32.wrapping_sub(crc & 1));
            }
        }
        chunk.extend_from_slice(&(!crc).to_be_bytes());
        chunk
    };
    png.extend(png_chunk(b"IHDR", &ihdr));
    png.extend(png_chunk(b"IDAT", &compressed));
    png.extend(png_chunk(b"IEND", &[]));
    let image_data = base64::engine::general_purpose::STANDARD.encode(png);
    for auto_resize in [false, true] {
        let image_data = image_data.clone();
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message("", Default::default());
        assistant.stop_reason = StopReason::ToolUse;
        assistant.content = vec![maho_ai::types::ContentBlock::ToolCall(
            maho_ai::types::ToolCall {
                id: "text-image-call".to_owned(),
                name: "text_image_result".to_owned(),
                arguments: Map::new(),
                ..Default::default()
            },
        )];
        let session = retry_session(
            vec![
                assistant,
                maho_ai::providers::faux::faux_assistant_message("done", Default::default()),
            ],
            0,
        );
        session
            .with_settings_manager_mut(|manager| {
                manager.set(
                    crate::settings_manager::SettingsScope::Global,
                    &serde_json::from_value(
                        serde_json::json!({"images":{"autoResize":auto_resize}}),
                    )
                    .expect("settings"),
                )
            })
            .expect("save settings");
        let mut tool = test_tool("text_image_result");
        tool.execute = Arc::new(move |_, _, _, _| {
            let image_data = image_data.clone();
            Box::pin(async move {
                let mut result = AgentToolResult::text("unchanged text");
                result.content.push(maho_ai::types::ContentBlock::Image(
                    maho_ai::types::ImageContent {
                        data: image_data,
                        mime_type: "image/png".to_owned(),
                    },
                ));
                result
            })
        });
        session.register_tool_definition(
            test_definition("text_image_result"),
            empty_source_info(),
            tool,
        );
        session.set_active_tools_by_name(vec!["text_image_result".to_owned()]);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.prompt("input", Default::default()),
        )
        .await
        .expect("bounded tool turn")
        .expect("prompt");
        let result = session
            .messages()
            .iter()
            .find_map(|message| match message {
                AgentMessage::Llm(maho_ai::types::Message::ToolResult(result)) => {
                    Some(result.clone())
                }
                _ => None,
            })
            .expect("tool result");
        session.dispose().await;
        assert!(
            matches!(&result.content[0], maho_ai::types::ContentBlock::Text(text) if text.text == "unchanged text")
        );
        assert!(
            matches!(&result.content[1], maho_ai::types::ContentBlock::Image(image) if image.mime_type == "image/png")
        );
        let maho_ai::types::ContentBlock::Image(image) = &result.content[1] else {
            panic!("image block");
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .expect("PNG base64");
        let width = u32::from_be_bytes(bytes[16..20].try_into().expect("width"));
        let height = u32::from_be_bytes(bytes[20..24].try_into().expect("height"));
        if auto_resize {
            assert!(
                width < 2001 && height <= 1,
                "oversized image must be resized"
            );
        } else {
            assert_eq!((width, height), (2001, 1));
        }
    }
}

#[tokio::test]
async fn prompt_admission_receipt_precedes_provider_completion() {
    use std::{future::Future, task::Poll};
    let session = retry_session(Vec::new(), 0);
    session.agent.set_stream_function(Arc::new(|_, _, _| {
        maho_ai::utils::event_stream::create_assistant_message_event_stream()
    }));
    let receipts = Arc::new(Mutex::new(Vec::new()));
    let observed = receipts.clone();
    let mut prompt = Box::pin(session.prompt(
        "input",
        PromptOptions {
            prompt_admitted: Some(Arc::new(move |disposition| {
                lock(&observed).push(disposition)
            })),
            session_title_prompt: Some(SessionTitlePrompt::Disabled),
            ..Default::default()
        },
    ));
    let pending =
        std::future::poll_fn(|cx| Poll::Ready(prompt.as_mut().poll(cx).is_pending())).await;
    let admitted = lock(&receipts).clone();
    drop(prompt);
    session.dispose().await;
    assert!(pending, "provider response remains pending");
    assert_eq!(admitted, [PromptDisposition::Started]);
}

type SeenInput = (
    maho_ext_api::InputSource,
    Option<maho_ext_api::StreamingBehavior>,
    String,
);

/// Installs an `input` handler that takes session-control text (`handled`) or lets it through, and returns what it
/// saw plus a channel that receives once per `input_disposition` event.
async fn answer_session_control_inputs(
    session: &AgentSession,
    handled: bool,
) -> (
    Arc<Mutex<Vec<SeenInput>>>,
    tokio::sync::mpsc::UnboundedReceiver<()>,
) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let (settled, settled_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:session-control-offer>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::Input,
        vec![Arc::new(move |event, _| {
            let recorded = recorded.clone();
            Box::pin(async move {
                let mut result = maho_ext_api::InputEventResult::Continue;
                if let maho_ext_api::ExtensionEvent::Input(input) = event
                    && input.source == maho_ext_api::InputSource::SessionControl
                {
                    lock(&recorded).push((
                        input.source,
                        input.streaming_behavior,
                        input.text.clone(),
                    ));
                    if handled {
                        result = maho_ext_api::InputEventResult::Handled;
                    }
                }
                Ok(maho_ext_api::EventResult::Input(result))
            })
        })],
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::InputDisposition,
        vec![Arc::new(move |event, _| {
            // Only the offer's own outcome: the prompt that opened the run reports `Started` first.
            if matches!(
                event,
                maho_ext_api::ExtensionEvent::InputDisposition {
                    disposition: maho_ext_api::InputDisposition::Queued,
                    ..
                }
            ) {
                let _ = settled.send(());
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(session),
        ))
        .await;
    (seen, settled_rx)
}

/// How many session-control deliveries still wait for the turn to end, wherever admission stored them.
fn waiting_deliveries(session: &AgentSession) -> Vec<String> {
    let mut waiting: Vec<String> = session
        .state()
        .pending_custom_messages
        .iter()
        .filter_map(custom_delivery_id)
        .collect();
    for queue in [
        maho_agent::types::PendingQueue::Steering,
        maho_agent::types::PendingQueue::FollowUp,
    ] {
        waiting.extend(
            session
                .agent
                .queued_messages(queue)
                .iter()
                .filter_map(queued_delivery_id),
        );
    }
    waiting
}

fn pending_provider_session() -> AgentSession {
    let session = retry_session(Vec::new(), 0);
    session.agent.set_stream_function(Arc::new(|_, _, _| {
        maho_ai::utils::event_stream::create_assistant_message_event_stream()
    }));
    session
}

#[tokio::test]
async fn a_delivery_admitted_while_a_question_waits_is_taken_as_its_answer() {
    use std::{future::Future, task::Poll};
    let session = pending_provider_session();
    let (seen, _dispositions) = answer_session_control_inputs(&session, true).await;
    let mut prompt = Box::pin(session.prompt(
        "input",
        PromptOptions {
            session_title_prompt: Some(SessionTitlePrompt::Disabled),
            ..Default::default()
        },
    ));
    let pending =
        std::future::poll_fn(|cx| Poll::Ready(prompt.as_mut().poll(cx).is_pending())).await;
    assert!(
        pending && session.is_streaming(),
        "a run waits on its provider"
    );
    let retire_reader =
        maho_ext_api::register_blocking_question_reader(&session.session_id(), Arc::new(|| true));
    let (emitted, mut emitted_rx) = tokio::sync::mpsc::unbounded_channel();
    let _subscription = session
        .external_admission
        .on_emitted(Arc::new(move |id: &str| {
            let _ = emitted.send(id.to_owned());
        }));
    let mut input = json!({"delivery_id":"ctl-1","text":"answer it","deliverAs":"steer"});
    input["expected_turn_id"] = json!(session.external_admission.turn_epoch());
    let admitted = session
        .admit_external_message(&input, &json!({}))
        .expect("admit");
    assert_eq!(admitted["kind"], "steered");
    assert_eq!(waiting_deliveries(&session), ["ctl-1"]);
    // Custody opens a ticket for the delivery and stamps it on the stored message, as the queue path does.
    let ticket = session
        .with_work_obligations(|registry| {
            let token = registry.open(
                "delivery:ctl-1",
                crate::work_custody_record::ObligationKind::Background,
                None,
            );
            token.ticket(registry)
        })
        .expect("ticket");
    {
        let mut state = session.state();
        let stored = state
            .pending_custom_messages
            .first_mut()
            .expect("the delivery waits among the pending custom messages");
        stored.details.as_mut().expect("delivery details")["ticketId"] = json!(ticket);
    }
    let settled = tokio::time::timeout(std::time::Duration::from_secs(5), emitted_rx.recv())
        .await
        .expect("the handled delivery settles");
    assert_eq!(settled.as_deref(), Some("ctl-1"));
    assert_eq!(
        *lock(&seen),
        vec![(
            maho_ext_api::InputSource::SessionControl,
            Some(maho_ext_api::StreamingBehavior::Steer),
            "answer it".to_owned()
        )]
    );
    assert!(
        waiting_deliveries(&session).is_empty(),
        "an answer is not also a steer"
    );
    assert!(!session.external_admission.holds_queued("ctl-1"));
    assert!(matches!(
        session.with_work_obligations(|registry| registry.admission(&ticket)),
        crate::work_obligations::TicketAdmission::Closed
    ));
    drop(prompt);
    retire_reader();
    session.dispose().await;
}

#[tokio::test]
async fn an_unhandled_delivery_returns_to_the_place_it_left() {
    use std::{future::Future, task::Poll};
    let session = pending_provider_session();
    let (seen, mut dispositions) = answer_session_control_inputs(&session, false).await;
    let mut prompt = Box::pin(session.prompt(
        "input",
        PromptOptions {
            session_title_prompt: Some(SessionTitlePrompt::Disabled),
            ..Default::default()
        },
    ));
    let pending =
        std::future::poll_fn(|cx| Poll::Ready(prompt.as_mut().poll(cx).is_pending())).await;
    assert!(
        pending && session.is_streaming(),
        "a run waits on its provider"
    );
    // Only the first delivery is admitted while a question waits, so only it is offered; the second must keep
    // its place behind it.
    let question_waits = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let reading = question_waits.clone();
    let retire_reader = maho_ext_api::register_blocking_question_reader(
        &session.session_id(),
        Arc::new(move || reading.load(Ordering::SeqCst)),
    );
    for (id, text) in [("ctl-2", "first"), ("ctl-3", "second")] {
        let mut input = json!({"delivery_id":id,"text":text,"deliverAs":"steer"});
        input["expected_turn_id"] = json!(session.external_admission.turn_epoch());
        let admitted = session
            .admit_external_message(&input, &json!({}))
            .expect("admit");
        assert_eq!(admitted["kind"], "steered");
        question_waits.store(false, Ordering::SeqCst);
    }
    assert_eq!(waiting_deliveries(&session), ["ctl-2", "ctl-3"]);
    tokio::time::timeout(std::time::Duration::from_secs(5), dispositions.recv())
        .await
        .expect("the unhandled delivery is reported queued");
    assert_eq!(
        *lock(&seen),
        vec![(
            maho_ext_api::InputSource::SessionControl,
            Some(maho_ext_api::StreamingBehavior::Steer),
            "first".to_owned()
        )]
    );
    assert_eq!(
        waiting_deliveries(&session),
        ["ctl-2", "ctl-3"],
        "the offered delivery is back in front of the one admitted after it"
    );
    assert!(session.external_admission.holds_queued("ctl-2"));
    assert!(session.external_admission.holds_queued("ctl-3"));
    drop(prompt);
    retire_reader();
    session.dispose().await;
}

#[tokio::test]
async fn queued_prompt_admission_receipt_settles_once_without_provider_completion() {
    let session = retry_session(Vec::new(), 0);
    session.state().prompt_start_pending = true;
    let receipts = Arc::new(Mutex::new(Vec::new()));
    let observed = receipts.clone();
    let result = session
        .prompt(
            "queued",
            PromptOptions {
                streaming_behavior: Some(StreamingBehavior::FollowUp),
                prompt_admitted: Some(Arc::new(move |disposition| {
                    lock(&observed).push(disposition)
                })),
                ..Default::default()
            },
        )
        .await;
    session.state().prompt_start_pending = false;
    session.dispose().await;
    assert_eq!(result, Ok(PromptDisposition::Queued));
    assert_eq!(*lock(&receipts), [PromptDisposition::Queued]);
}

#[tokio::test]
async fn handled_prompt_admission_receipt_settles_once_after_input_handler() {
    let session = retry_session(Vec::new(), 0);
    let receipts = Arc::new(Mutex::new(Vec::new()));
    let handler_receipts = receipts.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:handled>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::Input,
        vec![Arc::new(move |_, _| {
            assert!(lock(&handler_receipts).is_empty());
            Box::pin(async {
                Ok(maho_ext_api::EventResult::Input(
                    maho_ext_api::InputEventResult::Handled,
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let observed = receipts.clone();
    let result = session
        .prompt(
            "handled",
            PromptOptions {
                prompt_admitted: Some(Arc::new(move |disposition| {
                    lock(&observed).push(disposition)
                })),
                ..Default::default()
            },
        )
        .await;
    session.dispose().await;
    assert_eq!(result, Ok(PromptDisposition::Handled));
    assert_eq!(*lock(&receipts), [PromptDisposition::Handled]);
}

#[tokio::test]
async fn rejected_and_cancelled_prompt_never_publish_success_admission() {
    let session = retry_session(Vec::new(), 0);
    let receipts = Arc::new(Mutex::new(Vec::new()));
    let mut model = session.model();
    model.context_window = 128;
    session.agent.set_model(model);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"reserveTokens":0,"reserveScalingEnabled":false}),
        )]))
    });
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:reject>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![Arc::new(|_, _| {
            Box::pin(async {
                Ok(maho_ext_api::EventResult::BeforeAgentStart(
                    maho_ext_api::BeforeAgentStartEventResult {
                        system_prompt_parts: None,
                        message: Some(maho_ext_api::CustomMessage {
                            custom_type: "admission-fixture".into(),
                            content: vec![maho_tools::definition::ToolContent::text(
                                "large input ".repeat(200),
                            )],
                            display: true,
                            details: None,
                        }),
                        system_prompt: None,
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    clear_request_prefix(&session);
    let observed = receipts.clone();
    let rejected = session
        .prompt(
            "rejected",
            PromptOptions {
                prompt_admitted: Some(Arc::new(move |disposition| {
                    lock(&observed).push(disposition)
                })),
                ..Default::default()
            },
        )
        .await;
    let controller = maho_ai::utils::abort::AbortController::new();
    controller.abort(None);
    let observed = receipts.clone();
    let cancelled = session
        .prompt(
            "cancelled",
            PromptOptions {
                signal: Some(controller.signal()),
                prompt_admitted: Some(Arc::new(move |disposition| {
                    lock(&observed).push(disposition)
                })),
                ..Default::default()
            },
        )
        .await;
    session.dispose().await;
    assert_eq!(
        rejected,
        Err("Compaction required before provider request".into())
    );
    assert_eq!(cancelled, Err("Prompt cancelled".into()));
    assert!(lock(&receipts).is_empty());
}

#[tokio::test]
async fn failed_provider_tool_preflight_blocks_executor() {
    let mut assistant = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![maho_ai::types::ContentBlock::ToolCall(
        maho_ai::types::ToolCall {
            id: "call".to_owned(),
            name: "echo".to_owned(),
            arguments: Map::new(),
            ..Default::default()
        },
    )];
    let session = retry_session(
        vec![
            assistant,
            maho_ai::providers::faux::faux_assistant_message("done", Default::default()),
        ],
        0,
    );
    let calls = Arc::new(AtomicU64::new(0));
    let captured = calls.clone();
    let mut tool = test_tool("echo");
    tool.execute = Arc::new(move |_, _, _, _| {
        captured.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { AgentToolResult::text("unexpected") })
    });
    session.register_tool_definition(test_definition("echo"), empty_source_info(), tool);
    session.set_active_tools_by_name(vec!["echo".to_owned()]);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:failure>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::ToolCall,
        vec![Arc::new(|_, _| {
            Box::pin(async { Err("hook refused".into()) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("input", Default::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("prompt");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let messages = session.messages();
    let result = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::Llm(maho_ai::types::Message::ToolResult(result)) => Some(result),
            _ => None,
        })
        .expect("blocked tool result");
    assert!(result.is_error);
    assert!(maho_ai::utils::text::content_text(&result.content, "").contains("hook refused"));
}

#[tokio::test]
async fn registered_direct_tool_consumes_private_monitor_approval_once() {
    let session = retry_session(Vec::new(), 0);
    let observed = Arc::new(Mutex::new(None));
    let captured = observed.clone();
    let actions = session.extension_context_actions();
    let mut tool = test_tool("monitor_fixture");
    tool.execute = Arc::new(move |id, input, _, _| {
        let actions = actions.clone();
        let captured = captured.clone();
        Box::pin(async move {
            let parent = actions
                .take_approved_monitor_parent(&id, &input)
                .expect("execution take");
            assert_eq!(
                actions
                    .take_approved_monitor_parent(&id, &input)
                    .expect("second take"),
                None
            );
            *lock(&captured) = parent;
            AgentToolResult::text("registered execution")
        })
    });
    session.register_tool_definition(
        test_definition("monitor_fixture"),
        empty_source_info(),
        tool,
    );
    session.set_active_tools_by_name(vec!["monitor_fixture".into()]);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:monitor-admission>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::ToolCall,
        vec![Arc::new(|event, context| {
            let maho_ext_api::ExtensionEvent::ToolCall(event) = event else {
                panic!("tool call");
            };
            context
                .set_approved_monitor_parent(
                    &event.tool_call_id,
                    &event.input,
                    std::path::Path::new("/approved"),
                )
                .expect("preflight attachment");
            assert!(
                context
                    .take_approved_monitor_parent(&event.tool_call_id, &event.input)
                    .is_err()
            );
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let result = session
        .execute_tool("monitor_fixture", serde_json::json!({}), Default::default())
        .await;
    session.dispose().await;
    assert!(result.is_ok());
    assert_eq!(
        *lock(&observed),
        Some(std::path::PathBuf::from("/approved"))
    );
    assert!(
        session
            .extension_context_actions()
            .take_approved_monitor_parent("any", &serde_json::json!({}))
            .is_err()
    );
}

#[tokio::test]
async fn registered_non_monitor_tool_receives_valid_input_rewritten_by_hook() {
    let session = retry_session(Vec::new(), 0);
    let observed = Arc::new(Mutex::new(None));
    let captured = observed.clone();
    let actions = session.extension_context_actions();
    let mut tool = test_tool("rewrite_fixture");
    tool.tool.parameters = serde_json::json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]});
    tool.execute = Arc::new(move |id, input, _, _| {
        assert!(actions.take_approved_monitor_parent(&id, &input).is_err());
        *lock(&captured) = Some(input);
        Box::pin(async { AgentToolResult::text("rewritten execution") })
    });
    session.register_tool_definition(
        test_definition("rewrite_fixture"),
        empty_source_info(),
        tool,
    );
    session.set_active_tools_by_name(vec!["rewrite_fixture".into()]);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:rewrite>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::ToolCall,
        vec![Arc::new(|event, _| {
            let maho_ext_api::ExtensionEvent::ToolCall(event) = event else {
                panic!("tool call");
            };
            event.input["value"] = "changed".into();
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let result = session
        .execute_tool(
            "rewrite_fixture",
            serde_json::json!({"value":"original"}),
            Default::default(),
        )
        .await;
    assert!(
        session
            .extension_context_actions()
            .take_approved_monitor_parent("no-scope", &serde_json::json!({}))
            .is_err()
    );
    session.dispose().await;
    assert!(
        result.is_ok(),
        "unrelated tool rewriting must not require monitor identity: {result:?}"
    );
    assert_eq!(
        *lock(&observed),
        Some(serde_json::json!({"value":"changed"}))
    );
}

#[tokio::test]
async fn monitor_approval_retires_on_same_cwd_runtime_invalidation() {
    let session = retry_session(Vec::new(), 0);
    let actions = session.extension_context_actions();
    let input = serde_json::json!({});
    let invocation = monitor_invocation::Invocation::new(
        Arc::as_ptr(&session.inner) as usize,
        session.monitor_generation.load(Ordering::SeqCst),
        "id".into(),
        "monitor".into(),
        input.clone(),
        session.cwd().into(),
    );
    let retirement = monitor_invocation::Retirement(invocation.clone());
    monitor_invocation::CURRENT
        .scope(invocation.clone(), async {
            actions
                .set_approved_monitor_parent("id", &input, std::path::Path::new("/approved"))
                .expect("attachment");
            invocation.admit("monitor", &input).expect("admission");
            session.invalidate_extension_runtime().await;
            assert!(actions.take_approved_monitor_parent("id", &input).is_err());
            assert!(
                actions
                    .set_approved_monitor_parent("id", &input, std::path::Path::new("/late"))
                    .is_err()
            );
        })
        .await;
    drop(retirement);
    session.dispose().await;
}

#[tokio::test]
async fn cancellation_during_monitor_preflight_prevents_executor_admission() {
    let session = retry_session(Vec::new(), 0);
    let calls = Arc::new(AtomicU64::new(0));
    let executed = calls.clone();
    let mut tool = test_tool("monitor_fixture");
    tool.execute = Arc::new(move |_, _, _, _| {
        executed.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { AgentToolResult::text("unexpected") })
    });
    session.register_tool_definition(
        test_definition("monitor_fixture"),
        empty_source_info(),
        tool,
    );
    session.set_active_tools_by_name(vec!["monitor_fixture".into()]);
    let (entered, entry) = tokio::sync::oneshot::channel();
    let entered = Arc::new(Mutex::new(Some(entered)));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:cancel-preflight>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::ToolCall,
        vec![Arc::new(move |event, context| {
            let maho_ext_api::ExtensionEvent::ToolCall(event) = event else {
                panic!("tool call");
            };
            context
                .set_approved_monitor_parent(
                    &event.tool_call_id,
                    &event.input,
                    std::path::Path::new("/approved"),
                )
                .expect("attachment");
            let entered = entered.clone();
            Box::pin(async move {
                lock(&entered)
                    .take()
                    .expect("one hook")
                    .send(())
                    .expect("entry observer");
                std::future::pending::<
                    Result<maho_ext_api::EventResult, maho_ext_api::ExtensionFailure>,
                >()
                .await
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let controller = maho_ai::utils::abort::AbortController::new();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            session.execute_tool(
                "monitor_fixture",
                serde_json::json!({}),
                ExecuteToolOptions {
                    signal: Some(controller.signal()),
                    ..Default::default()
                }
            ),
            async {
                entry.await.expect("hook entered");
                controller.abort(None);
            }
        )
        .0
    })
    .await;
    session.dispose().await;
    assert!(result.expect("bounded preflight cancellation").is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn direct_monitor_cancellation_drops_pending_execution_and_retires_scope() {
    let session = retry_session(Vec::new(), 0);
    let (entered, entry) = tokio::sync::oneshot::channel();
    let entered = Arc::new(Mutex::new(Some(entered)));
    let retained = Arc::new(Mutex::new(None));
    let captured = retained.clone();
    let mut tool = test_tool("monitor_fixture");
    tool.execute = Arc::new(move |id, input, _, _| {
        let entered = entered.clone();
        let captured = captured.clone();
        Box::pin(async move {
            *lock(&captured) = Some((monitor_invocation::CURRENT.with(Arc::clone), id, input));
            lock(&entered)
                .take()
                .expect("one execution")
                .send(())
                .expect("entry observer");
            std::future::pending::<AgentToolResult>().await
        })
    });
    session.register_tool_definition(
        test_definition("monitor_fixture"),
        empty_source_info(),
        tool,
    );
    session.set_active_tools_by_name(vec!["monitor_fixture".into()]);
    let controller = maho_ai::utils::abort::AbortController::new();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            session.execute_tool(
                "monitor_fixture",
                serde_json::json!({}),
                ExecuteToolOptions {
                    signal: Some(controller.signal()),
                    ..Default::default()
                }
            ),
            async {
                entry.await.expect("execution entered");
                controller.abort(None);
            }
        )
        .0
    })
    .await;
    session.dispose().await;
    assert!(result.expect("bounded cancelled execution").is_err());
    let (invocation, id, input) = lock(&retained).take().expect("retained scope");
    assert!(
        invocation
            .take(&id, &input, std::path::Path::new(&session.cwd()))
            .is_err()
    );
}

#[tokio::test]
async fn dropping_direct_monitor_execution_retires_its_approval() {
    let session = retry_session(Vec::new(), 0);
    let (entered, entry) = tokio::sync::oneshot::channel();
    let entered = Arc::new(Mutex::new(Some(entered)));
    let retained = Arc::new(Mutex::new(None));
    let captured = retained.clone();
    let mut tool = test_tool("monitor_fixture");
    tool.execute = Arc::new(move |id, input, _, _| {
        let captured = captured.clone();
        let entered = entered.clone();
        Box::pin(async move {
            *lock(&captured) = Some((monitor_invocation::CURRENT.with(Arc::clone), id, input));
            lock(&entered)
                .take()
                .expect("single executor")
                .send(())
                .expect("entry observer");
            std::future::pending::<AgentToolResult>().await
        })
    });
    session.register_tool_definition(
        test_definition("monitor_fixture"),
        empty_source_info(),
        tool,
    );
    session.set_active_tools_by_name(vec!["monitor_fixture".into()]);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:monitor-drop>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::ToolCall,
        vec![Arc::new(|event, context| {
            let maho_ext_api::ExtensionEvent::ToolCall(event) = event else {
                panic!("tool call");
            };
            context
                .set_approved_monitor_parent(
                    &event.tool_call_id,
                    &event.input,
                    std::path::Path::new("/approved"),
                )
                .expect("preflight approval");
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let mut execution = Box::pin(session.execute_tool(
        "monitor_fixture",
        serde_json::json!({}),
        Default::default(),
    ));
    let admission = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            result = entry => result.map_err(|error| error.to_string()),
            result = &mut execution => Err(format!("executor unexpectedly settled: {result:?}")),
        }
    })
    .await;
    let observed = lock(&retained).take();
    drop(execution);
    let retired_on_drop = observed.as_ref().map(|(invocation, id, input)| {
        invocation
            .take(id, input, std::path::Path::new(&session.cwd()))
            .is_err()
    });
    session.dispose().await;
    admission
        .expect("bounded executor entry")
        .expect("executor entry before settlement");
    assert_eq!(
        retired_on_drop,
        Some(true),
        "caller drop must retire before session disposal"
    );
    let (invocation, id, input) = observed.expect("direct executor entered");
    assert!(
        invocation
            .take(&id, &input, std::path::Path::new(&session.cwd()))
            .is_err()
    );
    assert!(monitor_invocation::CURRENT.try_with(|_| ()).is_err());
}

#[tokio::test]
async fn registered_monitor_attachment_does_not_survive_later_block_or_cancel() {
    for cancelled in [false, true] {
        let session = retry_session(Vec::new(), 0);
        let calls = Arc::new(AtomicU64::new(0));
        let executed = calls.clone();
        let mut tool = test_tool("monitor_fixture");
        tool.execute = Arc::new(move |_, _, _, _| {
            executed.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { AgentToolResult::text("unexpected") })
        });
        session.register_tool_definition(
            test_definition("monitor_fixture"),
            empty_source_info(),
            tool,
        );
        session.set_active_tools_by_name(vec!["monitor_fixture".into()]);
        let controller = maho_ai::utils::abort::AbortController::new();
        let abort = controller.clone();
        let retained = Arc::new(Mutex::new(None));
        let captured = retained.clone();
        let mut extension = maho_ext_api::LoadedExtension::new(
            "<inline:monitor-block>",
            session.cwd().into(),
            Default::default(),
        );
        extension.handlers.insert(
            maho_ext_api::EventKind::ToolCall,
            vec![Arc::new(move |event, context| {
                let maho_ext_api::ExtensionEvent::ToolCall(event) = event else {
                    panic!("tool call");
                };
                context
                    .set_approved_monitor_parent(
                        &event.tool_call_id,
                        &event.input,
                        std::path::Path::new("/approved"),
                    )
                    .expect("attachment");
                *lock(&captured) = Some((
                    monitor_invocation::CURRENT.with(Arc::clone),
                    event.tool_call_id.clone(),
                    event.input.clone(),
                ));
                if cancelled {
                    abort.abort(None);
                }
                Box::pin(async move {
                    Ok(maho_ext_api::EventResult::ToolCall(
                        maho_ext_api::ToolCallEventResult {
                            block: Some(!cancelled),
                            reason: Some("later admission refused".into()),
                            terminate: None,
                        },
                    ))
                })
            })],
        );
        session
            .set_extension_runner(maho_ext_host::ExtensionRunner::new(
                vec![extension],
                Default::default(),
                Default::default(),
                test_extension_context(&session),
            ))
            .await;
        let result = session
            .execute_tool(
                "monitor_fixture",
                serde_json::json!({}),
                ExecuteToolOptions {
                    signal: Some(controller.signal()),
                    ..Default::default()
                },
            )
            .await;
        let (invocation, id, input) = lock(&retained).take().expect("captured private scope");
        session.dispose().await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(
            invocation
                .take(&id, &input, std::path::Path::new(&session.cwd()))
                .is_err()
        );
    }
}

#[tokio::test]
async fn session_context_entry_ids_stamp_projected_messages_only() {
    let session = test_session();
    let entry = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"root","timestamp":0}))
    });
    session.rebuild_session_context().expect("context");
    let mut messages = session.messages();
    messages.push(AgentMessage::Llm(maho_ai::types::Message::User(
        maho_ai::types::UserMessage {
            client_message_id: None,
            content: maho_ai::types::UserContent::Text("live".into()),
            timestamp: 1,
        },
    )));
    assert_eq!(
        session.session_context_entry_ids(&messages),
        vec![entry["id"].as_str().map(str::to_owned), None]
    );
}

#[tokio::test]
async fn tree_preparation_hook_observes_navigation_abort() {
    let session = test_session();
    let root = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"root","timestamp":0}))
    });
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"branch","timestamp":1}))
    });
    session.rebuild_session_context().expect("context");
    let leaf = session.with_session_manager(|manager| manager.leaf_id().map(str::to_owned));
    let messages = session.messages();
    let (started, entered) = tokio::sync::oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:tree-abort>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeTree,
        vec![Arc::new(move |event, _| {
            let started = started.clone();
            Box::pin(async move {
                let maho_ext_api::ExtensionEvent::SessionBeforeTree { signal, .. } = event else {
                    panic!("tree event");
                };
                lock(&started)
                    .take()
                    .expect("single hook invocation")
                    .send(())
                    .expect("observer");
                signal.cancelled().await;
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        cancel: Some(true),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            session.navigate_tree(root["id"].as_str().expect("root"), Default::default()),
            async {
                entered.await.expect("hook started");
                session.abort_branch_summary();
            }
        )
    })
    .await
    .expect("bounded navigation cancellation");
    assert!(result.expect("navigation").cancelled);
    assert_eq!(
        session.with_session_manager(|manager| manager.leaf_id().map(str::to_owned)),
        leaf
    );
    assert_eq!(session.messages(), messages);
    assert!(!session.is_compacting());
}

#[tokio::test]
async fn resource_discovery_follows_startup_and_reload_with_builtin_scope() {
    let session = test_session();
    let dir = tempfile::tempdir().expect("directory");
    let prompt = dir.path().join("from-extension.md");
    std::fs::write(
        &prompt,
        "---\ndescription: extension prompt\n---\noriginal $1",
    )
    .expect("prompt fixture");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<builtin:resources>",
        session.cwd().into(),
        maho_ext_api::SourceInfo {
            scope: maho_ext_api::SourceScope::System,
            ..Default::default()
        },
    );
    let started = seen.clone();
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |event, _| {
            if let maho_ext_api::ExtensionEvent::SessionStart(event) = event {
                lock(&started).push((maho_ext_api::EventKind::SessionStart, event.reason));
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    let discovered = seen.clone();
    let path = prompt.to_string_lossy().into_owned();
    extension.handlers.insert(
        maho_ext_api::EventKind::ResourcesDiscover,
        vec![Arc::new(move |event, _| {
            let path = path.clone();
            if let maho_ext_api::ExtensionEvent::ResourcesDiscover(event) = event {
                lock(&discovered).push((maho_ext_api::EventKind::ResourcesDiscover, event.reason));
            }
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::ResourcesDiscover(
                    maho_ext_api::ResourcesDiscoverResult {
                        prompt_paths: vec![path.into()],
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    let retained_extension = extension.clone();
    let mut runner = maho_ext_host::ExtensionRunner::new(
        vec![extension],
        Default::default(),
        Default::default(),
        test_extension_context(&session),
    );
    runner.set_runtime_factory(Arc::new(move |context| {
        let extension = retained_extension.clone();
        Box::pin(async move {
            Ok(maho_ext_host::ExtensionRunner::new(
                vec![extension],
                Default::default(),
                Default::default(),
                context,
            ))
        })
    }));
    session.set_extension_runner(runner).await;
    session.bind_extensions(Default::default()).await;
    assert_eq!(
        session.prompt_templates()[0].source_info.scope,
        crate::source_info::SourceScope::System
    );
    assert_eq!(
        session
            .expand_input("/from-extension input", true)
            .expect("expansion"),
        "original input"
    );
    std::fs::write(
        &prompt,
        "---\ndescription: extension prompt\n---\nreloaded $1",
    )
    .expect("updated fixture");
    session.reload().await.expect("reload");
    assert_eq!(
        session
            .expand_input("/from-extension input", true)
            .expect("reloaded expansion"),
        "reloaded input"
    );
    assert_eq!(
        *lock(&seen),
        [
            (
                maho_ext_api::EventKind::SessionStart,
                maho_ext_api::SessionReason::Startup
            ),
            (
                maho_ext_api::EventKind::ResourcesDiscover,
                maho_ext_api::SessionReason::Startup
            ),
            (
                maho_ext_api::EventKind::SessionStart,
                maho_ext_api::SessionReason::Reload
            ),
            (
                maho_ext_api::EventKind::ResourcesDiscover,
                maho_ext_api::SessionReason::Reload
            ),
        ]
    );
}

#[tokio::test]
async fn switch_rebinds_cwd_resources_and_refuses_a_missing_cwd() {
    let dir = crate::test_support::isolated_tempdir();
    let mut cwds = Vec::new();
    for name in ["first", "second"] {
        let skill = dir
            .path()
            .join(name)
            .join(crate::config::config_dir_name())
            .join("skills")
            .join(format!("{name}-skill"));
        std::fs::create_dir_all(&skill).expect("skill dir");
        std::fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: {name}-skill\ndescription: {name}\n---\nbody"),
        )
        .expect("skill");
        cwds.push(dir.path().join(name).to_string_lossy().into_owned());
    }
    let model = serde_json::from_value(serde_json::json!({
        "id":"fixture","name":"fixture","api":"faux","provider":"faux","baseUrl":"",
        "reasoning":false,"input":[],"contextWindow":128000,"maxTokens":4096,
        "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}
    }))
    .expect("model");
    let session = crate::sdk::create_agent_session(crate::sdk::CreateAgentSessionOptions {
        cwd: Some(cwds[0].clone()),
        agent_dir: Some(dir.path().join("agent").to_string_lossy().into_owned()),
        model: Some(model),
        session_manager: Some(SessionManager::in_memory(&cwds[0], None, None)),
        tools: Some(Vec::new()),
        ..Default::default()
    })
    .await
    .expect("session")
    .session;
    // Only this test's fixture skills, each with its project scope: host user skills are outside it.
    let skill_names = |session: &AgentSession| {
        session
            .loaded_skills()
            .expect("skills")
            .skills
            .into_iter()
            .filter(|skill| ["first-skill", "second-skill"].contains(&skill.name.as_str()))
            .map(|skill| (skill.name, skill.source_info.scope))
            .collect::<Vec<_>>()
    };
    let project = |name: &str| vec![(name.to_owned(), crate::source_info::SourceScope::Project)];
    assert_eq!(skill_names(&session), project("first-skill"));
    let header = |id: &str, cwd: &str| {
        format!(
            "{}\n",
            serde_json::json!({"type":"session","version":3,"id":id,"timestamp":"2026-01-01T00:00:00Z","cwd":cwd})
        )
    };
    let gone = dir.path().join("gone").to_string_lossy().into_owned();
    let missing = dir.path().join("missing.jsonl");
    std::fs::write(&missing, header("missing-cwd", &gone)).expect("missing header");
    let failure = session
        .switch_session_with_cwd_coded(&missing.to_string_lossy(), None)
        .await
        .expect_err("missing cwd");
    assert_eq!(
        failure.missing_cwd.expect("typed error").issue.session_cwd,
        gone
    );
    assert_eq!(session.cwd(), cwds[0]);
    let target = dir.path().join("second.jsonl");
    std::fs::write(&target, header("second-cwd", &cwds[1])).expect("second header");
    assert!(
        session
            .switch_session(&target.to_string_lossy())
            .await
            .expect("switch")
    );
    assert_eq!(session.cwd(), cwds[1]);
    assert_eq!(skill_names(&session), project("second-skill"));
    session.dispose().await;
}

type AskedPrompts = Arc<Mutex<Vec<(String, Vec<String>)>>>;

/// A UI whose `select` answers with a fixed label and records each prompt it was shown.
struct AnsweringUi {
    answer: Option<&'static str>,
    asked: AskedPrompts,
}
impl maho_ext_api::ExtensionUi for AnsweringUi {
    fn select<'a>(
        &'a self,
        title: &'a str,
        options: &'a [String],
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, Option<String>> {
        lock(&self.asked).push((title.to_owned(), options.to_vec()));
        let answer = self.answer.map(str::to_owned);
        Box::pin(async move { answer })
    }
    fn confirm<'a>(
        &'a self,
        title: &'a str,
        message: &'a str,
        options: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, bool> {
        TestExtensionUi.confirm(title, message, options)
    }
    fn input<'a>(
        &'a self,
        title: &'a str,
        placeholder: Option<&'a str>,
        options: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, Option<String>> {
        TestExtensionUi.input(title, placeholder, options)
    }
    fn notify(&self, _: &str, _: maho_ext_api::NotificationType) {}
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
        factory: maho_ext_api::ComponentFactory,
        options: maho_ext_api::CustomUiOptions,
    ) -> maho_ext_api::ExtensionFuture<'_, Value> {
        TestExtensionUi.custom(factory, options)
    }
    fn theme(&self) -> maho_ext_api::Theme {
        Default::default()
    }
}

/// Two projects under a fixture-owned temp root: `trusted` (saved "trust") where the session starts, and
/// `other` with a project skill and no decision, plus a stored session of `other` to switch into.
struct SwitchTrustFixture {
    _dir: tempfile::TempDir,
    agent_dir: String,
    start: String,
    other: String,
    other_session: String,
    session: AgentSession,
}

async fn switch_trust_fixture() -> SwitchTrustFixture {
    let dir = crate::test_support::isolated_tempdir();
    let agent_dir = dir.path().join("agent").to_string_lossy().into_owned();
    let start = dir.path().join("start");
    std::fs::create_dir_all(&start).expect("start dir");
    let other = dir.path().join("other");
    let skill = other
        .join(crate::config::config_dir_name())
        .join("skills")
        .join("other-skill");
    std::fs::create_dir_all(&skill).expect("skill dir");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: other-skill\ndescription: probe\n---\nbody",
    )
    .expect("skill");
    // A bundled script makes the skill project code that waits for trust; one that is only instruction text loads in
    // an untrusted project too (senpi#8324).
    std::fs::write(skill.join("probe.sh"), "echo probe\n").expect("skill script");
    let start = start.to_string_lossy().into_owned();
    let other = other.to_string_lossy().into_owned();
    let other_session = dir.path().join("other.jsonl");
    std::fs::write(
        &other_session,
        format!(
            "{}\n",
            serde_json::json!({"type":"session","version":3,"id":"other-trust","timestamp":"2026-01-01T00:00:00Z","cwd":other})
        ),
    )
    .expect("other session");
    let model = serde_json::from_value(serde_json::json!({
        "id":"fixture","name":"fixture","api":"faux","provider":"faux","baseUrl":"",
        "reasoning":false,"input":[],"contextWindow":128000,"maxTokens":4096,
        "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}
    }))
    .expect("model");
    let session = crate::sdk::create_agent_session(crate::sdk::CreateAgentSessionOptions {
        cwd: Some(start.clone()),
        agent_dir: Some(agent_dir.clone()),
        model: Some(model),
        session_manager: Some(SessionManager::in_memory(&start, None, None)),
        tools: Some(Vec::new()),
        ..Default::default()
    })
    .await
    .expect("session")
    .session;
    session.load_resources().await.expect("resources");
    SwitchTrustFixture {
        _dir: dir,
        agent_dir,
        start,
        other,
        other_session: other_session.to_string_lossy().into_owned(),
        session,
    }
}

impl SwitchTrustFixture {
    fn bind_ui(&self, answer: Option<&'static str>) -> AskedPrompts {
        let asked = Arc::new(Mutex::new(Vec::new()));
        self.session.state().extension_ui_context = Some(Arc::new(AnsweringUi {
            answer,
            asked: asked.clone(),
        }));
        asked
    }

    async fn switch_into_other(&self) {
        assert!(
            self.session
                .switch_session(&self.other_session)
                .await
                .expect("switch")
        );
        assert_eq!(self.session.cwd(), self.other);
    }

    fn trusted(&self) -> bool {
        self.session
            .with_settings_manager(|settings| settings.is_project_trusted())
    }

    fn has_other_skill(&self) -> bool {
        self.session.loaded_skills().is_some_and(|loaded| {
            loaded
                .skills
                .iter()
                .any(|skill| skill.name == "other-skill")
        })
    }

    fn store(&self) -> crate::trust_manager::ProjectTrustStore {
        crate::trust_manager::ProjectTrustStore::new(&self.agent_dir)
    }

    async fn refresh_trust(&self) -> bool {
        let actions = self.session.extension_context_actions();
        maho_ext_api::ExtensionContextActions::refresh_project_trust(actions.as_ref())
            .await
            .expect("fresh trust read")
    }
}

// senpi interactive `switchSession({ projectTrustContextFactory })`: a project nothing decided is asked with
// the launch prompt's text and choices; a session-only answer trusts it for this host only (cache), and its
// project code loads.
#[tokio::test]
async fn a_switch_into_an_undecided_project_asks_and_applies_the_answer() {
    let fixture = switch_trust_fixture().await;
    let cache: crate::agent_session_runtime::ProjectTrustCache = Arc::default();
    fixture
        .session
        .set_switch_project_trust(Some(SwitchProjectTrust {
            cache: Some(cache.clone()),
            prompt: true,
            ..Default::default()
        }));
    let asked = fixture.bind_ui(Some("Trust (this session only)"));

    fixture.switch_into_other().await;

    let asked = lock(&asked).clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(
        asked[0].0,
        crate::project_trust::format_project_trust_prompt(&fixture.other)
    );
    let expected: Vec<String> =
        crate::trust_manager::get_project_trust_options(&fixture.other, true)
            .into_iter()
            .map(|option| option.label)
            .collect();
    assert_eq!(asked[0].1, expected);
    assert!(fixture.trusted());
    assert!(fixture.has_other_skill());
    assert_eq!(lock(&cache).get(&fixture.other).copied(), Some(true));
    assert_eq!(fixture.store().get(&fixture.other), Ok(None));
    fixture.session.dispose().await;
}

#[tokio::test]
async fn a_saved_answer_to_the_switch_prompt_is_written_to_the_trust_store() {
    let fixture = switch_trust_fixture().await;
    fixture
        .session
        .set_switch_project_trust(Some(SwitchProjectTrust {
            prompt: true,
            ..Default::default()
        }));
    fixture.bind_ui(Some("Do not trust"));

    fixture.switch_into_other().await;

    assert!(!fixture.trusted());
    assert!(!fixture.has_other_skill());
    assert_eq!(fixture.store().get(&fixture.other), Ok(Some(false)));
    fixture.session.dispose().await;
}

#[tokio::test]
async fn a_cached_decision_is_applied_without_asking() {
    let fixture = switch_trust_fixture().await;
    let cache: crate::agent_session_runtime::ProjectTrustCache = Arc::default();
    lock(&cache).insert(fixture.other.clone(), true);
    fixture
        .session
        .set_switch_project_trust(Some(SwitchProjectTrust {
            cache: Some(cache),
            prompt: true,
            ..Default::default()
        }));
    let asked = fixture.bind_ui(Some("Do not trust"));

    fixture.switch_into_other().await;

    assert!(lock(&asked).is_empty());
    assert!(fixture.trusted());
    assert!(fixture.has_other_skill());
    fixture.session.dispose().await;
}

// senpi `createServices` opens the switched-into project's trust folder: after a switch the trust is read fresh for
// that project, so a "Do not trust" saved for it withdraws the trust and one saved for the project left does not.
#[tokio::test]
async fn after_a_switch_the_trust_is_read_fresh_for_the_switched_into_project() {
    let fixture = switch_trust_fixture().await;
    let cache: crate::agent_session_runtime::ProjectTrustCache = Arc::default();
    lock(&cache).insert(fixture.other.clone(), true);
    fixture
        .session
        .set_switch_project_trust(Some(SwitchProjectTrust {
            cache: Some(cache),
            ..Default::default()
        }));
    fixture.switch_into_other().await;

    fixture
        .store()
        .set(&fixture.start, Some(false))
        .expect("save Do not trust for the project left");
    let after_the_left_project = fixture.refresh_trust().await;
    fixture
        .store()
        .set(&fixture.other, Some(false))
        .expect("save Do not trust for the current project");
    let after_the_current_project = fixture.refresh_trust().await;

    assert_eq!(
        (after_the_left_project, after_the_current_project),
        (true, false)
    );
    fixture.session.dispose().await;
}

#[tokio::test]
async fn a_headless_switch_into_an_undecided_project_stays_untrusted() {
    let fixture = switch_trust_fixture().await;
    // The host would allow a prompt, but the session has no UI to ask through.
    fixture
        .session
        .set_switch_project_trust(Some(SwitchProjectTrust {
            prompt: true,
            ..Default::default()
        }));
    assert!(fixture.session.state().extension_ui_context.is_none());

    fixture.switch_into_other().await;

    assert!(!fixture.trusted());
    assert!(!fixture.has_other_skill());
    assert_eq!(fixture.store().get(&fixture.other), Ok(None));
    fixture.session.dispose().await;
}

// senpi 243828491f (`fullAccessTrust || savedProjectTrust === true`): a folder with nothing gated is no longer trusted by
// default, so on a switch a "Do not trust" saved for it wins over Full access there too.
#[tokio::test]
async fn a_switch_under_full_access_into_a_clean_folder_saved_do_not_trust_stays_untrusted() {
    let fixture = switch_trust_fixture().await;
    std::fs::remove_dir_all(
        std::path::Path::new(&fixture.other).join(crate::config::config_dir_name()),
    )
    .expect("clean folder");
    fixture.session.with_settings_manager_mut(|settings| {
        settings
            .set(
                crate::settings_manager::SettingsScope::Global,
                &serde_json::from_value(serde_json::json!({"permissionPreset": "full-access"}))
                    .expect("settings"),
            )
            .expect("save settings")
    });
    fixture
        .store()
        .set(&fixture.other, Some(false))
        .expect("save Do not trust");
    fixture
        .session
        .set_switch_project_trust(Some(SwitchProjectTrust::default()));

    fixture.switch_into_other().await;

    assert!(!fixture.trusted());
    fixture.session.dispose().await;
}

// senpi `shouldResolveProjectTrust` ignores the saved decision: the extension `project_trust` event runs first,
// so an extension that answers "no" beats a saved "trust". In the interactive mode the handlers get the
// session's UI (senpi `projectTrustContextFactory`, `hasUI: true`).
#[tokio::test]
async fn the_extension_event_runs_before_a_saved_trust_decision() {
    let fixture = switch_trust_fixture().await;
    fixture
        .store()
        .set(&fixture.other, Some(true))
        .expect("save trust");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let resolver: crate::agent_session_runtime::ProjectTrustResolver = Arc::new(
        move |cwd: String, _: Option<String>, ui: Option<Arc<dyn ExtensionUi>>| {
            lock(&seen).push((cwd, ui.is_some()));
            Box::pin(async {
                crate::agent_session_runtime::ResolvedProjectTrust {
                    trusted: false,
                    decided: true,
                    ..Default::default()
                }
            }) as crate::agent_session_runtime::ProjectTrustResolution
        },
    );
    fixture
        .session
        .set_switch_project_trust(Some(SwitchProjectTrust {
            resolver: Some(resolver),
            prompt: true,
            ..Default::default()
        }));
    let asked = fixture.bind_ui(Some("Trust"));

    fixture.switch_into_other().await;

    assert_eq!(*lock(&calls), [(fixture.other.clone(), true)]);
    assert!(lock(&asked).is_empty());
    assert!(!fixture.trusted());
    assert!(!fixture.has_other_skill());
    fixture.session.dispose().await;
}

#[tokio::test]
async fn the_host_resolution_decides_before_the_prompt() {
    let fixture = switch_trust_fixture().await;
    let resolver: crate::agent_session_runtime::ProjectTrustResolver =
        Arc::new(|_: String, _: Option<String>, _| {
            Box::pin(async {
                crate::agent_session_runtime::ResolvedProjectTrust {
                    trusted: true,
                    decided: true,
                    ..Default::default()
                }
            }) as crate::agent_session_runtime::ProjectTrustResolution
        });
    fixture
        .session
        .set_switch_project_trust(Some(SwitchProjectTrust {
            resolver: Some(resolver),
            prompt: true,
            ..Default::default()
        }));
    let asked = fixture.bind_ui(Some("Do not trust"));

    fixture.switch_into_other().await;

    assert!(lock(&asked).is_empty());
    assert!(fixture.trusted());
    assert!(fixture.has_other_skill());
    fixture.session.dispose().await;
}

#[tokio::test]
async fn exact_tree_resume_retains_hook_metadata_off_conversation_tail() {
    let session = test_session();
    let root = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"root","timestamp":0}))
    });
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"branch","timestamp":1}))
    });
    session.rebuild_session_context().expect("context");
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:tree-metadata>",
        session.cwd().into(),
        Default::default(),
    );
    let captured = session.clone();
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionTree,
        vec![Arc::new(move |_, _| {
            captured.with_session_manager_mut(|manager| {
                manager.append_custom("tree-metadata", Some(serde_json::json!({"retained":true})))
            });
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session
        .navigate_tree(
            root["id"].as_str().expect("root"),
            TreeNavigationOptions {
                intent: Some(TreeNavigationIntent::Resume),
                ..Default::default()
            },
        )
        .await
        .expect("resume");
    assert_eq!(
        session.with_session_manager(|manager| manager.leaf_id().map(str::to_owned)),
        root["id"].as_str().map(str::to_owned)
    );
    assert_eq!(session.messages().len(), 1);
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .iter()
            .any(|entry| entry["customType"] == "tree-metadata")
    );
}

#[test]
fn eval_helper_calls_use_the_argument_name_the_tool_takes() {
    assert_eq!(eval_helper_call("bash"), "tool.bash({ command: \"...\" })");
    assert_eq!(
        eval_helper_call("grep"),
        "tool.grep({ pattern: \"...\", path: \"...\" })"
    );
    assert_eq!(
        eval_helper_call("workflow"),
        "tool.workflow({ action: \"...\" })"
    );
    assert_eq!(
        eval_helper_call("monitor"),
        "tool.monitor({ description: \"...\", command: \"...\", filter: \"...\" })"
    );
    assert_eq!(eval_helper_call("read"), "tool.read({ ... })");
}

#[test]
fn watchdog_message_notes_the_stream_start_guard() {
    assert!(
        provider_retry_watchdog_abort_message(Some(30_000), None)
            .contains("stream-start guard disabled")
    );
    assert!(
        provider_retry_watchdog_abort_message(Some(30_000), Some(5_000))
            .contains("stream-start guard: 5000ms")
    );
}

#[test]
fn every_rejection_cause_has_a_message() {
    for cause in [
        CompactionRejectionCause::WouldOverflow,
        CompactionRejectionCause::CancelledByExtension,
        CompactionRejectionCause::ExternalOwner,
        CompactionRejectionCause::CircuitBreaker,
        CompactionRejectionCause::PerTurnCap,
        CompactionRejectionCause::StaleRevision,
        CompactionRejectionCause::TransientFailure,
    ] {
        assert!(describe_compaction_rejection(cause).starts_with("Compaction rejected"));
    }
}

#[test]
fn fast_mode_promotes_the_effective_tier() {
    assert_eq!(resolve_effective_service_tier(None, false), None);
    assert_eq!(
        resolve_effective_service_tier(Some(ServiceTier::Flex), false),
        Some(ServiceTier::Flex)
    );
    assert_eq!(
        resolve_effective_service_tier(None, true),
        Some(ServiceTier::Priority)
    );
}

#[test]
fn a_scoped_entry_tier_wins_over_the_model_preference() {
    let mut model = test_model();
    model.service_tier = Some(ServiceTierPreference::Flex);
    assert_eq!(
        resolve_service_tier(&model, Some(ServiceTier::Priority)),
        Some(ServiceTier::Priority)
    );
    assert_eq!(resolve_service_tier(&model, None), Some(ServiceTier::Flex));
}

#[test]
fn a_null_header_value_is_dropped() {
    let headers: ProviderHeaders = [
        ("Authorization".to_owned(), Some("Bearer x".to_owned())),
        ("X-Deleted".to_owned(), None),
    ]
    .into_iter()
    .collect();
    let filtered = without_deleted_headers(Some(headers)).expect("headers");
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        filtered.get("Authorization").map(String::as_str),
        Some("Bearer x")
    );
}

fn stub_agent() -> Agent {
    let stream_fn: maho_agent::types::StreamFn =
        Arc::new(|_, _, _| maho_ai::types::AssistantMessageEventStream::assistant());
    Agent::new(maho_agent::AgentOptions {
        stream_fn: Some(stream_fn),
        ..Default::default()
    })
}

/// Summaries run through `agent.streamFunction`; route it to the session's model runtime.
fn route_agent_stream_to_model_runtime(session: &AgentSession) {
    let runtime = session.model_runtime().clone();
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            runtime.stream_simple(model, context, options.map(|options| options.simple))
        }));
}

/// senpi test/suite/harness.ts:150-175: a session whose faux provider carries a configured key, so
/// `checkAuth` admits model switches (agent-session.ts:5148).
fn keyed_test_session() -> AgentSession {
    let session = test_session_with_stream_function(false);
    let mut runtime = session.model_runtime().clone();
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("configured faux provider");
    session
}

/// senpi#7398/#3944 item 2: a held extension command leaves custody BEFORE it runs, so a release that already ran
/// it never restores it and a newer Stop plus a second release cannot run it twice. The second take finds no held
/// input at all: the command is gone from custody, not merely spent.
#[tokio::test]
async fn a_held_command_that_ran_leaves_custody_before_its_run() {
    let session = test_session();
    let ran = Arc::new(AtomicU64::new(0));
    let counted = ran.clone();
    let observer = session.clone();
    let custody_gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = custody_gone.clone();
    let factory = maho_ext_host::loader::NativeAsyncExtensionFactory {
        path: "held-command-once".into(),
        source_info: empty_source_info(),
        factory: Arc::new(move |api| {
            // The factory is `Fn`, so each call must clone what the inner `move` closure takes (the idiom the
            // neighbouring reload tests use).
            let counted = counted.clone();
            let observer = observer.clone();
            let seen = seen.clone();
            api.register_command(
                "note",
                Some("record a note".into()),
                None,
                Arc::new(move |_, _| {
                    let counted = counted.clone();
                    let observer = observer.clone();
                    let seen = seen.clone();
                    Box::pin(async move {
                        seen.store(observer.held_inputs().is_empty(), Ordering::SeqCst);
                        counted.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })
                }),
            );
            Box::pin(async { Ok(()) })
        }),
    };
    let runner = ExtensionRunner::from_async_factories(
        vec![factory],
        test_extension_context(&session),
        Default::default(),
    )
    .await
    .unwrap();
    session.set_extension_runner(runner).await;

    session
        .hold_input(json!({"inputId":"cmd-1","revision":0,"text":"/note once","prepare":true}))
        .expect("hold the command");
    let (first, first_ids) = session
        .take_held_input_messages()
        .await
        .expect("first release");
    assert!(
        custody_gone.load(Ordering::SeqCst),
        "the command was already out of custody while its handler ran"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 1, "the held command ran once");
    assert!(
        first.is_empty() && first_ids.is_empty(),
        "a command is not handed back as held input: {first_ids:?}"
    );
    assert!(
        session.held_inputs().is_empty(),
        "a command that ran leaves custody, so it cannot be restored"
    );

    // A second release (for example after a newer Stop) finds nothing to run again.
    let (second, second_ids) = session
        .take_held_input_messages()
        .await
        .expect("second release");
    assert!(
        second.is_empty() && second_ids.is_empty(),
        "nothing is left to release: {second_ids:?}"
    );
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "the held command is never run twice"
    );
}

/// senpi#7398/#3944 item 2: a held command whose handler fails left custody all the same. The release that ran it
/// reports the failure as an extension error, and no later release runs the command again.
#[tokio::test]
async fn a_held_command_that_failed_leaves_custody_and_is_not_run_again() {
    let session = test_session();
    let ran = Arc::new(AtomicU64::new(0));
    let counted = ran.clone();
    let factory = maho_ext_host::loader::NativeAsyncExtensionFactory {
        path: "held-command-fails".into(),
        source_info: empty_source_info(),
        factory: Arc::new(move |api| {
            let counted = counted.clone();
            api.register_command(
                "note",
                Some("fail once".into()),
                None,
                Arc::new(move |_, _| {
                    let counted = counted.clone();
                    Box::pin(async move {
                        counted.fetch_add(1, Ordering::SeqCst);
                        Err(maho_ext_api::ExtensionFailure::from("handler refused"))
                    })
                }),
            );
            Box::pin(async { Ok(()) })
        }),
    };
    let runner = ExtensionRunner::from_async_factories(
        vec![factory],
        test_extension_context(&session),
        Default::default(),
    )
    .await
    .unwrap();
    session.set_extension_runner(runner).await;

    session
        .hold_input(json!({"inputId":"cmd-1","revision":0,"text":"/note once","prepare":true}))
        .expect("hold the command");
    session
        .take_held_input_messages()
        .await
        .expect("first release");
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "the failing command ran once"
    );
    assert!(
        session.held_inputs().is_empty(),
        "a command that failed leaves custody too, so nothing restores it"
    );
    session
        .take_held_input_messages()
        .await
        .expect("second release");
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "a failed held command is never run again"
    );
}

#[tokio::test]
async fn held_input_is_prepared_but_not_consumed_before_settlement() {
    let session = test_session();
    session
        .hold_input(json!({"inputId":"held-a","revision":0,"text":"first"}))
        .expect("hold");
    session
        .hold_input(json!({"inputId":"held-b","revision":0,"text":"second"}))
        .expect("hold");
    let (messages, ids) = session.take_held_input_messages().await.expect("prepare");
    assert_eq!(ids, vec!["held-a", "held-b"]);
    assert_eq!(messages.len(), 2);
    assert_eq!(session.held_inputs().len(), 2);
    session.consume_held_inputs(&ids).expect("settle");
    assert!(session.held_inputs().is_empty());
}

#[tokio::test]
async fn before_prompt_messages_land_before_the_prompt_and_others_append() {
    let session = test_session();
    let custom = |custom_type: &str| {
        session_message_from_value(json!({"role":"custom","customType":custom_type,"content":custom_type,"display":false,"timestamp":0}))
            .expect("custom message")
    };
    let ext = |custom_type: &str| maho_ext_api::CustomMessage {
        custom_type: custom_type.into(),
        content: vec![maho_tools::definition::ToolContent::text(custom_type)],
        display: false,
        details: None,
    };
    // Layout built by `prompt`: held inputs, then the prompt, then consumed next-turn messages.
    let mut messages = vec![
        custom("held"),
        make_user_message("prompt", None, None),
        custom("consumed"),
    ];
    session
        .apply_before_agent_start_result(
            &mut messages,
            Some(maho_ext_api::BeforeAgentStartCombinedResult {
                before_prompt_messages: vec![ext("A")],
                messages: vec![ext("B")],
                ..Default::default()
            }),
            1,
        )
        .expect("apply");
    let order = messages
        .iter()
        .map(|message| {
            let value = session_message_to_value(message).expect("value");
            value["customType"]
                .as_str()
                .unwrap_or_else(|| value["role"].as_str().expect("role"))
                .to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(order, ["held", "A", "user", "consumed", "B"]);
}

#[tokio::test]
async fn claimed_held_input_does_not_ride_two_turns() {
    let session = test_session();
    session
        .hold_input(json!({"inputId":"held-a","revision":0,"text":"first"}))
        .expect("hold");
    lock(&session.delivered_held_inputs).push(("held-a".into(), 0));
    let (messages, ids) = session.take_held_input_messages().await.expect("prepare");
    assert!(messages.is_empty());
    assert!(ids.is_empty());
    assert_eq!(session.held_inputs().len(), 1);
}

/// senpi#7104: a peer's guarded resume asks its guard again where the turn carrying held input is finally admitted.
/// A guard that refuses there leaves the input held and unclaimed; without the guard the same turn delivers it.
#[tokio::test]
async fn a_guard_refusing_at_final_admission_keeps_the_held_input_held() {
    let session = retry_session(
        vec![
            maho_ai::providers::faux::faux_assistant_message("done", Default::default()),
            maho_ai::providers::faux::faux_assistant_message("done", Default::default()),
        ],
        0,
    );
    session
        .hold_input(json!({"inputId":"held-a","revision":0,"text":"first"}))
        .expect("hold");
    let manual_continue = || maho_agent::harness::messages::CustomMessage {
        role: "custom".to_owned(),
        custom_type: crate::manual_continue::MANUAL_CONTINUE_CUSTOM_TYPE.to_owned(),
        content: maho_agent::harness::messages::CustomMessageContent::Text(
            crate::manual_continue::MANUAL_CONTINUE_DIRECTIVE.to_owned(),
        ),
        display: false,
        details: None,
        timestamp: 0,
    };
    let refusing: ResumeGuard = Arc::new(|| false);
    {
        let mut state = session.state();
        state.next_held_guard_token += 1;
        let token = state.next_held_guard_token;
        state.held_input_resume_guard = Some((token, refusing));
    }
    let generation = session.user_abort_generation.load(Ordering::SeqCst);
    let delivered = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.trigger_custom_message_turn_with(manual_continue(), None, generation, None),
    )
    .await
    .expect("bounded turn")
    .expect("a refused admission is not an error");
    assert!(
        !delivered,
        "the guard refuses the turn at its final admission"
    );
    assert_eq!(session.held_inputs().len(), 1);
    assert!(lock(&session.delivered_held_inputs).is_empty());
    // The same turn with no guard in the way is admitted and carries the held input.
    session.state().held_input_resume_guard = None;
    let delivered = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.trigger_custom_message_turn_with(manual_continue(), None, generation, None),
    )
    .await
    .expect("bounded turn")
    .expect("turn");
    assert!(delivered, "without the guard the same turn is admitted");
    // Settling the run drains the claim list and consumes what the turn carried: the held input is gone, unlike when
    // the guard refused it.
    assert!(lock(&session.delivered_held_inputs).is_empty());
    assert!(session.held_inputs().is_empty());
    session.dispose().await;
}
#[tokio::test]
async fn concurrent_held_preparations_reserve_each_input_once() {
    let session = test_session();
    session
        .hold_input(json!({"inputId":"one","revision":0,"text":"one"}))
        .expect("hold");
    let (first, second) = tokio::join!(
        session.take_held_input_messages(),
        session.take_held_input_messages()
    );
    let (_, a) = first.expect("first");
    let (_, b) = second.expect("second");
    assert_eq!(a.len() + b.len(), 1);
    let ids = if a.is_empty() { b } else { a };
    drop(HeldInputReservation {
        session: session.clone(),
        ids,
    });
    assert_eq!(
        session
            .take_held_input_messages()
            .await
            .expect("retry")
            .1
            .len(),
        1
    );
}

#[tokio::test]
async fn reentrant_held_command_preparation_does_not_take_sibling_input() {
    let session = test_session();
    session
        .hold_input(json!({"inputId":"one","revision":0,"text":"one"}))
        .expect("hold");
    let (messages, ids) = HELD_COMMAND_SESSION
        .scope(session.session_id(), session.take_held_input_messages())
        .await
        .expect("reentrant");
    assert!(messages.is_empty());
    assert!(ids.is_empty());
    assert_eq!(session.held_inputs().len(), 1);
}

#[test]
fn custom_read_effect_overrides_conservative_barrier_default() {
    let session = test_session();
    let mut definition = test_definition("custom-reader");
    definition.workspace_effect = Some(crate::session_work_barrier::ToolWorkspaceEffect::Read);
    session.register_tool_definition(definition, empty_source_info(), test_tool("custom-reader"));
    assert_eq!(
        session.get_tool_workspace_effect("custom-reader"),
        crate::session_work_barrier::ToolWorkspaceEffect::Read
    );
    assert_eq!(
        session.get_tool_workspace_effect("unregistered"),
        crate::session_work_barrier::ToolWorkspaceEffect::Write
    );
}

#[tokio::test]
async fn invalid_tool_barrier_is_rejected_before_arming() {
    let session = test_session();
    assert!(
        session
            .arm_tool_barrier(crate::session_work_barrier::ToolBarrierSpec {
                id: String::new(),
                deadline_ms: 1
            })
            .is_err()
    );
    assert!(session.tool_barrier.id().is_none());
}

#[tokio::test]
async fn held_input_request_replay_keeps_one_custody_record() {
    let session = test_session();
    let input = json!({"inputId":"request-id","revision":1,"text":"prepared"});
    let first = session.hold_input(input.clone()).expect("first");
    let second = session.hold_input(input).expect("replay");
    assert_eq!(first["entryId"], second["entryId"]);
    assert_eq!(second["duplicate"], true);
    assert_eq!(session.held_inputs().len(), 1);
}

#[tokio::test]
async fn run_resume_cutoff_cannot_release_a_newer_stop_or_another_parent() {
    let session = test_session();
    let run = crate::run_holds::RunRef {
        kind: "task".into(),
        id: "child".into(),
    };
    let receipt = session
        .pause_for_run("parent", 3, run.clone())
        .await
        .unwrap();
    let crate::run_holds::InheritResult::Inherited { child_seq } = receipt else {
        panic!("inherit refused")
    };
    session.with_run_holds(|holds| holds.stamp());
    assert_eq!(
        session.resume_for_run("other", 3, child_seq).await.unwrap(),
        crate::run_holds::ReleaseInheritedResult::WrongParent
    );
    assert_eq!(
        session
            .resume_for_run("parent", 2, child_seq)
            .await
            .unwrap(),
        crate::run_holds::ReleaseInheritedResult::Stale
    );
    assert_eq!(
        session
            .resume_for_run("parent", 3, child_seq)
            .await
            .unwrap(),
        crate::run_holds::ReleaseInheritedResult::Released {
            other_hold_live: true
        }
    );
    assert!(session.paused());
    assert_eq!(
        session
            .resume_for_run("parent", 3, child_seq)
            .await
            .unwrap(),
        crate::run_holds::ReleaseInheritedResult::NotHeld
    );
    let latest = session.pause_for_run("parent", 4, run).await.unwrap();
    let crate::run_holds::InheritResult::Inherited { child_seq } = latest else {
        panic!("inherit refused")
    };
    assert_eq!(
        session
            .resume_for_run("parent", 4, child_seq)
            .await
            .unwrap(),
        crate::run_holds::ReleaseInheritedResult::Released {
            other_hold_live: false
        }
    );
    assert!(!session.paused());
}

fn test_session() -> AgentSession {
    test_session_with_stream_function(true)
}

/// Empties what the next request carries ahead of the transcript (system prompt and tool schemas), for a fixture
/// whose tiny context window measures something else: senpi#3159 counts that prefix when no usage measured it.
fn clear_request_prefix(session: &AgentSession) {
    session.agent.set_system_prompt(String::new());
    session.agent.set_tools(Vec::new());
}

/// A session whose catalog resolves `agreements` (the extension-style command a typo'd `/agreement`
/// suggests) and the prompt template `handoff`. Built through the same `set_prompt_resources` and
/// extension-command seams the loader uses, so the catalog is the production one.
fn session_with_agreements_and_handoff() -> AgentSession {
    let session = test_session();
    session.set_prompt_resources(
        vec![crate::prompt_templates::PromptTemplate {
            name: "handoff".to_owned(),
            description: String::new(),
            argument_hint: None,
            requires_arguments: false,
            content: "hand off".to_owned(),
            source_info: crate::source_info::create_synthetic_source_info(
                "/tmp/handoff.md",
                crate::source_info::SyntheticSourceInfoOptions::default(),
            ),
            file_path: "/tmp/handoff.md".to_owned(),
        }],
        Vec::new(),
    );
    session
        .state()
        .extension_commands
        .push(maho_ext_api::SlashCommandInfo {
            name: "agreements".into(),
            description: Some("List, add, acknowledge, or drop your standing agreements".into()),
            argument_hint: None,
            source_info: None,
        });
    session
}

/// The reported defect: `/agreement` ran a full model turn while the working row spun. A prompt
/// whose name resolves to no command, template, or skill is refused before the model sees it, and
/// the refusal names the close command.
#[tokio::test]
async fn an_unknown_command_is_refused_with_the_close_command_suggested() {
    let session = session_with_agreements_and_handoff();
    let error = session
        .prompt("/agreement", PromptOptions::default())
        .await
        .expect_err("unknown command must be refused");
    assert_eq!(
        error,
        crate::unknown_command::find_unknown_command("/agreement", &session.command_catalog())
            .expect("catalog refuses it")
            .to_string()
    );
    assert_eq!(
        error,
        "Unknown command /agreement. Did you mean /agreements?"
    );
    assert!(
        session.messages().is_empty(),
        "the refused command never reached the model"
    );
}

/// Every shape that must NOT be refused: a resolved command, a template, a path, a prompt typed
/// after leading whitespace, an extension source, and text a client confirmed as a message.
#[tokio::test]
async fn resolvable_commands_paths_and_confirmed_text_are_not_refused() {
    let session = session_with_agreements_and_handoff();
    for text in [
        "/agreements",
        "/handoff",
        "/agreements add --project keep main green",
        "/tmp/a.txt",
    ] {
        assert!(
            session
                .unknown_command_rejection(text, &PromptOptions::default())
                .is_none(),
            "{text} resolves, or is a path rather than a command"
        );
    }
    // The leading-whitespace rule lives at the prompt entry point, which is where senpi checks it:
    // text typed after a space is sent as a message instead of being inspected as a command name.
    // The stub agent cannot run a real turn, so what this proves is that the failure is not the
    // refusal -- a refused command is the only failure that carries the refusal's shape.
    for leading in [" /agreement", "\t/agreement"] {
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.prompt(leading, PromptOptions::default()),
        )
        .await
        .expect("bounded turn");
        if let Err(error) = outcome {
            assert!(
                !crate::unknown_command::is_refusal_message(&error),
                "{leading:?} is sent as text, not refused: {error}"
            );
        }
    }
    // An extension sending command-shaped text is not a person's prompt, so it is never refused.
    assert!(
        session
            .unknown_command_rejection(
                "/agreement",
                &PromptOptions {
                    source: Some(maho_ext_api::InputSource::Extension),
                    ..Default::default()
                },
            )
            .is_none()
    );
    // A client confirming a refusal resends the same text as a message.
    assert!(
        session
            .unknown_command_rejection(
                "/agreement",
                &PromptOptions {
                    unknown_command_as_text: true,
                    ..Default::default()
                },
            )
            .is_none()
    );
}

/// The streaming half of the same defect: senpi rejects before the text joins the queue, so a
/// refused `/name` must never become a queued message that reaches the model after the turn.
#[tokio::test]
async fn a_refused_command_is_rejected_instead_of_queued_while_streaming() {
    let session = session_with_agreements_and_handoff();
    let error = session
        .follow_up(
            "/agreement",
            None,
            QueuedInputOptions {
                from_prompt: true,
                submitted_text: Some("/agreement".to_owned()),
                ..Default::default()
            },
        )
        .await
        .expect_err("queued input refuses an unknown command");
    assert_eq!(
        error,
        "Unknown command /agreement. Did you mean /agreements?"
    );
    assert!(
        native_queued_texts(&session).is_empty(),
        "nothing was queued for the next turn"
    );
    // The same text confirmed as a message is queued normally.
    session
        .follow_up(
            "/agreement",
            None,
            QueuedInputOptions {
                from_prompt: true,
                submitted_text: Some("/agreement".to_owned()),
                unknown_command_as_text: true,
                ..Default::default()
            },
        )
        .await
        .expect("confirmed text queues");
    assert_eq!(native_queued_texts(&session), ["/agreement"]);
}

/// A direct `steer()`/`follow_up()` caller sends text rather than a prompt the session may refuse.
#[tokio::test]
async fn a_direct_steer_caller_is_never_refused() {
    let session = session_with_agreements_and_handoff();
    session
        .steer("/agreement", None, QueuedInputOptions::default())
        .await
        .expect("direct steer queues as text");
    assert_eq!(native_queued_texts(&session), ["/agreement"]);
}

/// The refusal is a command-shaped rejection, so the interactive mode can restore the text and arm
/// the confirmation instead of painting a failed turn.
#[test]
fn the_refusal_is_recognized_as_an_unknown_command_rejection() {
    let session = session_with_agreements_and_handoff();
    let refusal = session
        .unknown_command_rejection("/agreement", &PromptOptions::default())
        .expect("refused")
        .to_string();
    assert!(crate::unknown_command::is_refusal_message(&refusal));
    assert_eq!(
        crate::unknown_command::refusal_message(&format!(
            "{refusal} {}",
            crate::unknown_command::UNKNOWN_COMMAND_CONFIRM_HINT
        )),
        refusal
    );
    // An ordinary failure keeps its own text and is not mistaken for a refusal.
    assert!(!crate::unknown_command::is_refusal_message(
        "No API key found for faux"
    ));
}

struct Recorder(std::sync::Mutex<Vec<String>>);
impl crate::lifecycle_session_binding::LifecycleBindingHost for Recorder {
    fn event(&self, name: &str, _: Value) {
        self.0.lock().unwrap().push(name.to_owned());
    }
    fn facts_failed(&self, _: String) {}
}
/// senpi test/suite/regressions/4149-disposed-binding.test.ts: a disposed binding writes and emits nothing.
#[test]
fn a_disposed_binding_writes_and_emits_nothing() {
    let session = Arc::new(test_session());
    let host = Arc::new(Recorder(std::sync::Mutex::new(Vec::new())));
    let mut binding =
        crate::lifecycle_session_binding::LifecycleSessionBinding::new(session, host.clone());
    binding.start_run();
    binding.dispose();
    binding.start_run();
    binding.idle();
    binding.refresh_facts(Value::Null);
    assert_eq!(*host.0.lock().unwrap(), vec!["start_run".to_owned()]);
    assert!(
        binding
            .consume(&json!({"role":"custom","details":{"ticketId":"t"}}), "r")
            .is_none()
    );
}

struct CustodyProbe(std::sync::Mutex<Vec<(bool, bool)>>);
impl crate::lifecycle_session_binding::LifecycleBindingHost for CustodyProbe {
    fn event(&self, _: &str, _: Value) {}
    fn facts_failed(&self, _: String) {}
    fn mark_interrupted_from_custody(&self, delivered: &dyn Fn(&str) -> bool) {
        self.0
            .lock()
            .unwrap()
            .push((delivered("t1"), delivered("t2")));
    }
}
/// senpi#4204: binding restore asks the controller to mark consumed custody interrupted, once, with the
/// transcript's delivered tickets.
#[tokio::test]
async fn restore_marks_interrupted_from_custody_with_delivered_tickets() {
    let session = Arc::new(test_session());
    session.with_session_manager_mut(|manager| {
        manager.append_custom_message("wake", json!("hi"), false, Some(json!({"ticketId":"t1"})));
    });
    let host = Arc::new(CustodyProbe(std::sync::Mutex::new(Vec::new())));
    let mut binding =
        crate::lifecycle_session_binding::LifecycleSessionBinding::new(session, host.clone());
    binding.restore().await.expect("restore");
    binding.restore().await.expect("second restore is a no-op");
    assert_eq!(*host.0.lock().unwrap(), vec![(true, false)]);
}

fn test_session_with_manager(manager: SessionManager) -> AgentSession {
    let runtime = ModelRuntime::create_sync(crate::model_runtime::CreateModelRuntimeOptions {
        providers: Some(Vec::new()),
        ..Default::default()
    })
    .expect("valid model runtime");
    AgentSession::new(AgentSessionConfig {
        agent: stub_agent(),
        session_manager: manager,
        settings_manager: SettingsManager::from_storage(
            Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: "/tmp".to_owned(),
        agent_dir: Some("/tmp/maho-agent".to_owned()),
        fallback_now: None,
        retry_random: None,
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: BTreeMap::new(),
        custom_tools: Vec::new(),
        model_runtime: Some(runtime),
        model_registry: None,
        uses_default_stream_function: Some(true),
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: None,
    })
    .expect("session")
}

#[test]
fn sdk_extension_context_binds_goal_store_file_to_the_encoded_session_directory_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().to_str().expect("utf8 dir").to_owned();
    let session = test_session_with_manager(SessionManager::create("/workspace", Some(&dir), None));
    let id = session.session_id();
    assert!(!id.is_empty(), "a created session has an id");
    let context = session.extension_context(Arc::new(TestExtensionUi));
    let expected = temp.path().join("extensions/goal").join(format!(
        "{}.json",
        crate::sdk::extension_context::encode_uri_component(&id)
    ));
    assert_eq!(context.goal_store_file.as_deref(), Some(expected.as_path()));
}

fn raw_first_user_text(session: &AgentSession) -> String {
    session
        .agent
        .state()
        .messages()
        .first()
        .map(user_message_text)
        .unwrap_or_default()
}

#[test]
fn excluded_names_and_prefix_patterns_are_withheld_and_recorded() {
    let session = AgentSession::new(AgentSessionConfig {
        agent: stub_agent(),
        session_manager: SessionManager::in_memory("/tmp", None, None),
        settings_manager: SettingsManager::from_storage(
            Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: "/tmp".to_owned(),
        agent_dir: Some("/tmp/maho-agent".to_owned()),
        fallback_now: None,
        retry_random: None,
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: BTreeMap::new(),
        custom_tools: Vec::new(),
        model_runtime: Some(
            ModelRuntime::create_sync(crate::model_runtime::CreateModelRuntimeOptions {
                providers: Some(Vec::new()),
                ..Default::default()
            })
            .expect("valid model runtime"),
        ),
        model_registry: None,
        uses_default_stream_function: Some(true),
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: Some(vec!["bash".to_owned(), "task_*".to_owned()]),
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: None,
    })
    .expect("session");
    for name in ["bash", "task_send", "tasks", "read"] {
        session.register_tool_definition(
            test_definition(name),
            empty_source_info(),
            test_tool(name),
        );
    }
    let registered = session
        .get_all_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        registered,
        BTreeSet::from(["read".to_owned(), "tasks".to_owned()])
    );
    assert_eq!(
        session.withheld_excluded_tool_names(),
        ["bash", "task_send"]
    );
}

fn bash_excluded_session(temp: &tempfile::TempDir) -> AgentSession {
    let cwd = temp.path().to_string_lossy().into_owned();
    AgentSession::new(AgentSessionConfig {
        agent: stub_agent(),
        session_manager: SessionManager::in_memory(&cwd, None, None),
        settings_manager: SettingsManager::from_storage(
            Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: cwd.clone(),
        agent_dir: Some(temp.path().join("agent").to_string_lossy().into_owned()),
        fallback_now: None,
        retry_random: None,
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: BTreeMap::new(),
        custom_tools: Vec::new(),
        model_runtime: Some(
            ModelRuntime::create_sync(crate::model_runtime::CreateModelRuntimeOptions {
                providers: Some(Vec::new()),
                ..Default::default()
            })
            .expect("valid model runtime"),
        ),
        model_registry: None,
        uses_default_stream_function: Some(true),
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: Some(vec!["bash".to_owned()]),
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: None,
    })
    .expect("session")
}

#[tokio::test]
async fn a_restrictive_role_refuses_user_bash_before_any_shell_runs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let session = bash_excluded_session(&temp);
    session.set_user_bash_denied(true);
    let Err(refused) = session
        .execute_user_bash("touch user-bash-ran", None, true, None)
        .await
    else {
        panic!("user bash ran in a restrictive-role session");
    };
    assert!(refused.starts_with("bash_excluded: "), "{refused}");
    assert!(!temp.path().join("user-bash-ran").exists(), "no shell ran");
}

#[tokio::test]
async fn plain_bash_exclusion_keeps_user_bash() {
    let temp = tempfile::tempdir().expect("tempdir");
    let session = bash_excluded_session(&temp);
    let hook_runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:user-bash>",
        session.cwd().into(),
        Default::default(),
    );
    let runs = hook_runs.clone();
    extension.handlers.insert(
        maho_ext_api::EventKind::UserBash,
        vec![Arc::new(move |_, _| {
            runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                Ok(maho_ext_api::EventResult::UserBash {
                    operations: None,
                    result: Some(maho_tools::bash_executor::BashResult {
                        output: "user bash ran".into(),
                        exit_code: Some(0),
                        cancelled: false,
                        truncated: false,
                        full_output_path: None,
                    }),
                })
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    // `--exclude-tools bash` / `tools_exclude=bash` hide bash from the model, not from the user.
    let result = session.execute_user_bash("echo hi", None, true, None).await;
    assert_eq!(
        result.map(|result| result.output),
        Ok("user bash ran".to_owned()),
        "a plain bash exclusion keeps `!cmd`"
    );
    assert_eq!(hook_runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Control: the host's restrictive flag refuses before the user-bash path runs.
    session.set_user_bash_denied(true);
    let Err(refused) = session.execute_user_bash("echo hi", None, true, None).await else {
        panic!("a restrictive role must refuse user bash");
    };
    assert!(refused.starts_with("bash_excluded: "), "{refused}");
    assert_eq!(
        hook_runs.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the refusal precedes the user-bash hook"
    );
    session.dispose().await;
}

#[test]
fn idle_release_tokenizes_spilled_runtime_strings_and_the_next_read_rehydrates_them() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().to_str().expect("utf8 dir").to_owned();
    let session = test_session_with_manager(SessionManager::create("/workspace", Some(&dir), None));
    let large = "x".repeat(40 * 1024);
    session
        .agent
        .set_messages(vec![make_user_message(&large, None, None)]);
    let store = session.with_session_manager(|manager| manager.resident_store().clone());
    store.externalize_string(&large);
    store.spill_resident();
    assert!(store.stats().evicted_count > 0);

    session.release_idle_runtime_messages();
    assert!(
        raw_first_user_text(&session)
            .starts_with(crate::session_resident_store::RESIDENT_STRING_PREFIX)
    );

    assert_eq!(user_message_text(&session.messages()[0]), large);
    assert!(
        raw_first_user_text(&session)
            .starts_with(crate::session_resident_store::RESIDENT_STRING_PREFIX),
        "an idle read must hydrate a view without re-inflating the parked runtime transcript"
    );
    let _ = session.get_context_usage();
    assert!(
        raw_first_user_text(&session)
            .starts_with(crate::session_resident_store::RESIDENT_STRING_PREFIX)
    );

    session.agent_run_active.store(true, Ordering::SeqCst);
    session.hydrate_runtime_messages_for_run();
    assert_eq!(raw_first_user_text(&session), large);
}

#[test]
fn idle_release_keeps_runtime_strings_when_nothing_was_spilled() {
    let session = test_session();
    let large = "y".repeat(40 * 1024);
    session
        .agent
        .set_messages(vec![make_user_message(&large, None, None)]);
    session.release_idle_runtime_messages();
    assert_eq!(raw_first_user_text(&session), large);
}

#[test]
fn park_idle_child_memory_spills_resident_store_and_rehydrates_on_read() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().to_str().expect("utf8 dir").to_owned();
    let mut manager = SessionManager::create("/workspace", Some(&dir), None);
    let large_user = "u".repeat(48 * 1024);
    let large_reply = "a".repeat(24 * 1024);
    manager.append_message(serde_json::json!({
        "role": "user",
        "content": [{ "type": "text", "text": large_user }],
        "timestamp": 1
    }));
    manager.append_message(serde_json::json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": large_reply }],
        "api": "faux",
        "provider": "faux",
        "model": "faux-1",
        "usage": maho_ai::types::Usage::default(),
        "stopReason": "stop",
        "timestamp": 2
    }));
    let session = test_session_with_manager(manager);
    session.rebuild_session_context().expect("rebuild context");
    assert_eq!(session.agent.state().messages().len(), 2);

    session.park_idle_child_memory();

    let stats = session.with_session_manager(|m| m.resident_store_stats());
    assert_eq!(stats.blob_bytes, 0);
    assert!(stats.evicted_count >= 2);
    assert!(session.agent.state().messages().is_empty());
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some(large_reply.as_str())
    );
    let rehydrated = session.messages();
    assert_eq!(rehydrated.len(), 2);
    assert_eq!(user_message_text(&rehydrated[0]), large_user);
}

#[test]
fn idle_release_never_restores_messages_into_a_child_parked_mid_release() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().to_str().expect("utf8 dir").to_owned();
    let mut manager = SessionManager::create("/workspace", Some(&dir), None);
    let large_user = "u".repeat(48 * 1024);
    let large_reply = "a".repeat(24 * 1024);
    manager.append_message(serde_json::json!({
        "role": "user",
        "content": [{ "type": "text", "text": large_user }],
        "timestamp": 1
    }));
    manager.append_message(serde_json::json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": large_reply }],
        "api": "faux",
        "provider": "faux",
        "model": "faux-1",
        "usage": maho_ai::types::Usage::default(),
        "stopReason": "stop",
        "timestamp": 2
    }));
    let session = test_session_with_manager(manager);
    session.rebuild_session_context().expect("rebuild context");
    assert_eq!(session.agent.state().messages().len(), 2);

    // Force a park into the window between the release's transcript read and its commit.
    let parked_mid_release = std::rc::Rc::new(std::cell::Cell::new(false));
    let parker = session.clone();
    let parked_flag = parked_mid_release.clone();
    IDLE_RELEASE_BEFORE_COMMIT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            parker.park_idle_child_memory();
            parked_flag.set(parker.agent.state().messages().is_empty());
        }));
    });

    session.release_idle_runtime_messages();

    assert!(
        parked_mid_release.get(),
        "the park must run inside the release window and clear the runtime messages"
    );
    assert!(
        session.agent.state().messages().is_empty(),
        "a release that read the transcript before a park must not restore it into the parked child"
    );
    let rehydrated = session.messages();
    assert_eq!(rehydrated.len(), 2);
    assert_eq!(user_message_text(&rehydrated[0]), large_user);
}

#[test]
fn sdk_extension_context_omits_the_goal_store_file_without_a_session_directory() {
    let session = test_session();
    let context = session.extension_context(Arc::new(TestExtensionUi));
    assert_eq!(context.goal_store_file, None);
}

fn test_session_with_stream_function(uses_default_stream_function: bool) -> AgentSession {
    let runtime = ModelRuntime::create_sync(crate::model_runtime::CreateModelRuntimeOptions {
        providers: Some(Vec::new()),
        ..Default::default()
    })
    .expect("valid model runtime");
    AgentSession::new(AgentSessionConfig {
        agent: stub_agent(),
        session_manager: SessionManager::in_memory("/tmp", None, None),
        settings_manager: SettingsManager::from_storage(
            Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: "/tmp".to_owned(),
        agent_dir: Some("/tmp/maho-agent".to_owned()),
        fallback_now: None,
        retry_random: None,
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: BTreeMap::new(),
        custom_tools: Vec::new(),
        model_runtime: Some(runtime),
        model_registry: None,
        uses_default_stream_function: Some(uses_default_stream_function),
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: None,
    })
    .expect("session")
}

#[tokio::test]
async fn extension_tool_execution_forwards_partial_updates() {
    use maho_ext_api::ExtensionSessionActions;
    let session = test_session();
    let tool = AgentTool {
        label: "updates".to_owned(),
        prepare_arguments: None,
        replay: None,
        execution_mode: None,
        tool: maho_ai::types::Tool {
            name: "updates".to_owned(),
            description: "updates".to_owned(),
            parameters: serde_json::json!({"type":"object","properties":{}}),
            output_schema: None,
            freeform: None,
            constrained_sampling: None,
        },
        execute: Arc::new(|_, _, _, update| {
            Box::pin(async move {
                update.expect("update callback")(AgentToolResult::text("partial"));
                AgentToolResult::text("complete")
            })
        }),
    };
    session.agent.set_tools(vec![tool]);
    let updates = Arc::new(Mutex::new(Vec::new()));
    let observed = updates.clone();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let result = actions
        .execute_tool(
            "updates",
            serde_json::json!({}),
            maho_ext_api::ExecuteToolOptions {
                on_update: Some(Arc::new(move |result| {
                    observed.lock().unwrap().push(result)
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result, AgentToolResult::text("complete"));
    assert_eq!(
        *updates.lock().unwrap(),
        vec![AgentToolResult::text("partial")]
    );
}

#[test]
fn extension_settings_read_live_configured_values() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    session.agent.set_model(test_model());
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    assert_eq!(actions.get_prompt_cache_goal_backstop_max_seconds(), 270.0);
    session.with_settings_manager_mut(|manager| manager.set(crate::settings_manager::SettingsScope::Global,
        &serde_json::json!({
            "lookAt":{"enabled":false,"models":["faux/faux-1"]},
            "askUser":{"enabled":false,"timeoutMinutes":200},
            "images":{"autoResize":false,"blockImages":true},
            "compaction":{"reserveTokens":100,"keepRecentTokens":200,"modelOverrides":{"faux/faux-1":{"reserveTokens":300,"keepRecentTokens":400}}},
            "promptCache":{"goalBackstopMaxSeconds":99,"keepAlive":{"enabled":true,"maxRequestsPerSession":7,"maxCostUsdPerSession":0.3,"marginSeconds":11}}
        }).as_object().unwrap().clone())).unwrap();
    assert_eq!(
        actions.get_look_at_settings(),
        maho_ext_api::LookAtSettings {
            enabled: false,
            models: Some(vec!["faux/faux-1".to_owned()])
        }
    );
    assert_eq!(
        actions.get_ask_user_settings(),
        maho_ext_api::AskUserSettings {
            enabled: false,
            timeout_minutes: 120.0
        }
    );
    assert_eq!(
        actions.get_image_settings(),
        maho_ext_api::ImageSettings {
            auto_resize: false,
            block_images: true
        }
    );
    assert_eq!(
        actions.get_compaction_settings(),
        maho_ext_api::CompactionSettings {
            enabled: true,
            reserve_tokens: 300,
            keep_recent_tokens: 400
        }
    );
    assert_eq!(actions.get_prompt_cache_goal_backstop_max_seconds(), 99.0);
    assert_eq!(
        actions.get_prompt_cache_keep_alive_settings(),
        maho_ext_api::PromptCacheKeepAliveSettings {
            enabled: true,
            max_requests_per_session: 7,
            max_cost_usd_per_session: 0.3,
            margin_seconds: 11.0,
        }
    );
}

#[tokio::test]
async fn an_unconfigured_provider_refuses_the_request() {
    let session = test_session();
    let error = session
        .get_required_request_auth(&test_model())
        .await
        .expect_err("refused");
    assert!(error.contains("No API key found for faux"), "{error}");
}

#[test]
fn extension_resolved_settings_project_all_fields_and_follow_live_model_and_override() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    session.agent.set_model(test_model());
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([
        ("compaction".into(), serde_json::json!({
            "reserveTokens":101,"keepRecentTokens":202,
            "speculativeEnabled":false,"speculativeFraction":0.31,"speculativeCooldownMs":321.5,
            "restorationEnabled":false,"restorationMaxItems":2.5,"restorationMaxTokensPerItem":11.5,
            "restorationMaxTotalTokens":22.5,"restorationContextRatio":0.21,
            "idleCompactionEnabled":false,"graceBandEnabled":false,"toolAdmissionEnabled":false,
            "reminderEnabled":false,"reserveScalingEnabled":false,"speculativeLeadTokens":12000.5,
            "summarizationMaxDurationMs":45678.5,
            "modelOverrides":{"faux/faux-1":{"reserveTokens":303,"keepRecentTokens":404}}
        })),
    ]))
    });
    let projected = actions
        .get_resolved_compaction_settings()
        .expect("resolved settings");
    assert_eq!(
        projected,
        maho_ext_api::ResolvedCompactionSettings {
            enabled: true,
            reserve_tokens: 303,
            keep_recent_tokens: 404,
            speculative_enabled: false,
            speculative_fraction: 0.31,
            speculative_cooldown_ms: 321.5,
            restoration_enabled: false,
            restoration_max_items: 2.5,
            restoration_max_tokens_per_item: 11.5,
            restoration_max_total_tokens: 22.5,
            restoration_context_ratio: 0.21,
            idle_compaction_enabled: false,
            grace_band_enabled: false,
            tool_admission_enabled: false,
            reminder_enabled: false,
            reserve_scaling_enabled: false,
            speculative_lead_tokens: Some(12000.5),
            summarization_max_duration_ms: Some(45678.5),
        }
    );
    let mut model = test_model();
    model.id = "other".into();
    session.agent.set_model(model);
    let changed = actions
        .get_resolved_compaction_settings()
        .expect("live model settings");
    assert_eq!(
        (changed.reserve_tokens, changed.keep_recent_tokens),
        (101, 202)
    );
    session.set_auto_compaction_enabled(false);
    assert!(
        !actions
            .get_resolved_compaction_settings()
            .expect("live enabled override")
            .enabled
    );
    assert!(!actions.get_compaction_settings().enabled);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".into(),
            serde_json::json!({"reserveTokens":505,"keepRecentTokens":606}),
        )]))
    });
    let revised = actions
        .get_resolved_compaction_settings()
        .expect("live config revision");
    assert_eq!(
        (revised.reserve_tokens, revised.keep_recent_tokens),
        (505, 606)
    );
}

#[tokio::test]
async fn extension_fallback_chain_updates_roundtrip_through_real_settings() {
    use maho_ext_api::ExtensionSessionSettings;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    actions
        .set_fallback_chain("faux-1", &["faux/faux-2".into()])
        .await
        .unwrap();
    assert_eq!(
        actions.get_retry_fallback_settings().chains["faux-1"],
        ["faux/faux-2"]
    );
    actions.remove_fallback_chain("faux-1").await.unwrap();
    assert!(
        !actions
            .get_retry_fallback_settings()
            .chains
            .contains_key("faux-1")
    );
}

#[tokio::test]
async fn extension_model_selection_returns_false_without_configured_auth() {
    use maho_ext_api::ExtensionSessionActions;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    assert!(!actions.set_model(test_model()).await.unwrap());
    assert!(!actions.set_session_model(test_model()).await.unwrap());
    let registry = ExtensionModelRegistryView::new(&session, Default::default());
    assert_eq!(
        maho_ext_api::ModelRegistry::get_all(&registry),
        session.model_registry().get_all()
    );
    assert_eq!(
        maho_ext_api::ModelRegistry::find(&registry, "faux", "faux-1"),
        session.model_registry().find("faux", "faux-1")
    );
    assert!(
        maho_ext_api::ModelRegistry::get_api_key_for_provider(&registry, "faux")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn extension_registry_services_use_configured_runtime_and_shared_credential_kind() {
    use maho_ext_api::ModelRegistry as _;
    let session = test_session();
    let provider = maho_ai::providers::faux::faux_provider(
        maho_ai::providers::faux::RegisterFauxProviderOptions {
            tokens_per_second: Some(0.0),
            ..Default::default()
        },
    )
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("configured stream", Default::default())
            .into(),
    ]);
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    session
        .model_registry()
        .auth_storage
        .set(
            "faux",
            Some(serde_json::json!({"type":"api_key","key":"fixture-stored"})),
        )
        .expect("stored auth");
    let registry = ExtensionModelRegistryView::new(&session, Default::default());
    let auth = registry
        .get_provider_auth("faux")
        .await
        .expect("configured auth")
        .expect("auth resolution");
    let kind = registry
        .get_stored_credential_type("faux")
        .expect("metadata");
    let absent = registry
        .get_stored_credential_type("absent-fixture")
        .expect("absent metadata");
    let model = provider.get_model(Some("faux-1")).expect("model");
    let stream = registry
        .stream_simple(&model, &maho_ai::types::Context::default(), None)
        .expect("configured stream creation");
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result()).await;
    session.dispose().await;
    // senpi faux auth resolves to `{ auth: {} }` regardless of the stored key (faux.ts:798); the
    // stored credential is still reported through the shared credential-kind view.
    assert!(auth.auth.api_key.is_none());
    assert_eq!(kind, Some(maho_ai::auth::types::CredentialType::ApiKey));
    assert_eq!(absent, None);
    assert_eq!(
        maho_ai::utils::text::content_text(
            &response
                .expect("bounded stream")
                .expect("stream response")
                .content,
            ""
        ),
        "configured stream"
    );
}

#[tokio::test]
async fn extension_exec_honors_cancel_and_preserves_process_results() {
    use maho_ext_api::ExtensionSessionActions;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let signal = maho_ext_api::AbortSignal::default();
    signal.abort();
    let temp_dir = std::env::temp_dir();
    let (cmd, args_exit, args_out) = if cfg!(windows) {
        (
            "node",
            vec!["-e".to_owned(), "process.exit(99)".to_owned()],
            vec![
                "-e".to_owned(),
                "process.stdout.write('out'); process.stderr.write('err'); process.exit(3)"
                    .to_owned(),
            ],
        )
    } else {
        (
            "sh",
            vec!["-c".to_owned(), "exit 99".to_owned()],
            vec![
                "-c".to_owned(),
                "printf out; printf err >&2; exit 3".to_owned(),
            ],
        )
    };
    let killed = actions
        .exec(
            cmd,
            &args_exit,
            &temp_dir,
            maho_ext_api::ExecOptions {
                signal: Some(signal),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(killed.killed);
    let result = actions
        .exec(cmd, &args_out, &temp_dir, Default::default())
        .await
        .unwrap();
    assert_eq!(
        (
            result.stdout.as_str(),
            result.stderr.as_str(),
            result.code,
            result.killed
        ),
        ("out", "err", 3, false)
    );
    let missing_cmd = if cfg!(windows) {
        r"C:\definitely\missing.exe"
    } else {
        "/definitely/missing"
    };
    let missing = actions
        .exec(missing_cmd, &[], &temp_dir, Default::default())
        .await
        .unwrap();
    assert_eq!(missing.code, 1);
    assert!(!missing.stderr.is_empty());
}

#[tokio::test]
async fn queued_account_mutation_rechecks_generation_after_storage_admission() {
    use maho_ext_api::ModelRegistry as _;
    let session = test_session();
    let storage = session.model_registry().auth_storage.clone();
    storage
        .set(
            "fixture-account",
            Some(serde_json::json!({"type":"api_key","key":"fixture-key",
        "accounts":[{"name":"default","key":"fixture-key"}]})),
        )
        .expect("seed");
    let before = storage.get("fixture-account");
    let registry = ExtensionModelRegistryView::new(&session, Default::default());
    let permit = storage.account_mutation.lock().await;
    let mut mutation =
        Box::pin(registry.rename_credential_account("fixture-account", "default", Some("Late")));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(
            std::future::Future::poll(mutation.as_mut(), cx).is_pending()
        ))
        .await
    );
    session.invalidate_extension_runtime().await;
    drop(permit);
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), mutation).await;
    session.dispose().await;
    assert!(result.expect("bounded queued admission").is_err());
    assert_eq!(storage.get("fixture-account"), before);
}

#[tokio::test]
async fn account_reset_emits_after_success_and_rejects_retired_admission() {
    use maho_ext_api::ModelRegistry as _;
    let session = test_session();
    let dir = tempfile::tempdir().expect("sidecar directory");
    let storage = session.model_registry().auth_storage.clone();
    storage
        .set(
            "fixture-reset",
            Some(serde_json::json!({"type":"api_key","key":"fixture",
        "accounts":[{"name":"work","key":"fixture","blockReason":"rate_limit","keep":true}]})),
        )
        .expect("seed");
    let events = maho_ext_api::EventBus::default();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&observed);
    let _subscription = events.on(
        "provider-accounts-changed",
        Arc::new(move |event| lock(&captured).push(event.clone())),
    );
    let mut registry = ExtensionModelRegistryView::new(&session, events);
    registry.agent_dir = dir.path().to_string_lossy().into_owned();
    registry
        .reset_credential_account("fixture-reset", "work")
        .await
        .expect("reset");
    assert_eq!(lock(&observed).len(), 1);
    let before = storage.get("fixture-reset");
    assert!(
        before.as_ref().expect("credential")["accounts"][0]
            .get("blockReason")
            .is_none()
    );
    assert!(
        registry
            .reset_credential_account("fixture-reset", "missing")
            .await
            .is_err()
    );
    let permit = storage.account_mutation.lock().await;
    let mut mutation = Box::pin(registry.reset_credential_account("fixture-reset", "work"));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(
            std::future::Future::poll(mutation.as_mut(), cx).is_pending()
        ))
        .await
    );
    session.invalidate_extension_runtime().await;
    drop(permit);
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), mutation).await;
    session.dispose().await;
    assert!(result.expect("bounded reset admission").is_err());
    assert_eq!(storage.get("fixture-reset"), before);
    assert_eq!(lock(&observed).len(), 1);
}

#[tokio::test]
async fn returned_deferred_batch_cannot_start_after_runtime_replacement() {
    use maho_ext_api::ExtensionActions as _;
    for cancelled in [false, true] {
        let session = test_session();
        lock(&session.settled_delivery).begin(session.user_abort_generation.load(Ordering::SeqCst));
        SessionExtensionActions(Arc::downgrade(&session.inner))
            .send_user_message(
                maho_ext_api::UserMessageContent::Text("retired deferred fixture".into()),
                Default::default(),
            )
            .expect("defer");
        let batch = lock(&session.settled_delivery)
            .finish(session.user_abort_generation.load(Ordering::SeqCst));
        assert_eq!(batch.turn_claims.len(), 1);
        if cancelled {
            session.abort().await;
        } else {
            session.invalidate_extension_runtime().await;
        }
        let before = session.messages();
        for action in batch.actions {
            action();
        }
        let disposition = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            batch.turn_claims[0].disposition(),
        )
        .await;
        let idle =
            tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle()).await;
        let after = session.messages();
        session.dispose().await;
        idle.expect("bounded retired action settlement");
        assert_eq!(
            disposition.expect("bounded retired action"),
            Some(crate::agent_settled_delivery::DeferredTurnDisposition::FinishedWithoutStart)
        );
        assert_eq!(after, before);
    }
}

#[tokio::test]
async fn runtime_retirement_discards_pending_settled_delivery_before_execution() {
    for disposed in [false, true] {
        let session = test_session();
        let ran = Arc::new(AtomicU64::new(0));
        let counter = ran.clone();
        {
            let mut delivery = lock(&session.settled_delivery);
            delivery.begin(session.user_abort_generation.load(Ordering::SeqCst));
            assert!(delivery.defer_trigger_turn(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            }));
        }
        if disposed {
            session.dispose().await;
        } else {
            session.invalidate_extension_runtime().await;
        }
        let batch = lock(&session.settled_delivery)
            .finish(session.user_abort_generation.load(Ordering::SeqCst));
        session.dispose().await;
        assert!(batch.actions.is_empty());
        assert!(batch.turn_claims.is_empty());
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn session_extension_events_reach_the_bound_runner_bus() {
    let session = test_session();
    let extension = maho_ext_api::LoadedExtension::new(
        "<inline:mcp>",
        session.cwd().into(),
        Default::default(),
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let runner = session
        .extension_runner
        .lock()
        .await
        .clone()
        .expect("bound runner");
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let _subscription = runner.events.on(
        "goal_store_changed",
        Arc::new(move |value| lock(&captured).push(value.clone())),
    );
    session.emit_extension_event(
        "goal_store_changed",
        &serde_json::json!({"threadId":"thread"}),
    );
    assert_eq!(
        lock(&observed).as_slice(),
        [serde_json::json!({"threadId":"thread"})]
    );
    session.dispose().await;
}

#[tokio::test]
async fn tool_renderers_are_absent_without_a_registered_extension_renderer() {
    let session = retry_session(vec![], 0);
    session
        .set_extension_runner(ExtensionRunner::new(
            Vec::new(),
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    assert!(!session.tool_renderers_snapshot().await.contains_key("echo"));
    assert!(session.tool_renderers_snapshot().await.is_empty());
}

#[tokio::test]
async fn live_mcp_wire_status_is_delivered_natively_to_the_session_subscriber() {
    let session = test_session();
    let extension = maho_ext_api::LoadedExtension::new(
        "<inline:mcp>",
        session.cwd().into(),
        Default::default(),
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let _subscription = session
        .subscribe_mcp_wire_status::<serde_json::Value>(Arc::new(move |snapshot| {
            lock(&captured).push(snapshot.clone())
        }))
        .await
        .expect("bound runner");
    assert!(
        session
            .publish_mcp_wire_status(&serde_json::json!({"servers":[]}))
            .await
    );
    assert_eq!(
        lock(&observed).as_slice(),
        [serde_json::json!({"servers":[]})]
    );
    session.dispose().await;
}

#[tokio::test]
async fn binding_mcp_wire_status_replays_the_retained_snapshot_then_delivers_live() {
    let session = test_session();
    let extension = maho_ext_api::LoadedExtension::new(
        "<inline:mcp>",
        session.cwd().into(),
        Default::default(),
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    // The attach inventory is published BEFORE any subscriber (the Task12 miss scenario).
    assert!(
        session
            .publish_mcp_wire_status(&serde_json::json!({"servers":["attach"]}))
            .await
    );
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let _subscription = session
        .bind_mcp_wire_status::<serde_json::Value>(Arc::new(move |snapshot| {
            lock(&captured).push(snapshot.clone())
        }))
        .await
        .expect("bound runner");
    assert_eq!(
        lock(&observed).as_slice(),
        [serde_json::json!({"servers":["attach"]})],
        "the retained attach snapshot is replayed exactly once"
    );
    assert!(
        session
            .publish_mcp_wire_status(&serde_json::json!({"servers":["live"]}))
            .await
    );
    assert_eq!(
        lock(&observed).as_slice(),
        [
            serde_json::json!({"servers":["attach"]}),
            serde_json::json!({"servers":["live"]})
        ]
    );
    // A later bind reads the current retained snapshot once (no duplicate of the replay).
    let second = Arc::new(Mutex::new(Vec::new()));
    let captured_second = second.clone();
    let _second = session
        .bind_mcp_wire_status::<serde_json::Value>(Arc::new(move |snapshot| {
            lock(&captured_second).push(snapshot.clone())
        }))
        .await
        .expect("bound runner");
    assert_eq!(
        lock(&second).as_slice(),
        [serde_json::json!({"servers":["live"]})]
    );
    assert_eq!(
        session.mcp_wire_status_snapshot::<serde_json::Value>(),
        Some(serde_json::json!({"servers":["live"]}))
    );
    session.dispose().await;
}

#[tokio::test]
async fn a_disposed_session_serves_no_retained_mcp_snapshot() {
    let session = test_session();
    let extension = maho_ext_api::LoadedExtension::new(
        "<inline:mcp>",
        session.cwd().into(),
        Default::default(),
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    assert!(
        session
            .publish_mcp_wire_status(&serde_json::json!({"servers":["attach"]}))
            .await
    );
    assert!(
        session
            .mcp_wire_status_snapshot::<serde_json::Value>()
            .is_some()
    );
    session.dispose().await;
    assert!(
        session
            .mcp_wire_status_snapshot::<serde_json::Value>()
            .is_none(),
        "a disposed session must not serve a stale snapshot"
    );
}

#[tokio::test]
async fn an_extension_bus_publication_reaches_the_session_snapshot_and_a_late_bind() {
    let session = test_session();
    let extension = maho_ext_api::LoadedExtension::new(
        "<inline:mcp>",
        session.cwd().into(),
        Default::default(),
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    // The MCP extension publishes on the shared runner bus WITHOUT holding the AgentSession.
    let runner = session
        .extension_runner
        .lock()
        .await
        .clone()
        .expect("bound runner");
    let attach = serde_json::json!({"servers":["attach"]});
    let erased: Arc<dyn std::any::Any + Send + Sync> = Arc::new(attach.clone());
    runner
        .events
        .emit_native::<Arc<dyn std::any::Any + Send + Sync>>(
            MCP_WIRE_STATUS_CHANGED_EVENT,
            &erased,
        );
    // The session retained it through the bind-time retention subscription.
    assert_eq!(
        session.mcp_wire_status_snapshot::<serde_json::Value>(),
        Some(attach.clone()),
        "the extension's bus publication reached the session snapshot"
    );
    // A subscriber that binds afterwards receives the retained initial snapshot.
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let _subscription = session
        .bind_mcp_wire_status::<serde_json::Value>(Arc::new(move |snapshot| {
            lock(&captured).push(snapshot.clone())
        }))
        .await
        .expect("bound runner");
    assert_eq!(lock(&observed).as_slice(), [attach]);
    session.dispose().await;
}

#[tokio::test]
async fn a_bound_runner_exposes_the_session_command_context() {
    let session = test_session();
    let extension = maho_ext_api::LoadedExtension::new(
        "<inline:goal>",
        session.cwd().into(),
        Default::default(),
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let context = session
        .extension_command_context()
        .await
        .expect("command context");
    assert!(context.runtime.assert_active().is_ok());
    session.dispose().await;
}

#[tokio::test]
async fn account_changes_reach_the_process_global_registry() {
    use maho_ext_api::ModelRegistry as _;
    let session = test_session();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let unsubscribe = crate::provider_account_events::subscribe_provider_account_events(Arc::new(
        move |event| {
            if matches!(&event, crate::provider_account_events::ProviderAccountEvent::AccountsChanged { provider } if provider == "registry-fixture")
            {
                lock(&captured).push(event);
            }
        },
    ));
    session
        .model_registry()
        .auth_storage
        .set(
            "registry-fixture",
            Some(serde_json::json!({
                "type":"api_key","key":"fixture-flat-secret",
                "accounts":[{"name":"default","key":"fixture-first-secret","source":"login"},
                    {"name":"work","key":"fixture-second-secret","source":"import"}]
            })),
        )
        .expect("seed shared storage");
    let registry = ExtensionModelRegistryView::new(&session, Default::default());
    registry
        .pin_credential_account("registry-fixture", Some("work"))
        .await
        .expect("pin");
    unsubscribe();
    session.dispose().await;
    assert_eq!(
        lock(&observed).as_slice(),
        [
            crate::provider_account_events::ProviderAccountEvent::AccountsChanged {
                provider: "registry-fixture".to_owned()
            }
        ]
    );
}

#[tokio::test]
async fn extension_account_facade_mutates_shared_store_and_emits_only_success() {
    use maho_ext_api::ModelRegistry as _;
    let session = test_session();
    let dir = tempfile::tempdir().expect("account sidecar");
    let events = maho_ext_api::EventBus::default();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let _subscription = events.on(
        "provider-accounts-changed",
        Arc::new(move |value| lock(&captured).push(value.clone())),
    );
    session
        .model_registry()
        .auth_storage
        .set(
            "fixture-account",
            Some(serde_json::json!({
                "type":"api_key","key":"fixture-flat-secret",
                "accounts":[{"name":"default","key":"fixture-first-secret","source":"login"},
                    {"name":"work","key":"fixture-second-secret","source":"import"}]
            })),
        )
        .expect("seed shared storage");
    let mut registry = ExtensionModelRegistryView::new(&session, events);
    registry.agent_dir = dir.path().to_string_lossy().into_owned();
    let exercise = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let before = registry.get_credential_accounts("fixture-account").await?;
        registry
            .pin_credential_account("fixture-account", Some("work"))
            .await?;
        registry
            .rename_credential_account("fixture-account", "work", Some("Work account"))
            .await?;
        let changed = registry.get_credential_accounts("fixture-account").await?;
        registry
            .pin_credential_account("fixture-account", None)
            .await?;
        let error = registry
            .remove_credential_account("fixture-account", "missing")
            .await;
        registry
            .remove_credential_account("fixture-account", "work")
            .await?;
        let after = registry.get_credential_accounts("fixture-account").await?;
        Ok::<_, maho_ext_api::ExtensionFailure>((before, changed, after, error))
    })
    .await;
    let shared = session.model_runtime().credentials.get("fixture-account");
    session.dispose().await;
    let (before, changed, after, error) = exercise
        .expect("bounded account operations")
        .expect("account facade");
    assert_eq!(before.len(), 2);
    assert_eq!(
        before[1].source,
        maho_ext_api::CredentialAccountSource::Import
    );
    assert!(changed[1].pinned);
    assert_eq!(changed[1].display_name.as_deref(), Some("Work account"));
    assert!(error.is_err());
    assert_eq!(after.len(), 1);
    assert!(!after[0].pinned);
    assert_eq!(
        shared.expect("same runtime store")["accounts"]
            .as_array()
            .expect("accounts")
            .len(),
        1
    );
    assert_eq!(lock(&observed).len(), 4);
    assert!(lock(&observed).iter().all(|value| value
        == &serde_json::json!({"type":"accounts_changed","provider":"fixture-account"})));
    assert!(!format!("{before:?}{changed:?}{after:?}").contains("secret"));
}

#[tokio::test]
async fn extension_command_new_session_reaches_real_session_manager() {
    use maho_ext_api::ExtensionCommandContextActions;
    let session = test_session();
    let original = session.session_id();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    actions.wait_for_idle().await.unwrap();
    let result = actions
        .new_session(maho_ext_api::NewSessionOptions::default())
        .await
        .unwrap();
    assert!(!result.cancelled);
    assert_ne!(session.session_id(), original);
    assert!(session.messages().is_empty());
}

struct ReplacementTestUi;
impl maho_ext_api::ExtensionUi for ReplacementTestUi {
    fn select<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn input<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn notify(&self, _: &str, _: maho_ext_api::NotificationType) {}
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
    ) -> maho_ext_api::ExtensionFuture<'_, Value> {
        Box::pin(async { Err("UI unavailable".into()) })
    }
    fn theme(&self) -> maho_ext_api::Theme {
        Default::default()
    }
}
fn replacement_test_context(session: &AgentSession) -> maho_ext_api::ExtensionContext {
    maho_ext_api::ExtensionContext {
        ui: Arc::new(ReplacementTestUi),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: session.cwd().into(),
        agent_dir: session.agent_dir().into(),
        session_manager: Arc::new(ExtensionSessionManagerView {
            session: Arc::downgrade(&session.inner),
            id: session.session_id(),
            file: None,
        }),
        model_registry: Arc::new(ExtensionModelRegistryView::new(session, Default::default())),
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
        get_system_prompt_options_fn: Arc::new(Default::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

#[tokio::test]
async fn replacement_reloads_factories_invalidates_old_handles_and_removes_old_tools() {
    let session = test_session();
    session.register_tool_definition(
        test_definition("base"),
        empty_source_info(),
        test_tool("base"),
    );
    let runtimes = Arc::new(Mutex::new(Vec::<maho_ext_api::ExtensionRuntime>::new()));
    let captured = runtimes.clone();
    let factory = maho_ext_host::loader::NativeAsyncExtensionFactory {
        path: "replacement".into(),
        source_info: empty_source_info(),
        factory: Arc::new(move |api| {
            let first = lock(&captured).is_empty();
            if let Some(previous) = lock(&captured).last() {
                assert!(
                    previous.assert_active().is_err(),
                    "invalidate before invoking replacement factories"
                );
            }
            lock(&captured).push(api.runtime.clone());
            if first {
                api.register_tool(test_definition("old-only"));
                api.register_lazy_tool_activator(Arc::new(|_| false));
                api.register_removed_tool_hint("old-only", "old hint");
            }
            api.register_command(
                "generation",
                Some(lock(&captured).len().to_string()),
                None,
                Arc::new(|_, _| Box::pin(async { Ok(()) })),
            );
            Box::pin(async { Ok(()) })
        }),
    };
    let runner = ExtensionRunner::from_async_factories(
        vec![factory],
        replacement_test_context(&session),
        Default::default(),
    )
    .await
    .unwrap();
    session.set_extension_runner(runner).await;
    let old = session
        .extension_runner
        .lock()
        .await
        .as_ref()
        .unwrap()
        .create_context()
        .unwrap();
    assert!(session.get_registered_tool("old-only").is_some());
    assert_eq!(session.state().extension_lazy_activators.len(), 1);
    assert_eq!(
        session
            .agent
            .removed_tool_hints()
            .get("old-only")
            .map(String::as_str),
        Some("old hint")
    );
    let command = session
        .extension_runner
        .lock()
        .await
        .as_ref()
        .unwrap()
        .create_command_context(Arc::new(SessionExtensionActions(Arc::downgrade(
            &session.inner,
        ))))
        .unwrap();
    let callback_id = Arc::new(Mutex::new(None));
    let captured_id = callback_id.clone();
    let result = command
        .new_session(maho_ext_api::NewSessionOptions {
            with_session: Some(Arc::new(move |ctx| {
                *lock(&captured_id) = Some(ctx.session_manager.session_id().to_owned());
                Box::pin(async move {
                    ctx.send_message(
                        maho_ext_api::CustomMessage {
                            custom_type: "replacement".into(),
                            content: vec![maho_ext_api::ToolContent::text("ready")],
                            display: true,
                            details: None,
                        },
                        Default::default(),
                    )
                    .await
                })
            })),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!result.cancelled);
    assert_eq!(*lock(&callback_id), Some(session.session_id()));
    assert_eq!(session.messages().last().unwrap().role(), "custom");
    assert!(lock(&runtimes)[0].assert_active().is_err());
    assert!(old.actions().is_err());
    assert!(session.get_registered_tool("old-only").is_none());
    assert!(session.state().extension_lazy_activators.is_empty());
    assert!(!session.agent.removed_tool_hints().contains_key("old-only"));
    assert!(session.get_registered_tool("base").is_some());
    let current = session
        .extension_runner
        .lock()
        .await
        .as_ref()
        .unwrap()
        .create_context()
        .unwrap();
    assert_eq!(current.session_manager.session_id(), session.session_id());
    current
        .ui
        .notify("new runtime", maho_ext_api::NotificationType::Info);
    assert!(!session.reload().await.unwrap().cancelled);
    assert!(current.actions().is_err());
    assert_eq!(lock(&runtimes).len(), 3);
    assert_eq!(
        session
            .get_commands()
            .iter()
            .find(|command| command.name == "generation")
            .unwrap()
            .description
            .as_deref(),
        Some("3")
    );
}

#[test]
fn extension_next_turn_message_is_retained_until_next_admission() {
    use maho_ext_api::ExtensionActions;
    let session = test_session();
    session.state().extension_mode = ExtensionMode::Rpc;
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let _subscription =
        session.subscribe(Arc::new(move |event| lock(&captured).push(event.clone())));
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    actions
        .send_message(
            maho_ext_api::CustomMessage {
                custom_type: "notice".into(),
                content: vec![maho_ext_api::ToolContent::text("later")],
                display: true,
                details: None,
            },
            maho_ext_api::SendMessageOptions {
                trigger_turn: false,
                deliver_as: Some(maho_ext_api::DeliverAs::NextTurn),
            },
        )
        .unwrap();
    assert!(session.messages().is_empty());
    assert_eq!(session.state().pending_next_turn_messages.len(), 1);
    assert_eq!(session.pending_message_count(), 0);
    session.flush_pending_next_turn_messages().unwrap();
    assert_eq!(session.messages()[0].role(), "custom");
    assert_eq!(session.pending_message_count(), 0);
    assert_eq!(
        session.with_session_manager(|manager| manager.entries())[0]["type"],
        "custom_message"
    );
    assert!(matches!(
        &lock(&events)[0],
        AgentSessionEvent::EntryAppended { .. }
    ));
}

#[tokio::test]
async fn extension_user_message_text_blocks_are_separated_by_newlines() {
    use maho_ext_api::ExtensionActions;
    let session = test_session();
    let provider =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::Agent(maho_agent::types::AgentEvent::MessageStart {
            message, ..
        }) = event
            && message.role() == "user"
        {
            let _ = sender.send(user_message_text(message));
        }
    }));
    SessionExtensionActions(Arc::downgrade(&session.inner))
        .send_user_message(
            maho_ext_api::UserMessageContent::Blocks(vec![
                maho_ext_api::ToolContent::text("first"),
                maho_ext_api::ToolContent::text("second"),
            ]),
            Default::default(),
        )
        .unwrap();
    let text = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(text, "first\nsecond");
}

#[test]
fn extension_append_entry_publishes_saved_entry_without_changing_messages() {
    use maho_ext_api::ExtensionActions;
    let session = test_session();
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let _subscription =
        session.subscribe(Arc::new(move |event| lock(&captured).push(event.clone())));
    SessionExtensionActions(Arc::downgrade(&session.inner))
        .append_entry("state", Some(serde_json::json!({"value":1})))
        .unwrap();
    assert!(session.messages().is_empty());
    let events = lock(&events);
    let AgentSessionEvent::EntryAppended { entry } = &events[0] else {
        panic!("saved entry event")
    };
    assert_eq!(entry.kind, "custom");
    assert_eq!(entry.data["data"]["value"], 1);
}

#[test]
fn session_name_change_queues_extension_metadata_event() {
    let session = test_session();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    session.state().extension_event_sender = Some(sender);
    session.set_session_name("renamed");
    assert!(
        matches!(receiver.try_recv().unwrap(), maho_ext_api::ExtensionEvent::SessionInfoChanged { name: Some(name) } if name == "renamed")
    );
}

#[test]
fn extension_abort_defaults_to_user_without_marking_system_cancellation_as_user() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    actions.abort(Some(maho_ext_api::AbortSource::System));
    assert!(!session.state().user_aborted);
    actions.abort(None);
    assert!(session.state().user_aborted);
}

#[tokio::test]
async fn event_context_signal_observes_cancellation_only_during_invocation() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let controller = maho_ai::utils::abort::AbortController::new();
    let (subscription, signal) = ExtensionEventSignalSubscription::new(controller.signal());
    EXTENSION_EVENT_SIGNAL
        .scope(signal, async {
            let captured = actions.get_signal().unwrap();
            assert!(!captured.is_aborted());
            controller.abort(None);
            assert!(captured.is_aborted());
        })
        .await;
    drop(subscription);
    assert!(actions.get_signal().is_none());
}

#[tokio::test]
async fn compaction_preparation_details_are_scoped_to_the_hook() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let details = maho_ext_api::CompactionPreparationDetails {
        preparation: maho_ext_api::CompactionPreparation {
            settings: actions.get_compaction_settings(),
            messages_to_summarize: Vec::new(),
            turn_prefix_messages: Vec::new(),
            tokens_before: 1,
            first_kept_entry_id: "kept".into(),
            previous_summary: None,
        },
        source_messages: Some(vec![make_user_message("prefix", None, None)]),
        turn_prefix_source_messages: Some(vec![make_user_message("turn prefix", None, None)]),
        is_split_turn: true,
        file_ops: maho_ext_api::CompactionFileOperations {
            read: vec!["file".into()],
            ..Default::default()
        },
    };
    EXTENSION_COMPACTION_PREPARATION
        .scope(details.clone(), async {
            assert_eq!(actions.get_compaction_preparation(), Some(details));
        })
        .await;
    assert!(actions.get_compaction_preparation().is_none());
}

#[tokio::test]
async fn extension_compaction_rejects_stale_warm_anchor_before_writing() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let result = actions
        .apply_compaction(
            maho_ext_api::CompactionResult {
                summary: "summary".into(),
                first_kept_entry_id: "missing".into(),
                tokens_before: 100,
                details: None,
            },
            maho_ext_api::ApplyCompactionOptions {
                reason: maho_ext_api::CompactionReason::Extension,
                expected_revision: None,
                signal: None,
                expected_warm_anchor: Some(maho_ext_api::WarmAnchorSnapshot {
                    first_kept_entry_id: "missing".into(),
                    prefix_entry_ids: vec!["old".into()],
                    latest_compaction_entry_id: None,
                }),
            },
        )
        .await
        .unwrap();
    assert_eq!(result, maho_ext_api::ApplyCompactionResult::Stale);
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .is_empty()
    );
}

#[tokio::test]
async fn rejected_extension_compaction_ends_its_feedback_operation() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let ends = Arc::new(Mutex::new(Vec::new()));
    let observed = ends.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::CompactionEnd { error_message, .. } = event {
            lock(&observed).push(error_message.clone());
        }
    }));
    let signal = actions
        .begin_compaction(maho_ext_api::BeginCompactionOptions {
            reason: maho_ext_api::CompactionReason::Extension,
        })
        .unwrap();
    let admission = session.prompt_admission.lock().await;
    let result = actions
        .apply_compaction(
            maho_ext_api::CompactionResult {
                summary: "summary".into(),
                first_kept_entry_id: String::new(),
                tokens_before: 100,
                details: None,
            },
            maho_ext_api::ApplyCompactionOptions {
                reason: maho_ext_api::CompactionReason::Extension,
                expected_revision: None,
                expected_warm_anchor: None,
                signal: Some(signal),
            },
        )
        .await
        .unwrap();
    drop(admission);
    assert_eq!(result, maho_ext_api::ApplyCompactionResult::Rejected);
    assert_eq!(
        *lock(&ends),
        [Some("Compaction did not apply: session busy".to_owned())]
    );
    assert!(!session.is_compacting());
}

#[tokio::test]
async fn extension_compaction_signal_observes_real_session_cancellation() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let signal = actions
        .begin_compaction(maho_ext_api::BeginCompactionOptions {
            reason: maho_ext_api::CompactionReason::Extension,
        })
        .unwrap();
    session.abort_compaction();
    tokio::time::timeout(std::time::Duration::from_secs(1), signal.cancelled())
        .await
        .unwrap();
    assert!(signal.is_aborted());
    actions.end_compaction(maho_ext_api::EndCompactionOptions {
        reason: maho_ext_api::CompactionReason::Extension,
        signal: Some(signal),
        aborted: Some(true),
        error_message: None,
    });
    assert!(!session.is_compacting());
}

#[tokio::test]
async fn repeated_compaction_hook_receives_previous_summary() {
    let session = retry_session(Vec::new(), 0);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".into(),
            serde_json::json!({"keepRecentTokens":1,"reserveTokens":0}),
        )]))
    });
    for text in ["old task".repeat(200), "recent task".repeat(200)] {
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({"role":"user","content":text,"timestamp":0}))
        });
    }
    session.rebuild_session_context().expect("history");
    let summaries = Arc::new(Mutex::new(Vec::new()));
    let captured = summaries.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:repeat-compaction>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(move |event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            let has_summary = EXTENSION_COMPACTION_PREPARATION.with(|details| {
                details
                    .source_messages
                    .as_ref()
                    .expect("source messages")
                    .iter()
                    .any(|message| message.role() == "compactionSummary")
            });
            lock(&captured).push(has_summary);
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(maho_ext_api::CompactionResult {
                            summary: "digest".into(),
                            first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                            tokens_before: event.preparation.tokens_before,
                            details: None,
                        }),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session.compact(None).await.expect("first compaction");
    session.with_session_manager_mut(|manager| {
        manager.append_message(
            serde_json::json!({"role":"user","content":"next task".repeat(200),"timestamp":0}),
        )
    });
    session.rebuild_session_context().expect("new entry");
    session.compact(None).await.expect("second compaction");
    assert_eq!(*lock(&summaries), [false, true]);
}

#[tokio::test]
async fn a_native_stream_function_falls_back_to_the_bare_model() {
    let session = test_session_with_stream_function(false);
    let auth = session
        .get_summarization_request_auth(&test_model())
        .await
        .expect("auth");
    assert_eq!(auth.model.id, "faux-1");
    assert!(auth.api_key.is_none());
}

#[tokio::test]
async fn the_default_stream_function_requires_request_auth() {
    let session = test_session();
    let error = session
        .get_summarization_request_auth(&test_model())
        .await
        .expect_err("refused");
    assert!(error.contains("No API key found for faux"), "{error}");
}

#[test]
fn a_session_without_model_access_is_refused() {
    let result = AgentSession::new(AgentSessionConfig {
        agent: stub_agent(),
        session_manager: SessionManager::in_memory("/tmp", None, None),
        settings_manager: SettingsManager::from_storage(
            Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: "/tmp".to_owned(),
        agent_dir: None,
        fallback_now: None,
        retry_random: None,
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: BTreeMap::new(),
        custom_tools: Vec::new(),
        model_runtime: None,
        model_registry: None,
        uses_default_stream_function: None,
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: None,
    });
    assert!(result.is_err());
}

#[tokio::test]
async fn listeners_receive_events_until_they_unsubscribe() {
    let session = test_session();
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    let subscription = session.subscribe(Arc::new(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    session.emit(AgentSessionEvent::AgentIdle);
    assert_eq!(seen.load(Ordering::SeqCst), 1);
    drop(subscription);
    session.emit(AgentSessionEvent::AgentIdle);
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dispose_clears_the_listeners() {
    let session = test_session();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    session.state().extension_event_sender = Some(sender);
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    let _subscription = session.subscribe(Arc::new(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    session.dispose().await;
    session.emit(AgentSessionEvent::AgentIdle);
    assert_eq!(seen.load(Ordering::SeqCst), 0);
    assert!(receiver.recv().await.is_none());
}

#[test]
fn appending_a_session_entry_stores_it() {
    let session = test_session();
    session.append_session_entry(serde_json::json!({
        "id": "entry-1", "type": "message", "timestamp": "2026-01-01T00:00:00.000Z",
        "message": { "role": "user", "content": [{ "type": "text", "text": "hi" }], "timestamp": 0 }
    }));
    assert!(
        session
            .with_session_manager(|manager| manager.entry("entry-1"))
            .is_some()
    );
}

#[test]
fn reserving_queued_input_order_is_monotonic() {
    let session = test_session();
    assert_eq!(session.reserve_queued_input_order(), 1);
    assert_eq!(session.reserve_queued_input_order(), 2);
}

/// The public unguarded `resume_session` is an explicit person's Resume and reports the human input exactly once
/// (interactive Resume and extension actions never pass through `begin_resume`).
#[tokio::test]
async fn resume_session_reports_one_human_input() {
    let session = test_session();
    let reported = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = reported.clone();
    let _unsubscribe = session.on_human_input_admitted(std::sync::Arc::new(move |event| {
        if event.kind == HumanInputKind::Resume {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }));
    let _ = session.resume_session().await;
    assert_eq!(reported.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// An ahead order sorts below the smallest outstanding reservation, not just below the queue: the counter
/// alone cannot tell it from the newest reservation it would otherwise collide with.
#[test]
fn an_ahead_order_sorts_below_the_smallest_outstanding_reservation() {
    let session = test_session();
    session.record_queued_input("queued", StreamingBehavior::FollowUp, Some(9), None, None);
    assert_eq!(session.reserve_queued_input_order(), 10);
    assert_eq!(session.reserve_queued_input_order(), 11);
    let ahead = session.order_ahead_of_queued();
    assert_eq!(ahead, 8, "below the queued floor, never a reserved order");
    // Claiming a reservation moves it into the queue, where the floor still reads it: the floor stays the
    // queued 9 (the claimed 10 sits above it), so the next ahead order is still 8.
    session.record_queued_input("claimed", StreamingBehavior::FollowUp, Some(10), None, None);
    assert_eq!(session.order_ahead_of_queued(), 8);
}

/// At the 0 floor the gap shift moves outstanding reservations with the queue and the counter, so a
/// reservation issued before the shift keeps sorting after the ahead order it must follow.
#[test]
fn a_gap_shift_moves_outstanding_reservations_with_the_queue() {
    let session = test_session();
    session.record_queued_input("floor", StreamingBehavior::Steer, Some(0), None, None);
    let reserved = session.reserve_queued_input_order();
    assert_eq!(reserved, 1);
    let ahead = session.order_ahead_of_queued();
    assert_eq!(ahead, QUEUED_ORDER_GAP - 1);
    let shifted: Vec<u64> = session
        .get_queued_input_order()
        .iter()
        .map(|input| input.enqueue_order)
        .collect();
    assert_eq!(shifted, vec![QUEUED_ORDER_GAP]);
    assert!(
        ahead < reserved + QUEUED_ORDER_GAP,
        "the ahead order still sorts before the shifted reservation"
    );
    assert_eq!(
        session.reserve_queued_input_order(),
        reserved + QUEUED_ORDER_GAP + 1
    );
}

/// The carrier an external admission queues for `delivery_id`, built the way `delivery_message` shapes it.
fn queued_delivery_carrier(delivery_id: &str) -> maho_agent::harness::messages::CustomMessage {
    let message = crate::external_admission::delivery_message(
        &serde_json::json!({"delivery_id": delivery_id, "text": "probe", "deliverAs": "followUp"}),
    );
    maho_agent::harness::messages::CustomMessage {
        role: "custom".into(),
        custom_type: crate::extensions::session_control_types::SESSION_CONTROL_DELIVERY_TYPE.into(),
        content: maho_agent::harness::messages::CustomMessageContent::Text("probe".into()),
        display: true,
        details: Some(message["details"].clone()),
        timestamp: 0,
    }
}

// senpi#6971 `takeQueuedDeliveries`: an interrupt hands back the deliveries an aborted run left queued without touching
// the user's queued input. Guards the filter on the delivery id (a user's input must stay) and the `drop_queued` call
// (a stale admission would refuse every later unload `work_pending`).
#[tokio::test]
async fn take_queued_deliveries_removes_only_delivery_carriers_and_drops_their_admission() {
    let session = test_session();
    let carrier = queued_delivery_carrier("d1");
    let carrier_message = AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(
        carrier.clone(),
    ));
    let admitted = session
        .external_admission()
        .admit(
            &serde_json::json!({"delivery_id": "d1", "text": "probe", "deliverAs": "followUp"}),
            &serde_json::json!({}),
            true,
            |_, _| Ok(()),
        )
        .expect("admit");
    assert_eq!(admitted["kind"], "queued");
    session.agent.follow_up(carrier_message.clone());
    let receipt = maho_ext_api::MessageDeliveryReceipt::pending();
    session.track_queued_custom_receipt(carrier.clone(), receipt.clone());
    let note = maho_agent::harness::messages::CustomMessage {
        role: "custom".into(),
        custom_type: "note".into(),
        content: maho_agent::harness::messages::CustomMessageContent::Text(
            "a person's input".into(),
        ),
        display: true,
        details: None,
        timestamp: 0,
    };
    let note_message = AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(note));
    session.agent.follow_up(note_message.clone());
    assert_eq!(
        session.external_admission().list()["pending"],
        serde_json::json!(["d1"])
    );

    session.take_queued_deliveries();

    assert!(!session.agent.contains_queued_message(&carrier_message));
    assert!(session.agent.contains_queued_message(&note_message));
    assert_eq!(
        session.external_admission().list()["pending"],
        serde_json::json!([])
    );
    assert!(matches!(receipt.outcome(), Some(Err(_))));
}

// senpi#7513 (review point 4): the real admit path, per lane. A followUp delivery admitted while the
// session is idle is retained in custody BEFORE its positive receipt, writes its brief stamped with
// the ticket when the turn runs, and closes custody exactly once when the run settles.
#[tokio::test]
async fn a_followup_delivery_is_retained_before_its_receipt_and_closed_once_when_written() {
    let (session, _provider) = ledger_session(vec![
        maho_ai::providers::faux::faux_assistant_message("done", Default::default()).into(),
    ]);
    keep_custom_messages(&session);
    let admitted = session
        .admit_external_message(
            &serde_json::json!({"delivery_id": "fu-1", "text": "probe", "deliverAs": "followUp"}),
            &serde_json::json!({}),
        )
        .expect("admit");
    assert_eq!(admitted["kind"], "started");
    // Custody was retained before the positive receipt returned: a queued ticket names the delivery.
    let tickets: Vec<String> = session.with_work_obligations(|registry| {
        registry
            .active()
            .iter()
            .filter(|record| record.state == crate::work_custody_record::CustodyState::Queued)
            .filter_map(|record| record.ticket_id.clone())
            .collect()
    });
    assert_eq!(tickets.len(), 1, "one retained ticket: {tickets:?}");
    let ticket = tickets[0].clone();
    // Wait for the admitted turn to write the brief and settle; custody closes once and leaves no active record.
    session.wait_for_idle().await;
    let written_for_ticket = session.with_session_manager(|manager| {
        manager
            .entries_of_types(&["custom_message"])
            .into_iter()
            .filter(|entry| {
                entry.pointer("/details/ticketId").and_then(Value::as_str) == Some(ticket.as_str())
            })
            .count()
    });
    assert_eq!(written_for_ticket, 1, "brief written once with its ticket");
    assert_eq!(custody_state(&session, &ticket).as_deref(), Some("settled"));
    assert!(session.with_work_obligations(|registry| registry.active().is_empty()));
    session.dispose().await;
}

// senpi#7513 (review point 1): a delivery that cannot be retained answers exactly
// `delivery_not_persisted: ...` and leaves no admission behind, so a restart cannot replay it.
#[tokio::test]
async fn a_delivery_that_cannot_be_retained_answers_delivery_not_persisted() {
    let session = test_session();
    // The live session retains fine (positive control): a retained delivery never answers the refusal.
    let admitted = session
        .admit_external_message(
            &serde_json::json!({"delivery_id": "np-ok", "text": "probe", "deliverAs": "followUp", "whenIdle": "queue"}),
            &serde_json::json!({}),
        )
        .expect("a retainable delivery is admitted");
    assert_eq!(admitted["kind"], "queued");
    assert!(!session.with_work_obligations(|registry| registry.active().is_empty()));
    session.dispose().await;
    // After dispose, custody appends fail ("Session disposed"): the admission refuses with the
    // exact delivery_not_persisted prefix and leaves np-1 out of pending admissions.
    let error = session
        .admit_external_message(
            &serde_json::json!({"delivery_id": "np-1", "text": "probe", "deliverAs": "followUp"}),
            &serde_json::json!({}),
        )
        .expect_err("a disposed session cannot retain custody");
    assert!(
        error.starts_with("delivery_not_persisted:"),
        "exact refusal prefix, got: {error}"
    );
    let pending = session.external_admission().list()["pending"].clone();
    assert!(
        !pending
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item == "np-1")),
        "refused delivery must not remain pending: {pending}"
    );
}

// senpi#7513 (review points 2+3): the unload take keeps a ticketed carrier queued and admitted
// (custody replays it on reopen), while the interrupt take removes it and settles its waiting send
// as cleared - the two modes are distinct, and neither duplicates a delivery.
#[tokio::test]
async fn ticketed_deliveries_survive_unload_but_settle_cleared_on_interrupt() {
    let session = test_session();
    let _admitted = session
        .external_admission()
        .admit(
            &serde_json::json!({"delivery_id": "d1", "text": "probe", "deliverAs": "followUp"}),
            &serde_json::json!({}),
            true,
            |_, _| Ok(()),
        )
        .expect("admit");
    let mut carrier = queued_delivery_carrier("d1");
    if let Some(details) = carrier.details.as_mut()
        && let Some(object) = details.as_object_mut()
    {
        object.insert(
            "ticketId".into(),
            serde_json::Value::String("ticket-1".into()),
        );
    }
    let carrier_message = AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(
        carrier.clone(),
    ));
    let delivery_receipt = maho_ext_api::MessageDeliveryReceipt::pending();
    session.track_queued_custom_receipt(carrier.clone(), delivery_receipt.clone());
    session.agent.follow_up(carrier_message.clone());

    // Unload mode: stays queued + admitted and its waiting send stays pending (custody replays on reopen).
    session.take_queued_deliveries_for_unload();
    assert!(session.agent.contains_queued_message(&carrier_message));
    assert_eq!(
        session.external_admission().list()["pending"],
        serde_json::json!(["d1"])
    );
    assert!(delivery_receipt.outcome().is_none());

    // Interrupt mode: leaves the queue, drops the admission, and the waiting send settles cleared.
    session.take_queued_deliveries();
    assert!(!session.agent.contains_queued_message(&carrier_message));
    assert_eq!(
        session.external_admission().list()["pending"],
        serde_json::json!([])
    );
    assert!(matches!(delivery_receipt.outcome(), Some(Err(_))));
}

// senpi#7513 (review points 3+4): a non-notice delivery retained before its positive receipt
// survives an unload before any turn wrote its brief, replays exactly once on reopen, and does
// not duplicate on a second restore.
#[tokio::test]
async fn an_unwritten_retained_delivery_replays_once_on_reopen_after_unload() {
    let session_id = "delivery-unload-reopen";
    let original = test_session_with_manager(SessionManager::in_memory(
        "/tmp",
        Some(crate::session_manager::NewSessionOptions {
            id: Some(session_id.into()),
            ..Default::default()
        }),
        None,
    ));
    let admitted = original
        .admit_external_message(
            &serde_json::json!({"delivery_id": "d-reopen", "text": "replay me", "deliverAs": "followUp"}),
            &serde_json::json!({}),
        )
        .expect("admit");
    assert_eq!(admitted["kind"], "started");
    // Snapshot the persisted entries before the spawned turn polls (unloaded before the brief was written).
    assert!(
        original.with_session_manager(|manager| manager
            .entries_of_types(&["custom_message"])
            .is_empty()),
        "brief not yet written at unload"
    );
    original.take_queued_deliveries_for_unload();
    let entries = original.with_session_manager(|manager| {
        let mut entries = manager.header().into_iter().collect::<Vec<_>>();
        entries.extend(manager.entries());
        entries
    });
    let ticket = entries
        .iter()
        .find(|entry| entry["customType"] == "work-custody")
        .and_then(|entry| entry["data"]["ticketId"].as_str())
        .expect("retained custody ticket")
        .to_owned();
    original.dispose().await;

    let restored = test_session_with_manager(SessionManager::in_memory(
        "/tmp",
        Some(crate::session_manager::NewSessionOptions {
            id: Some(session_id.into()),
            ..Default::default()
        }),
        Some(entries),
    ));
    let (restored, _provider) = attach_faux(
        &restored,
        vec![
            maho_ai::providers::faux::faux_assistant_message("replayed", Default::default()).into(),
        ],
    );
    keep_custom_messages(&restored);
    let mut binding = restored.bind_session_lifecycle();
    binding.restore().await.expect("restore");
    restored.wait_for_idle().await;

    let count_for_ticket = |session: &AgentSession| {
        session.with_session_manager(|manager| {
            manager
                .entries_of_types(&["custom_message"])
                .into_iter()
                .filter(|entry| {
                    entry.pointer("/details/ticketId").and_then(Value::as_str)
                        == Some(ticket.as_str())
                })
                .count()
        })
    };
    assert_eq!(
        count_for_ticket(&restored),
        1,
        "replayed brief written once"
    );
    assert!(
        matches!(
            custody_state(&restored, &ticket).as_deref(),
            Some("consumed" | "settled")
        ),
        "replayed custody closed: {:?}",
        custody_state(&restored, &ticket)
    );
    let mut second = restored.bind_session_lifecycle();
    second.restore().await.expect("second restore");
    restored.wait_for_idle().await;
    assert_eq!(count_for_ticket(&restored), 1, "no duplicate replay");
    restored.dispose().await;
}

#[test]
fn take_queued_deliveries_with_nothing_queued_changes_nothing() {
    let session = test_session();
    session.take_queued_deliveries();
    assert_eq!(session.pending_message_count(), 0);
    assert_eq!(
        session.external_admission().list()["pending"],
        serde_json::json!([])
    );
}

#[test]
fn clear_queue_returns_messages_in_recovery_order() {
    let session = test_session();
    session.record_queued_input("b", StreamingBehavior::FollowUp, Some(2), None, None);
    session.record_queued_input("a", StreamingBehavior::Steer, Some(1), None, None);
    session.state().steering_messages.push("a".to_owned());
    session.state().follow_up_messages.push("b".to_owned());
    let cleared = session.clear_queue(false);
    let ordered: Vec<&str> = cleared
        .ordered
        .iter()
        .map(|input| input.text.as_str())
        .collect();
    assert_eq!(ordered, vec!["a", "b"]);
    assert_eq!(cleared.steering, vec!["a".to_owned()]);
    assert_eq!(cleared.follow_up, vec!["b".to_owned()]);
    assert_eq!(session.pending_message_count(), 0);
}

#[tokio::test]
async fn clear_queue_settles_only_genuinely_cleared_custom_receipts() {
    let session = test_session();

    // 1. Unqueued custom message and receipt simulating consumed in-flight
    let unqueued_msg = maho_agent::harness::messages::CustomMessage {
        role: "custom".into(),
        custom_type: "in_flight".into(),
        content: maho_agent::harness::messages::CustomMessageContent::Text(
            "in flight payload".into(),
        ),
        display: true,
        details: Some(serde_json::json!({"flight_id": 42})),
        timestamp: 0,
    };
    let unqueued_receipt = maho_ext_api::MessageDeliveryReceipt::pending();
    session.track_queued_custom_receipt(unqueued_msg.clone(), unqueued_receipt.clone());

    // 2. Genuinely queued custom message and receipt
    let queued_msg = maho_agent::harness::messages::CustomMessage {
        role: "custom".into(),
        custom_type: "queued_turn".into(),
        content: maho_agent::harness::messages::CustomMessageContent::Text("queued payload".into()),
        display: true,
        details: Some(serde_json::json!({"queued_id": 7})),
        timestamp: 0,
    };
    let queued_agent_msg = AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(
        queued_msg.clone(),
    ));
    session.agent.steer(queued_agent_msg);
    let queued_receipt = maho_ext_api::MessageDeliveryReceipt::pending();
    session.track_queued_custom_receipt(queued_msg.clone(), queued_receipt.clone());

    // 3. Appended-but-still-queued custom message to verify transcript guard
    let appended_msg = maho_agent::harness::messages::CustomMessage {
        role: "custom".into(),
        custom_type: "appended_already".into(),
        content: maho_agent::harness::messages::CustomMessageContent::Text(
            "appended payload".into(),
        ),
        display: true,
        details: Some(serde_json::json!({"appended_id": 99})),
        timestamp: 0,
    };
    let appended_agent_msg = AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(
        appended_msg.clone(),
    ));
    session.agent.steer(appended_agent_msg);
    let appended_receipt = maho_ext_api::MessageDeliveryReceipt::pending();
    session.track_queued_custom_receipt(appended_msg.clone(), appended_receipt.clone());
    session.with_session_manager_mut(|manager| {
        manager.append_custom_message(
            &appended_msg.custom_type,
            serde_json::to_value(&appended_msg.content).expect("content to value"),
            appended_msg.display,
            appended_msg.details.clone(),
        );
    });

    // 4. Pending next-turn message and receipt (must NOT be cleared or failed)
    let next_turn_msg = maho_agent::harness::messages::CustomMessage {
        role: "custom".into(),
        custom_type: "next_turn".into(),
        content: maho_agent::harness::messages::CustomMessageContent::Text(
            "next turn payload".into(),
        ),
        display: true,
        details: Some(serde_json::json!({"next_turn_id": 123})),
        timestamp: 0,
    };
    let next_turn_agent_msg = AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(
        next_turn_msg.clone(),
    ));
    session
        .state()
        .pending_next_turn_messages
        .push(next_turn_agent_msg.clone());
    let next_turn_receipt = maho_ext_api::MessageDeliveryReceipt::pending();
    session.track_queued_custom_receipt(next_turn_msg.clone(), next_turn_receipt.clone());

    // 5. Pending custom message (must NOT be cleared or failed)
    let pending_streaming_msg = maho_agent::harness::messages::CustomMessage {
        role: "custom".into(),
        custom_type: "streaming_pending".into(),
        content: maho_agent::harness::messages::CustomMessageContent::Text(
            "streaming pending payload".into(),
        ),
        display: true,
        details: Some(serde_json::json!({"streaming_id": 456})),
        timestamp: 0,
    };
    session
        .state()
        .pending_custom_messages
        .push(pending_streaming_msg.clone());
    let pending_streaming_receipt = maho_ext_api::MessageDeliveryReceipt::pending();
    session.track_queued_custom_receipt(
        pending_streaming_msg.clone(),
        pending_streaming_receipt.clone(),
    );

    // Register oneshot settlement callbacks before the action
    let (unqueued_tx, unqueued_rx) = tokio::sync::oneshot::channel();
    unqueued_receipt.on_settled(move |outcome| {
        let _ = unqueued_tx.send(outcome);
    });

    let (queued_tx, queued_rx) = tokio::sync::oneshot::channel();
    queued_receipt.on_settled(move |outcome| {
        let _ = queued_tx.send(outcome);
    });

    let (appended_tx, appended_rx) = tokio::sync::oneshot::channel();
    appended_receipt.on_settled(move |outcome| {
        let _ = appended_tx.send(outcome);
    });

    // Act: clear the queue
    session.clear_queue(false);

    // Queued receipt must be failed by clear_queue
    let queued_outcome = tokio::time::timeout(std::time::Duration::from_secs(5), queued_rx)
        .await
        .expect("queued receipt did not settle within timeout")
        .expect("queued oneshot closed");
    assert!(queued_outcome.is_err());

    // Unqueued receipt must remain pending (not failed by clear_queue)
    assert!(unqueued_receipt.outcome().is_none());

    // Appended-but-still-queued receipt must also remain pending due to transcript guard
    assert!(appended_receipt.outcome().is_none());

    // Pending next-turn message and receipt must remain preserved in state and pending
    assert!(next_turn_receipt.outcome().is_none());
    assert_eq!(
        session.state().pending_next_turn_messages,
        vec![next_turn_agent_msg]
    );

    // Pending streaming custom message and receipt must remain preserved in state and pending
    assert!(pending_streaming_receipt.outcome().is_none());
    assert_eq!(
        session.state().pending_custom_messages,
        vec![pending_streaming_msg]
    );

    // Manually settle unqueued receipt as delivered and await exact outcome
    session.settle_queued_custom_receipt(&unqueued_msg, Ok(()));
    let unqueued_outcome = tokio::time::timeout(std::time::Duration::from_secs(5), unqueued_rx)
        .await
        .expect("unqueued receipt did not settle within timeout")
        .expect("unqueued oneshot closed");
    assert_eq!(unqueued_outcome, Ok(()));

    // Manually settle appended receipt as delivered and await exact outcome
    session.settle_queued_custom_receipt(&appended_msg, Ok(()));
    let appended_outcome = tokio::time::timeout(std::time::Duration::from_secs(5), appended_rx)
        .await
        .expect("appended receipt did not settle within timeout")
        .expect("appended oneshot closed");
    assert_eq!(appended_outcome, Ok(()));
}

#[test]
fn setting_a_queue_mode_persists_and_emits() {
    let session = test_session();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let _subscription = session.subscribe(Arc::new(move |event| {
        sink.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.clone());
    }));
    session.set_steering_mode(maho_agent::types::QueueMode::All);
    assert_eq!(session.steering_mode(), maho_agent::types::QueueMode::All);
    let emitted = events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(emitted.iter().any(|event| matches!(
        event,
        AgentSessionEvent::SessionSettingsChanged { steering_mode, .. } if steering_mode == "all"
    )));
    assert_eq!(
        session.with_settings_manager(|manager| manager.get_string("steeringMode")),
        Some("all".to_owned())
    );
}

#[test]
fn auto_compaction_override_emits_settings_without_changing_persisted_defaults() {
    let session = test_session();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        lock(&sink).push(event.clone());
    }));
    session.set_auto_compaction_enabled(false);
    assert!(!session.auto_compaction_enabled());
    assert!(session.with_settings_manager(|manager| manager.get_value("compaction").is_none()));
    assert!(matches!(
        lock(&events).last(),
        Some(AgentSessionEvent::SessionSettingsChanged {
            auto_compaction_enabled: false,
            ..
        })
    ));
}

/// The user texts of the agent's native queues, steering then follow-up (the order a turn delivers them in).
fn native_queued_texts(session: &AgentSession) -> Vec<String> {
    let mut messages = session
        .agent
        .queued_messages(maho_agent::types::PendingQueue::Steering);
    messages.extend(
        session
            .agent
            .queued_messages(maho_agent::types::PendingQueue::FollowUp),
    );
    messages.iter().map(user_message_text).collect()
}

/// Delivers the native queue's next message as a turn would: the agent's `message_start` of that user message.
async fn deliver_next_queued(session: &AgentSession) {
    let message = session
        .agent
        .peek_queued_messages(true)
        .into_iter()
        .next()
        .expect("a queued message");
    assert!(session.agent.remove_queued_message(&message));
    session
        .process_agent_event(
            maho_agent::types::AgentEvent::MessageStart {
                message,
                streaming: None,
            },
            maho_ai::utils::abort::AbortController::new().signal(),
        )
        .await;
}

/// senpi test/suite/regressions/1971-queued-input-dequeue-edit.test.ts: "removes only the dequeued steer from
/// both queues and delivers the other".
#[tokio::test]
async fn dequeue_removes_only_that_steer_from_both_queues() {
    let session = test_session();
    session
        .steer("drop me", None, QueuedInputOptions::default())
        .await
        .expect("steer");
    session
        .steer("keep me", None, QueuedInputOptions::default())
        .await
        .expect("steer");
    let queued = session.get_queued_inputs();
    let (first, second) = (queued[0].clone(), queued[1].clone());
    assert!(first.queued_id.starts_with("q_") && first.queued_id[2..].parse::<u64>().is_ok());
    assert_ne!(second.queued_id, first.queued_id);

    assert_eq!(
        session.dequeue_queued_input(&first.queued_id, None),
        QueuedInputChange::Removed
    );
    assert_eq!(session.get_steering_messages(), ["keep me"]);
    assert_eq!(
        session
            .get_queued_inputs()
            .iter()
            .map(|input| input.queued_id.clone())
            .collect::<Vec<_>>(),
        std::slice::from_ref(&second.queued_id)
    );
    assert_eq!(native_queued_texts(&session), ["keep me"]);
    deliver_next_queued(&session).await;

    assert_eq!(
        session.dequeue_queued_input(&second.queued_id, None),
        QueuedInputChange::AlreadyDelivered
    );
    assert_eq!(
        session.dequeue_queued_input("q_999", None),
        QueuedInputChange::NotFound
    );
}

/// senpi 1971: "delivers the edited text in the input's original place".
#[tokio::test]
async fn an_edit_keeps_the_input_in_its_original_place() {
    let session = test_session();
    session
        .steer("first steer", None, QueuedInputOptions::default())
        .await
        .expect("steer");
    session
        .follow_up("typo follw-up", None, QueuedInputOptions::default())
        .await
        .expect("follow_up");
    let follow_up = session
        .get_queued_inputs()
        .into_iter()
        .find(|input| input.mode == StreamingBehavior::FollowUp)
        .expect("follow-up");

    assert_eq!(
        session.edit_queued_input(&follow_up.queued_id, "fixed follow-up", None),
        QueuedInputChange::Edited
    );
    assert_eq!(session.get_follow_up_messages(), ["fixed follow-up"]);
    assert_eq!(
        native_queued_texts(&session),
        ["first steer", "fixed follow-up"]
    );
}

/// senpi 1971: "tells two queued inputs with the same text apart".
#[tokio::test]
async fn two_queued_inputs_with_the_same_text_are_told_apart() {
    let session = test_session();
    session
        .steer("same", None, QueuedInputOptions::default())
        .await
        .expect("steer");
    session
        .steer("same", None, QueuedInputOptions::default())
        .await
        .expect("steer");
    let second = session.get_queued_inputs()[1].clone();

    assert_eq!(
        session.edit_queued_input(&second.queued_id, "changed", None),
        QueuedInputChange::Edited
    );
    assert_eq!(session.get_steering_messages(), ["same", "changed"]);
    assert_eq!(native_queued_texts(&session), ["same", "changed"]);
}

/// senpi test/suite/regressions/3459-queued-input-expected-revision.test.ts: "starts every queued input at
/// revision 1 and bumps it on each edit".
#[tokio::test]
async fn every_queued_input_starts_at_revision_one_and_each_edit_bumps_it() {
    let session = test_session();
    session
        .steer("draft", None, QueuedInputOptions::default())
        .await
        .expect("steer");
    let input = session.get_queued_inputs()[0].clone();
    assert_eq!(input.revision, 1);

    assert_eq!(
        session.edit_queued_input(&input.queued_id, "second", Some(1)),
        QueuedInputChange::Edited
    );
    assert_eq!(session.get_queued_inputs()[0].revision, 2);
    assert_eq!(
        session.edit_queued_input(&input.queued_id, "third", None),
        QueuedInputChange::Edited
    );
    assert_eq!(session.get_queued_inputs()[0].revision, 3);
    assert_eq!(native_queued_texts(&session), ["third"]);
}

/// senpi 3459: "refuses the second of two edits based on the same revision and keeps the first".
#[tokio::test]
async fn a_second_edit_on_the_same_revision_conflicts_and_the_first_is_kept() {
    let session = test_session();
    session
        .steer("draft", None, QueuedInputOptions::default())
        .await
        .expect("steer");
    let seen = session.get_queued_inputs()[0].clone();

    assert_eq!(
        session.edit_queued_input(&seen.queued_id, "client B", Some(seen.revision)),
        QueuedInputChange::Edited
    );
    assert_eq!(
        session.edit_queued_input(&seen.queued_id, "client A", Some(seen.revision)),
        QueuedInputChange::Conflict
    );
    let current = session.get_queued_inputs();
    assert_eq!(current.len(), 1);
    assert_eq!(
        (
            current[0].queued_id.as_str(),
            current[0].text.as_str(),
            current[0].revision
        ),
        (seen.queued_id.as_str(), "client B", 2)
    );
    assert_eq!(session.get_steering_messages(), ["client B"]);
    assert_eq!(native_queued_texts(&session), ["client B"]);
}

/// senpi 3459: "refuses a dequeue based on a revision another edit replaced, then removes it at the current
/// revision".
#[tokio::test]
async fn a_stale_dequeue_conflicts_and_the_current_revision_removes() {
    let session = test_session();
    session
        .follow_up("draft", None, QueuedInputOptions::default())
        .await
        .expect("follow_up");
    let seen = session.get_queued_inputs()[0].clone();
    assert_eq!(
        session.edit_queued_input(&seen.queued_id, "edited by B", Some(1)),
        QueuedInputChange::Edited
    );

    assert_eq!(
        session.dequeue_queued_input(&seen.queued_id, Some(1)),
        QueuedInputChange::Conflict
    );
    assert_eq!(session.get_follow_up_messages(), ["edited by B"]);
    assert_eq!(
        session.dequeue_queued_input(&seen.queued_id, Some(2)),
        QueuedInputChange::Removed
    );
    assert!(native_queued_texts(&session).is_empty());
}

/// senpi 3459: "answers not_found or already_delivered rather than conflict once the input is gone".
#[tokio::test]
async fn a_gone_input_answers_not_found_or_already_delivered_not_conflict() {
    let session = test_session();
    session
        .steer("removed first", None, QueuedInputOptions::default())
        .await
        .expect("steer");
    session
        .steer("delivered", None, QueuedInputOptions::default())
        .await
        .expect("steer");
    let queued = session.get_queued_inputs();
    let (removed, delivered) = (queued[0].clone(), queued[1].clone());
    assert_eq!(
        session.dequeue_queued_input(&removed.queued_id, None),
        QueuedInputChange::Removed
    );
    assert_eq!(
        session.edit_queued_input(&removed.queued_id, "late", Some(7)),
        QueuedInputChange::NotFound
    );
    deliver_next_queued(&session).await;
    assert_eq!(
        session.edit_queued_input(&delivered.queued_id, "late", Some(7)),
        QueuedInputChange::AlreadyDelivered
    );
    assert_eq!(
        session.dequeue_queued_input(&delivered.queued_id, Some(7)),
        QueuedInputChange::AlreadyDelivered
    );
}

/// senpi 3459: "refuses a stale revision on an input held back after a compaction, and edits it at the current
/// one".
#[tokio::test]
async fn a_deferred_post_compaction_input_is_revision_checked_and_edited() {
    let session = test_session();
    // The post-compaction window: queued input waits in the deferred lists until the next prompt starts.
    {
        let mut state = session.state();
        state.prompt_start_pending = true;
        state.post_compaction_assistant_generation = Some(0);
    }
    session
        .follow_up("deferred draft", None, QueuedInputOptions::default())
        .await
        .expect("follow_up");
    assert!(native_queued_texts(&session).is_empty());
    let seen = session.get_queued_inputs()[0].clone();
    assert_eq!(
        session.edit_queued_input(&seen.queued_id, "edited once", Some(1)),
        QueuedInputChange::Edited
    );

    assert_eq!(
        session.edit_queued_input(&seen.queued_id, "stale edit", Some(1)),
        QueuedInputChange::Conflict
    );
    assert_eq!(
        session.dequeue_queued_input(&seen.queued_id, Some(1)),
        QueuedInputChange::Conflict
    );
    let current = session.get_queued_inputs();
    assert_eq!(
        (current[0].text.as_str(), current[0].revision),
        ("edited once", 2)
    );
    assert_eq!(session.get_follow_up_messages(), ["edited once"]);
    assert_eq!(
        session.edit_queued_input(&seen.queued_id, "edited twice", Some(2)),
        QueuedInputChange::Edited
    );
    let current = session.get_queued_inputs();
    assert_eq!(
        (current[0].text.as_str(), current[0].revision),
        ("edited twice", 3)
    );
    let deferred = session
        .state()
        .post_compaction_deferred_follow_up_messages
        .clone();
    assert_eq!(
        deferred.iter().map(user_message_text).collect::<Vec<_>>(),
        ["edited twice"]
    );
}

/// senpi `getPendingInputs` with nothing in durable custody: no inputs, and every known id `not_admitted`.
#[tokio::test]
async fn pending_inputs_answer_every_known_id_not_admitted_when_nothing_is_held() {
    let session = test_session();
    session
        .steer("plain", None, QueuedInputOptions::default())
        .await
        .expect("steer");
    let snapshot = session
        .get_pending_inputs(&["c-1".to_owned(), "never-sent".to_owned()])
        .await
        .expect("snapshot");
    assert!(snapshot.inputs.is_empty());
    assert_eq!(snapshot.through_cursor, 0);
    assert!(!snapshot.lifetime_id.is_empty());
    assert_eq!(
        snapshot.outcomes,
        vec![
            crate::pending_input_session::PendingInputOutcome::NotAdmitted {
                client_message_id: "c-1".into()
            },
            crate::pending_input_session::PendingInputOutcome::NotAdmitted {
                client_message_id: "never-sent".into()
            },
        ]
    );
}

#[tokio::test]
async fn queued_user_start_updates_queue_before_message_event() {
    let session = test_session();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        lock(&sink).push(event.clone());
    }));
    session
        .steer("queued", None, QueuedInputOptions::default())
        .await
        .expect("steer");
    assert_eq!(session.get_steering_messages(), vec!["queued"]);
    session
        .process_agent_event(
            maho_agent::types::AgentEvent::MessageStart {
                message: make_user_message("queued", None, None),
                streaming: None,
            },
            maho_ai::utils::abort::AbortController::new().signal(),
        )
        .await;
    assert_eq!(session.pending_message_count(), 0);
    let events = lock(&events);
    assert!(
        matches!(&events[1], AgentSessionEvent::QueueUpdate { steering, .. } if steering.is_empty())
    );
    assert!(matches!(
        &events[2],
        AgentSessionEvent::Agent(maho_agent::types::AgentEvent::MessageStart { .. })
    ));
}

#[tokio::test]
async fn aborting_pending_input_emits_session_abort_once() {
    let session = test_session();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        lock(&sink).push(event.clone());
    }));
    session
        .follow_up("later", None, QueuedInputOptions::default())
        .await
        .expect("follow up");
    session.clear_queue(true);
    session.abort().await;
    session.abort().await;
    assert_eq!(
        lock(&events)
            .iter()
            .filter(|event| matches!(event, AgentSessionEvent::SessionAbort))
            .count(),
        1
    );
}

#[tokio::test]
async fn aborting_retry_backoff_emits_session_abort() {
    let session = test_session();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        lock(&sink).push(event.clone());
    }));
    let backoff = maho_ai::utils::abort::AbortController::new();
    session.state().retry_abort_controller = Some(backoff.clone());
    session.abort().await;
    assert!(backoff.signal().aborted());
    assert_eq!(
        lock(&events)
            .iter()
            .filter(|event| matches!(event, AgentSessionEvent::SessionAbort))
            .count(),
        1
    );
}

#[tokio::test]
async fn aborting_idle_compaction_emits_session_abort() {
    let session = test_session();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        lock(&sink).push(event.clone());
    }));
    session.state().compaction_abort_controller =
        Some(crate::compaction::lifecycle::CompactionAbortController::new());
    session.abort().await;
    assert_eq!(
        lock(&events)
            .iter()
            .filter(|event| matches!(event, AgentSessionEvent::SessionAbort))
            .count(),
        1
    );
}

/// senpi#7985: a person's kept input runs once - however its Stop's release and the run's end race - and only for
/// the run that Stop ended: a later abort of the same session finds no kept input to run.
#[tokio::test]
async fn a_kept_person_input_runs_once_and_never_on_a_later_abort() {
    let session = test_session_with_stream_function(false);
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = runs.clone();
    let pending = Arc::new(KeptPersonPending {
        ended: std::sync::atomic::AtomicBool::new(false),
        released: std::sync::atomic::AtomicBool::new(false),
        fired: std::sync::atomic::AtomicBool::new(false),
        session: Arc::new(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            None
        }),
    });
    *lock(&session.stop_kept_person_input) = Some(Arc::clone(&pending));
    pending.release();
    assert_eq!(
        runs.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "released before the run ended"
    );
    session.finish_user_abort(true).await;
    assert_eq!(
        runs.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the stopped run ended"
    );
    assert!(lock(&session.stop_kept_person_input).is_none());
    pending.release();
    pending.run_ended();
    session.finish_user_abort(true).await;
    assert_eq!(
        runs.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a later abort runs nothing"
    );
    session.dispose().await;
}

/// senpi#7985: a Stop that joins an open agent_end boundary ends no run of its own, yet its kept input is told the
/// run is over, so it starts once released instead of waiting for some later abort to find it.
#[tokio::test]
async fn a_stop_joining_an_open_agent_end_boundary_still_ends_its_kept_run() {
    let session = test_session_with_stream_function(false);
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = runs.clone();
    let pending = Arc::new(KeptPersonPending {
        ended: std::sync::atomic::AtomicBool::new(false),
        released: std::sync::atomic::AtomicBool::new(false),
        fired: std::sync::atomic::AtomicBool::new(false),
        session: Arc::new(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            None
        }),
    });
    *lock(&session.stop_kept_person_input) = Some(Arc::clone(&pending));
    pending.release();
    let boundary = session
        .state()
        .abort_provenance
        .begin_agent_end(Vec::new(), false, false);
    session.state().abort_provenance.end_agent_end(&boundary);
    tokio::time::timeout(std::time::Duration::from_secs(2), session.abort())
        .await
        .unwrap();
    assert_eq!(
        runs.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the joined abort ended the stopped run"
    );
    assert!(lock(&session.stop_kept_person_input).is_none());
    session.dispose().await;
}

/// senpi#7985: the kept run takes a person's steer and follow-ups in the order they arrived, not steers first, and
/// parks every other input out of it; what it parked goes back to the queue it was in afterwards.
#[tokio::test]
async fn a_kept_run_takes_the_persons_inputs_in_arrival_order_and_parks_the_rest() {
    let session = test_session();
    let person = QueuedInputOptions {
        source: Some(InputSource::Rpc),
        person_started: true,
        ..Default::default()
    };
    let automatic = QueuedInputOptions {
        source: Some(InputSource::Rpc),
        ..Default::default()
    };
    session
        .follow_up("person follow-up", None, person.clone())
        .await
        .expect("queued");
    session
        .follow_up("automatic follow-up", None, automatic.clone())
        .await
        .expect("queued");
    session
        .steer("person steer", None, person)
        .await
        .expect("queued");
    session
        .steer("automatic steer", None, automatic)
        .await
        .expect("queued");
    assert_eq!(
        native_queued_texts(&session),
        [
            "person steer",
            "automatic steer",
            "person follow-up",
            "automatic follow-up"
        ]
    );

    let parked = session.park_non_person_queued();

    assert_eq!(
        parked
            .iter()
            .map(|entry| user_message_text(&entry.message))
            .collect::<Vec<_>>(),
        ["automatic follow-up", "automatic steer"]
    );
    assert_eq!(
        native_queued_texts(&session),
        ["person follow-up", "person steer"]
    );

    // The kept run delivers both; the parked input goes back to the queue it was in.
    deliver_next_queued(&session).await;
    deliver_next_queued(&session).await;
    assert!(
        session.state().person_queued_ids.is_empty(),
        "delivered input leaves the person set"
    );
    session.restore_parked_queued(parked);
    assert_eq!(
        native_queued_texts(&session),
        ["automatic steer", "automatic follow-up"]
    );
}

/// senpi#7985: input parked for a kept run that a clear (or a session replacement) dropped meanwhile does not come
/// back into the agent's queue.
#[tokio::test]
async fn parked_input_cleared_during_the_kept_run_is_not_put_back() {
    let session = test_session();
    session
        .follow_up(
            "person",
            None,
            QueuedInputOptions {
                source: Some(InputSource::Rpc),
                person_started: true,
                ..Default::default()
            },
        )
        .await
        .expect("queued");
    session
        .follow_up(
            "automatic",
            None,
            QueuedInputOptions {
                source: Some(InputSource::Rpc),
                ..Default::default()
            },
        )
        .await
        .expect("queued");
    let parked = session.park_non_person_queued();
    assert_eq!(parked.len(), 1);
    session.clear_queue(false);
    session.restore_parked_queued(parked);
    assert!(native_queued_texts(&session).is_empty());
    assert!(session.get_queued_input_order().is_empty());
}

/// senpi#7985: a kept run whose person input is gone by the time it holds admission admits no human input, starts
/// no run on what is left of the queue, and parks nothing.
#[tokio::test]
async fn a_kept_run_with_no_person_input_left_admits_nothing_and_starts_no_run() {
    let session = test_session();
    session
        .follow_up(
            "person",
            None,
            QueuedInputOptions {
                source: Some(InputSource::Rpc),
                person_started: true,
                ..Default::default()
            },
        )
        .await
        .expect("queued");
    session
        .follow_up(
            "automatic",
            None,
            QueuedInputOptions {
                source: Some(InputSource::Rpc),
                ..Default::default()
            },
        )
        .await
        .expect("queued");
    // The person's input reaches a turn after the pre-check passed and before the run holds admission.
    deliver_next_queued(&session).await;
    assert!(!session.person_input_queued());
    assert!(session.agent.has_queued_messages());
    assert!(!session.requires_human_continuation());
    let admitted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = admitted.clone();
    let _unsubscribe = session.on_human_input_admitted(std::sync::Arc::new(move |_event| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));

    let parked = session.continue_kept_person_queue().await;

    assert!(parked.is_empty());
    assert_eq!(admitted.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(!session.agent_run_active.load(Ordering::SeqCst));
    assert_eq!(native_queued_texts(&session), ["automatic"]);
}

/// senpi#7985: whether a queued input is a person's follows its source: a TUI submit always is, RPC input only from
/// a connection attributed to the user, an extension's never - through `prompt()` as through `steer`/`follow_up`.
#[tokio::test]
async fn queued_input_is_a_persons_by_its_source_and_attribution() {
    let session = retry_session(Vec::new(), 0);
    session.state().prompt_start_pending = true;
    for (text, source, person_started) in [
        ("rpc user prompt", Some(InputSource::Rpc), true),
        ("rpc agent prompt", Some(InputSource::Rpc), false),
        ("tui prompt", Some(InputSource::Interactive), false),
        ("extension prompt", Some(InputSource::Extension), false),
    ] {
        let queued = session
            .prompt(
                text,
                PromptOptions {
                    streaming_behavior: Some(StreamingBehavior::FollowUp),
                    source,
                    person_started,
                    client_message_id: Some(format!("id:{text}")),
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(queued, Ok(PromptDisposition::Queued), "{text}");
    }
    session.state().prompt_start_pending = false;
    // A prompt queued behind a turn keeps the clientMessageId it came with, as steer and follow_up do: it is what a
    // Stop with `keepQueued` names the kept input by.
    let recorded: Vec<(String, Option<String>)> = session
        .get_queued_input_order()
        .into_iter()
        .map(|input| (input.text, input.client_message_id))
        .collect();
    let expected: Vec<(String, Option<String>)> = [
        "rpc user prompt",
        "rpc agent prompt",
        "tui prompt",
        "extension prompt",
    ]
    .into_iter()
    .map(|text| (text.to_owned(), Some(format!("id:{text}"))))
    .collect();
    assert_eq!(recorded, expected);
    session
        .follow_up("tui follow-up", None, QueuedInputOptions::default())
        .await
        .expect("queued");
    session
        .follow_up(
            "rpc agent follow-up",
            None,
            QueuedInputOptions {
                source: Some(InputSource::Rpc),
                ..Default::default()
            },
        )
        .await
        .expect("queued");
    let persons: Vec<String> = {
        let state = session.state();
        state
            .queued_input_order
            .iter()
            .filter(|input| state.person_queued_ids.contains(&input.queued_id))
            .map(|input| input.text.clone())
            .collect()
    };
    assert_eq!(persons, ["rpc user prompt", "tui prompt", "tui follow-up"]);
    session.dispose().await;
}

/// senpi#7861 rpc-abort-keep-queued.test.ts: `abort { keepQueued }` ends a hung run exactly as a plain abort, and
/// the follow_up queued behind it starts the next turn by itself; without it the follow_up waits and no turn starts.
#[tokio::test]
async fn abort_keep_queued_runs_the_follow_up_queued_behind_the_aborted_run() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider};
    for keep in [true, false] {
        let (started, entered) = tokio::sync::oneshot::channel();
        let started = Arc::new(Mutex::new(Some(started)));
        let (release, released) = tokio::sync::watch::channel(false);
        // The first request hangs until the test releases it after the abort; every later one answers at once.
        let provider = faux_provider(RegisterFauxProviderOptions {
            scheduler_hook: Some(Arc::new(move || {
                let started = started.clone();
                let mut released = released.clone();
                Box::pin(async move {
                    let first = lock(&started).take();
                    if let Some(started) = first {
                        started.send(()).expect("observer");
                        released
                            .wait_for(|released| *released)
                            .await
                            .expect("release");
                    }
                })
            })),
            ..Default::default()
        })
        .expect("valid faux provider");
        provider.set_responses(vec![
            maho_ai::providers::faux::faux_assistant_message("never answered", Default::default())
                .into(),
            maho_ai::providers::faux::faux_assistant_message(
                "kept input answered",
                Default::default(),
            )
            .into(),
        ]);
        let session = test_session_with_stream_function(false);
        session
            .agent
            .set_model(provider.get_model(Some("faux-1")).expect("model"));
        let mut runtime = session.model_runtime().clone();
        runtime.register_native_provider(provider.provider.clone());
        runtime
            .register_provider(
                "faux",
                crate::provider_composer::ProviderConfigInput {
                    config: crate::model_config_schema::ModelsJsonProvider {
                        api_key: Some("faux-test".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .expect("auth");
        route_agent_stream_to_model_runtime(&session);
        let (idle_tx, mut idle) = tokio::sync::mpsc::unbounded_channel();
        let _subscription = session.subscribe(Arc::new(move |event| {
            if matches!(event, AgentSessionEvent::AgentIdle) {
                let _sent = idle_tx.send(());
            }
        }));
        let drive = async {
            entered
                .await
                .expect("the first request reached the provider");
            session
                .follow_up("run me next", None, QueuedInputOptions::default())
                .await
                .expect("queued behind the run");
            tokio::join!(
                async {
                    if keep {
                        session.abort_keep_queued().await;
                    } else {
                        session.abort().await;
                    }
                },
                async {
                    tokio::task::yield_now().await;
                    release.send_replace(true);
                }
            );
        };
        let (_prompted, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(session.prompt("hang", Default::default()), drive)
        })
        .await
        .expect("the abort ends the hung run");
        if keep {
            let bound = std::time::Duration::from_secs(30);
            while provider.get_call_log().len() < 2 || session.is_streaming() {
                tokio::time::timeout(bound, idle.recv())
                    .await
                    .expect("the kept input's turn settles")
                    .expect("idle channel");
            }
            assert_eq!(provider.get_call_log().len(), 2);
            assert_eq!(session.pending_message_count(), 0);
            let transcript =
                serde_json::to_string(&session.with_session_manager(|manager| manager.entries()))
                    .expect("entries");
            assert!(transcript.contains("run me next"));
            assert!(transcript.contains("kept input answered"));
        } else {
            assert_eq!(provider.get_call_log().len(), 1);
            assert_eq!(session.pending_message_count(), 1);
        }
        session.dispose().await;
    }
}

#[test]
fn clamping_prefers_the_next_higher_available_level() {
    let available = [
        ModelThinkingLevel::Off,
        ModelThinkingLevel::Low,
        ModelThinkingLevel::Max,
    ];
    assert_eq!(
        clamp_thinking_level(ModelThinkingLevel::Medium, &available),
        ModelThinkingLevel::Max
    );
    assert_eq!(
        clamp_thinking_level(ModelThinkingLevel::Minimal, &available),
        ModelThinkingLevel::Low
    );
    assert_eq!(
        clamp_thinking_level(ModelThinkingLevel::Off, &available),
        ModelThinkingLevel::Off
    );
    assert_eq!(
        clamp_thinking_level(ModelThinkingLevel::Max, &[ModelThinkingLevel::Off]),
        ModelThinkingLevel::Off
    );
}

#[test]
fn only_non_off_levels_reach_the_thinking_level_event() {
    assert_eq!(
        thinking_level_from_model_level(ModelThinkingLevel::Off),
        None
    );
    assert_eq!(
        thinking_level_from_model_level(ModelThinkingLevel::High),
        Some(ThinkingLevel::High)
    );
}

#[test]
fn a_non_reasoning_model_supports_no_thinking() {
    let session = test_session();
    assert!(!session.supports_thinking());
    assert_eq!(session.cycle_thinking_level(), None);
    assert_eq!(
        session.get_available_thinking_levels(),
        vec![ModelThinkingLevel::Off]
    );
}

#[test]
fn a_model_switch_clamps_the_default_to_the_supported_levels() {
    let session = test_session();
    assert_eq!(
        session
            .get_thinking_for_model_switch(&test_model(), None, None)
            .0,
        ModelThinkingLevel::Off
    );
    assert_eq!(
        session.get_thinking_for_model_switch(&test_model(), Some(ModelThinkingLevel::Xhigh), None),
        (
            ModelThinkingLevel::Off,
            Some(explicit_thinking_selection(ModelThinkingLevel::Off))
        )
    );
}

#[test]
fn a_models_thinking_level_names_the_candidate_it_came_from() {
    use crate::session_thinking_memory::ThinkingLevelSource;
    let session = test_session();
    let mut reasoning = test_model();
    reasoning.id = "faux-other".into();
    reasoning.reasoning = true;
    let mut plain = test_model();
    plain.id = "faux-plain".into();
    let (level, source, _) = session.thinking_level_for_model(&reasoning);
    assert_eq!(
        (level, source),
        (ModelThinkingLevel::Medium, ThinkingLevelSource::Default)
    );
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "modelThinkingLevels".into(),
            serde_json::json!({"faux/faux-other": "low", "faux/faux-plain": "high"}),
        )]));
    });
    let (level, source, _) = session.thinking_level_for_model(&reasoning);
    assert_eq!(
        (level, source),
        (ModelThinkingLevel::Low, ThinkingLevelSource::Global)
    );
    // A remembered level the model cannot run is clamped, and says so.
    let (level, source, available) = session.thinking_level_for_model(&plain);
    assert_eq!(
        (level, source, available),
        (
            ModelThinkingLevel::Off,
            ThinkingLevelSource::Clamped,
            vec![ModelThinkingLevel::Off]
        )
    );
}

#[test]
fn continue_from_leaf_refuses_an_empty_session_and_a_prompt_leaf() {
    use crate::continue_from_leaf::ContinueFromLeafCode;
    let session = test_session();
    assert_eq!(
        session
            .continue_from_leaf_refusal()
            .map(|refusal| refusal.code),
        Some(ContinueFromLeafCode::NothingToContinue)
    );
    let prompt: AgentMessage = serde_json::from_value(
        serde_json::json!({"role": "user", "content": "hi", "timestamp": 0}),
    )
    .expect("message");
    session.agent.set_messages(vec![prompt]);
    assert_eq!(
        session
            .continue_from_leaf_refusal()
            .map(|refusal| refusal.code),
        Some(ContinueFromLeafCode::LeafNotAssistant)
    );
}

fn reasoning_faux_session(models: Vec<(&str, u64)>) -> (AgentSession, Vec<Model>) {
    use maho_ai::providers::faux::{
        FauxModelDefinition, RegisterFauxProviderOptions, faux_provider,
    };
    let provider = faux_provider(RegisterFauxProviderOptions {
        models: Some(
            models
                .into_iter()
                .map(|(id, window)| FauxModelDefinition {
                    id: id.to_owned(),
                    reasoning: Some(true),
                    context_window: Some(window),
                    max_tokens: Some(1_024),
                    ..Default::default()
                })
                .collect(),
        ),
        ..Default::default()
    })
    .expect("valid faux provider");
    let session = test_session();
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    let models = provider.models.clone();
    session.agent.set_model(models[0].clone());
    (session, models)
}

#[tokio::test]
async fn a_thinking_change_dispatches_thinking_level_select_to_extensions() {
    let (session, _) = reasoning_faux_session(vec![("think-1", 128_000)]);
    session.agent.set_thinking_level(ModelThinkingLevel::Low);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:thinking>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::ThinkingLevelSelect,
        vec![Arc::new(move |event, _| {
            if let maho_ext_api::ExtensionEvent::ThinkingLevelSelect {
                level,
                previous_level,
            } = event
            {
                let _ = sender.send((*level, *previous_level));
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session.set_session_thinking_level(ModelThinkingLevel::High);
    let received = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
        .await
        .expect("bounded dispatch");
    session.dispose().await;
    assert_eq!(
        received,
        Some((ModelThinkingLevel::High, ModelThinkingLevel::Low))
    );
}

#[tokio::test]
async fn a_persistent_thinking_change_records_selection_and_global_defaults() {
    let (session, models) = reasoning_faux_session(vec![("think-1", 128_000)]);
    session.set_thinking_level(ModelThinkingLevel::High);
    assert_eq!(
        session.thinking_selection(),
        Some(explicit_thinking_selection(ModelThinkingLevel::High))
    );
    let key = format!("{}/{}", models[0].provider, models[0].id);
    let (default, last_on) = session.with_settings_manager(|manager| {
        (
            manager.get_string("defaultThinkingLevel"),
            manager
                .get_value("modelLastOnThinkingLevels")
                .and_then(|levels| levels.get(&key))
                .cloned(),
        )
    });
    assert_eq!(default.as_deref(), Some("high"));
    assert_eq!(last_on, Some(Value::from("high")));
    let entry = session
        .with_session_manager(|manager| manager.entries())
        .into_iter()
        .rev()
        .find(|entry| entry["type"] == "thinking_level_change")
        .expect("thinking entry");
    assert_eq!(
        entry["thinkingSelection"],
        serde_json::json!({"level": "high", "source": "explicit"})
    );
}

#[tokio::test]
async fn an_astra_thinking_change_sets_the_reasoning_baseline_and_configuration_update() {
    let (session, mut models) = reasoning_faux_session(vec![("think-1", 128_000)]);
    let mut astra = models.remove(0);
    astra.id = "gpt-6-astra".to_owned();
    astra.provider = "openai".to_owned();
    session.agent.set_model(astra);
    session.agent.set_thinking_level(ModelThinkingLevel::Medium);
    session.set_session_thinking_level(ModelThinkingLevel::High);
    assert_eq!(
        session.agent.reasoning_baseline().as_deref(),
        Some("medium")
    );
    let entries = session.with_session_manager(|manager| manager.entries());
    assert!(
        entries
            .iter()
            .any(|entry| entry["type"] == "configuration_update"
                && entry["reasoning"]["effort"] == "high")
    );
    assert!(
        session
            .messages()
            .iter()
            .any(|message| message.role() == "configurationUpdate")
    );
}

#[test]
fn a_remembered_level_becomes_an_explicit_selection_on_model_switch() {
    let (session, models) = reasoning_faux_session(vec![("think-1", 128_000)]);
    session.with_settings_manager_mut(|manager| manager.set(crate::settings_manager::SettingsScope::Global,
        &Map::from_iter([("modelThinkingLevels".to_owned(), serde_json::json!({ format!("{}/{}", models[0].provider, models[0].id): "low" }))])))
        .expect("settings");
    assert_eq!(
        session.get_thinking_for_model_switch(&models[0], None, None),
        (
            ModelThinkingLevel::Low,
            Some(explicit_thinking_selection(ModelThinkingLevel::Low))
        )
    );
}

#[tokio::test]
async fn cycling_applies_the_favorite_entry_thinking_level() {
    let (session, models) =
        reasoning_faux_session(vec![("think-1", 128_000), ("think-2", 128_000)]);
    session.state().uses_default_stream_function = false;
    session.set_favorite_models(
        models
            .iter()
            .map(|model| SessionModelEntry {
                model: model.clone(),
                thinking_level: (model.id == "think-2").then_some(ThinkingLevel::High),
                thinking_selection: None,
                service_tier: None,
            })
            .collect(),
    );
    let result = session
        .cycle_model(true)
        .await
        .expect("cycle")
        .expect("result");
    assert_eq!(result.model.id, "think-2");
    assert_eq!(session.thinking_level(), ModelThinkingLevel::High);
    assert_eq!(
        session.thinking_selection(),
        Some(explicit_thinking_selection(ModelThinkingLevel::High))
    );
}

/// senpi#3839: a favorite cycle that the `model_select` hook pushes over the target's budget must leave the active
/// model's thinking level and the session history as they were.
#[tokio::test]
async fn a_cycle_rejected_after_model_select_leaves_thinking_and_history_alone() {
    let (session, models) =
        reasoning_faux_session(vec![("think-1", 128_000), ("think-2", 128_000)]);
    session.state().uses_default_stream_function = false;
    session.set_session_thinking_level(ModelThinkingLevel::High);
    session.set_favorite_models(
        models
            .iter()
            .map(|model| SessionModelEntry {
                model: model.clone(),
                thinking_level: (model.id == "think-2").then_some(ThinkingLevel::Low),
                thinking_selection: None,
                service_tier: None,
            })
            .collect(),
    );
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:model-select-growth>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::ModelSelect,
        vec![Arc::new(|_, _| {
            Box::pin(async {
                Ok(maho_ext_api::EventResult::ModelSelect(
                    maho_ext_api::ModelSelectEventResult {
                        system_prompt: Some(Some("large ".repeat(400_000))),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let before = session.with_session_manager(|manager| manager.entries().len());
    let selection_before = session.thinking_selection();

    let result = session.cycle_model(true).await;

    assert!(result.is_err(), "{result:?}");
    assert_eq!(session.model().id, "think-1");
    assert_eq!(session.thinking_level(), ModelThinkingLevel::High);
    assert_eq!(session.thinking_selection(), selection_before);
    let appended: Vec<String> = session
        .with_session_manager(|manager| manager.entries())
        .into_iter()
        .skip(before)
        .filter_map(|entry| entry["type"].as_str().map(str::to_owned))
        .filter(|kind| kind == "model_change" || kind == "thinking_level_change")
        .collect();
    assert!(appended.is_empty(), "{appended:?}");
    session.dispose().await;
}

#[tokio::test]
async fn cycling_to_a_single_inadmissible_alternative_surfaces_the_budget_error() {
    let (session, models) =
        reasoning_faux_session(vec![("think-1", 128_000), ("think-tiny", 1_000)]);
    session.state().uses_default_stream_function = false;
    session.set_favorite_models(
        models
            .iter()
            .map(|model| SessionModelEntry {
                model: model.clone(),
                thinking_level: None,
                thinking_selection: None,
                service_tier: None,
            })
            .collect(),
    );
    let result = session.cycle_model(true).await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(session.model().id, "think-1");
}

#[test]
fn favorites_are_narrowed_by_the_scoped_set() {
    let session = test_session();
    let model = test_model();
    session.set_favorite_models(vec![SessionModelEntry {
        model: model.clone(),
        thinking_level: None,
        thinking_selection: None,
        service_tier: None,
    }]);
    session.set_scoped_models(vec![SessionModelEntry {
        model: model.clone(),
        thinking_level: None,
        thinking_selection: None,
        service_tier: None,
    }]);
    assert_eq!(session.favorite_models().len(), 1);
}

#[test]
fn a_favorite_outside_the_catalog_is_dropped() {
    let session = test_session();
    session.set_favorite_models(vec![SessionModelEntry {
        model: test_model(),
        thinking_level: None,
        thinking_selection: None,
        service_tier: None,
    }]);
    assert!(session.get_current_favorite_models().is_empty());
}

/// senpi `_emitServerFallbackAborted`: `chainConfigured` comes from the controller's canonical
/// chains, so a chain keyed by the bare model family counts for the session model.
#[tokio::test]
async fn server_fallback_abort_reports_a_family_keyed_chain_as_configured() {
    let session = retry_session(Vec::new(), 1);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "retry".to_owned(),
            serde_json::json!({"enabled":true,"modelFallback":true,"fallbackChains":{"faux":["faux/faux-1"]}}),
        )]))
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::ServerFallbackAborted {
            chain_configured, ..
        } = event
        {
            lock(&sink).push(*chain_configured);
        }
    }));
    let mut message = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    maho_ai::utils::server_fallback_receipt::apply_server_fallback_abort(
        &mut message,
        &maho_ai::utils::server_fallback_receipt::ServerFallbackReceipt {
            from: "faux-1".to_owned(),
            to: "faux-2".to_owned(),
        },
    );
    session.emit_server_fallback_aborted(&message);
    assert_eq!(*lock(&events), vec![true]);
}

#[test]
fn a_message_without_the_fallback_receipt_emits_nothing() {
    let session = test_session();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let _subscription = session.subscribe(Arc::new(move |event| {
        sink.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.clone());
    }));
    let message: maho_ai::types::AssistantMessage = serde_json::from_value(serde_json::json!({
        "content": [], "api": "faux", "provider": "faux", "model": "faux-1",
        "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } },
        "stopReason": "error", "timestamp": 0
    }))
    .expect("assistant");
    session.emit_server_fallback_aborted(&message);
    assert!(
        events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );
}

#[test]
fn session_stats_aggregate_over_entries() {
    let session = test_session();
    session.append_session_entry(serde_json::json!({
        "id": "u1", "type": "message", "timestamp": "2026-01-01T00:00:00.000Z",
        "message": { "role": "user", "content": [{ "type": "text", "text": "hi" }], "timestamp": 0 }
    }));
    session.append_session_entry(serde_json::json!({
        "id": "a1", "type": "message", "timestamp": "2026-01-01T00:00:01.000Z",
        "message": { "role": "assistant", "content": [{ "type": "text", "text": "hello" }], "api": "faux",
            "provider": "faux", "model": "faux-1", "stopReason": "stop", "timestamp": 1,
            "usage": { "input": 10, "output": 5, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 15,
                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0.5 } } }
    }));
    let stats = session.get_session_stats();
    assert_eq!(stats.user_messages, 1);
    assert_eq!(stats.assistant_messages, 1);
    assert_eq!(stats.total_messages, 2);
    assert_eq!(stats.tokens.input, 10);
    assert_eq!(stats.tokens.output, 5);
    assert_eq!(stats.tokens.total, 15);
    assert_eq!(stats.cost, 0.5);
    assert!(!stats.cost_unknown);

    session.append_session_entry(serde_json::json!({
        "id": "a2", "type": "message", "timestamp": "2026-01-01T00:00:02.000Z",
        "message": { "role": "assistant", "content": [{ "type": "text", "text": "unpriced" }], "api": "faux",
            "provider": "faux", "model": "faux-unpriced", "stopReason": "stop", "timestamp": 2,
            "usage": { "input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 2, "costUnknown": true,
                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } } }
    }));
    let stats = session.get_session_stats();
    assert!(stats.cost_unknown);
}

#[test]
fn message_fingerprint_formats_correctly() {
    let msg = AgentMessage::Llm(maho_ai::types::Message::User(maho_ai::types::UserMessage {
        client_message_id: None,
        content: maho_ai::types::UserContent::Text("hello".to_owned()),
        timestamp: 0,
    }));
    assert_eq!(
        message_fingerprint(Some(&msg)),
        "5::::undefined:undefined:false"
    );

    let mut asst = maho_ai::types::AssistantMessage {
        credential_served_recently: None,
        content: vec![maho_ai::types::ContentBlock::text("answer")],
        api: "a".into(),
        provider: "p".into(),
        model: "m".into(),
        response_model: None,
        response_id: None,
        thinking_level: None,
        provider_thinking_level: None,
        diagnostics: None,
        usage: maho_ai::types::Usage {
            input: 10,
            output: 20,
            total_tokens: 30,
            context_usage: Some(Some(maho_ai::types::ContextUsage {
                input: 15,
                output: 5,
            })),
            ..Default::default()
        },
        stop_reason: maho_ai::types::StopReason::Stop,
        stop_details: None,
        deferred: None,
        error_message: None,
        error_cause: None,
        provider_diagnostic: None,
        abort_source: None,
        failure_source: None,
        raw_stop_reason: None,
        end_turn: None,
        prompt_cache_diagnostics: None,
        prompt_cache_breakpoint: None,
        timing: None,
        timestamp: 1,
    };
    let asst_msg = AgentMessage::Llm(maho_ai::types::Message::Assistant(std::sync::Arc::new(
        asst.clone(),
    )));
    assert_eq!(
        message_fingerprint(Some(&asst_msg)),
        "7:10:20:30:15:5:false"
    );

    asst.usage.context_usage = Some(None);
    let asst_null = AgentMessage::Llm(maho_ai::types::Message::Assistant(std::sync::Arc::new(
        asst,
    )));
    assert_eq!(
        message_fingerprint(Some(&asst_null)),
        "7:10:20:30:undefined:undefined:true"
    );
}

#[test]
fn session_stats_incremental_fold_matches_full_scan() {
    let session = test_session();
    let full_scan = |session: &AgentSession| {
        session.state().session_stats_cache = None;
        session.get_session_stats()
    };
    let assistant = |id: &str, input: u64, tool_call: bool| {
        let mut content = vec![serde_json::json!({ "type": "text", "text": "ok" })];
        if tool_call {
            content.push(serde_json::json!({ "type": "toolCall", "id": format!("c-{id}"), "name": "read", "arguments": {} }));
        }
        serde_json::json!({
            "id": id, "type": "message", "timestamp": "2026-01-01T00:00:01.000Z",
            "message": { "role": "assistant", "content": content, "api": "faux",
                "provider": "faux", "model": "faux-1", "stopReason": "stop", "timestamp": 1,
                "usage": { "input": input, "output": 5, "cacheRead": 2, "cacheWrite": 1, "totalTokens": input + 8,
                    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0.25 } } }
        })
    };
    let user = |id: &str| {
        serde_json::json!({
            "id": id, "type": "message", "timestamp": "2026-01-01T00:00:00.000Z",
            "message": { "role": "user", "content": [{ "type": "text", "text": "hi" }], "timestamp": 0 }
        })
    };
    let tool_result = |id: &str| {
        serde_json::json!({
            "id": id, "type": "message", "timestamp": "2026-01-01T00:00:02.000Z",
            "message": { "role": "toolResult", "toolCallId": "c", "toolName": "read",
                "content": [{ "type": "text", "text": "r" }], "isError": false, "timestamp": 2 }
        })
    };
    let steps: Vec<Vec<Value>> = vec![
        vec![user("u1")],
        vec![assistant("a1", 10, true), tool_result("t1")],
        vec![assistant("a2", 7, false)],
        vec![
            serde_json::json!({ "id": "s1", "type": "session_info", "timestamp": "2026-01-01T00:00:03.000Z", "name": "x" }),
        ],
        vec![
            user("u2"),
            assistant("a3", 3, true),
            tool_result("t2"),
            user("u3"),
        ],
    ];
    let mut previous = session.get_session_stats();
    for step in steps {
        for entry in step {
            session.append_session_entry(entry);
        }
        previous = session.get_session_stats();
        assert_eq!(previous, full_scan(&session));
    }
    assert_eq!(previous.total_messages, 8);
    assert_eq!(previous.tool_calls, 2);
    assert_eq!(previous.tool_results, 2);
    assert_eq!(previous.tokens.input, 20);

    // A session switch must rescan rather than fold onto the previous session's totals.
    session.with_session_manager_mut(|manager| manager.new_session(None));
    session.append_session_entry(user("n1"));
    let switched = session.get_session_stats();
    assert_eq!(switched, full_scan(&session));
    assert_eq!(switched.total_messages, 1);
    assert_eq!(switched.tokens.input, 0);
    session.append_session_entry(assistant("n2", 4, false));
    let appended = session.get_session_stats();
    assert_eq!(appended, full_scan(&session));
    assert_eq!(appended.tokens.input, 4);
}

#[test]
fn forking_lists_user_messages_in_order() {
    let session = test_session();
    session.append_session_entry(serde_json::json!({
        "id": "u1", "type": "message", "timestamp": "2026-01-01T00:00:00.000Z",
        "message": { "role": "user", "content": [{ "type": "text", "text": "first" }], "timestamp": 0 }
    }));
    session.append_session_entry(serde_json::json!({
        "id": "u2", "type": "message", "timestamp": "2026-01-01T00:00:01.000Z",
        "message": { "role": "user", "content": [{ "type": "text", "text": "second" }], "timestamp": 1 }
    }));
    assert_eq!(
        session.get_user_messages_for_forking(),
        vec![
            ("u1".to_owned(), "first".to_owned()),
            ("u2".to_owned(), "second".to_owned())
        ]
    );
}

#[test]
fn a_model_with_a_context_window_reports_usage() {
    let session = test_session();
    assert!(
        session.get_context_usage().is_none(),
        "the default agent model has no context window"
    );
    session.agent().set_model(test_model());
    let usage = session.get_context_usage().expect("usage");
    assert_eq!(usage.context_window, 128_000);
    assert!(usage.tokens.is_some());
}

#[test]
fn exporting_uses_selected_leaf_and_empty_selection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let session = test_session();
    let selected = session.with_session_manager_mut(|manager| {
        let selected = manager
            .append_message(serde_json::json!({"role":"user","content":"selected","timestamp":0}));
        manager
            .append_message(serde_json::json!({"role":"user","content":"abandoned","timestamp":1}));
        selected["id"].as_str().expect("id").to_owned()
    });
    for leaf in [Some(selected.as_str()), None] {
        session
            .with_session_manager_mut(|manager| manager.set_leaf(leaf))
            .expect("leaf");
        let path = dir.path().join("selected.jsonl");
        session
            .export_to_jsonl(Some(path.to_str().expect("path")))
            .expect("export");
        let entries = crate::session_manager::load_entries_from_file(path.to_str().expect("path"));
        assert_eq!(entries.len(), if leaf.is_some() { 2 } else { 1 });
        if leaf.is_some() {
            assert_eq!(entries[1]["id"], selected);
        }
    }
}

#[test]
fn exporting_linearizes_the_branch_parent_ids() {
    let dir = tempfile::tempdir().expect("tempdir");
    let session = test_session();
    session.append_session_entry(serde_json::json!({
        "id": "u1", "type": "message", "timestamp": "2026-01-01T00:00:00.000Z",
        "message": { "role": "user", "content": [{ "type": "text", "text": "hi" }], "timestamp": 0 }
    }));
    let path = dir.path().join("out.jsonl");
    let written = session
        .export_to_jsonl(Some(path.to_str().expect("path")))
        .expect("export");
    let content = std::fs::read_to_string(&written).expect("read");
    let mut lines = content.lines();
    let header: Value = serde_json::from_str(lines.next().expect("header")).expect("header json");
    assert_eq!(header.get("type").and_then(Value::as_str), Some("session"));
    let first: Value = serde_json::from_str(lines.next().expect("entry")).expect("entry json");
    assert!(first.get("parentId").expect("parentId").is_null());
}

#[test]
fn the_session_name_change_is_published() {
    let session = test_session();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let _subscription = session.subscribe(Arc::new(move |event| {
        sink.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.clone());
    }));
    session.set_session_name("lane 21");
    assert_eq!(session.session_name(), Some("lane 21".to_owned()));
    assert!(
        events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|event| matches!(
                event,
                AgentSessionEvent::SessionInfoChanged { name } if name.as_deref() == Some("lane 21")
            ))
    );
}

fn test_tool(name: &str) -> AgentTool {
    let tool = maho_ai::types::Tool {
        name: name.to_owned(),
        description: format!("{name} tool"),
        parameters: serde_json::json!({ "type": "object" }),
        output_schema: None,
        freeform: None,
        constrained_sampling: None,
    };
    AgentTool {
        label: name.to_owned(),
        prepare_arguments: None,
        execute: Arc::new(|_, _, _, _| Box::pin(async { AgentToolResult::text("ok") })),
        replay: None,
        execution_mode: None,
        tool,
    }
}

#[tokio::test]
async fn direct_tool_execution_validates_and_coerces_prepared_arguments() {
    let session = test_session();
    let mut tool = test_tool("validated");
    tool.tool.parameters = serde_json::json!({"type":"object", "properties":{"count":{"type":"number"}}, "required":["count"]});
    tool.execute = Arc::new(|_, args, _, _| {
        Box::pin(async move {
            AgentToolResult {
                details: args,
                terminate: Some(true),
                ..AgentToolResult::text("executed")
            }
        })
    });
    session.agent().set_tools(vec![tool]);
    let error = session
        .execute_tool("validated", serde_json::json!({}), Default::default())
        .await
        .expect_err("required argument");
    assert_eq!(error.code, "invalid_params");
    assert_eq!(error.tool_name, "validated");
    let result = session
        .execute_tool(
            "validated",
            serde_json::json!({"count":"3"}),
            Default::default(),
        )
        .await
        .expect("coerced argument");
    assert_eq!(result.details, serde_json::json!({"count":3}));
    assert_eq!(result.terminate, Some(true));
}

#[tokio::test]
async fn next_turn_asides_stay_out_of_history_until_admitted() {
    let session = test_session();
    session.agent().set_model(test_model());
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    maho_ext_api::ExtensionActions::send_message(
        &actions,
        maho_ext_api::CustomMessage {
            custom_type: "aside".to_owned(),
            content: vec![maho_tools::definition::ToolContent::text(
                "x".repeat(600_000),
            )],
            display: false,
            details: None,
        },
        maho_ext_api::SendMessageOptions {
            deliver_as: Some(maho_ext_api::DeliverAs::NextTurn),
            trigger_turn: false,
        },
    )
    .expect("queue aside");
    assert!(session.messages().is_empty());
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .is_empty()
    );
    assert_eq!(session.state().pending_next_turn_messages.len(), 1);
    let additions = session.state().pending_next_turn_messages.clone();
    assert!(
        session
            .enforce_final_provider_admission(&additions)
            .await
            .is_err()
    );
    assert_eq!(session.state().pending_next_turn_messages.len(), 1);
    assert!(
        session
            .enforce_final_provider_admission(&[make_user_message(
                &"x".repeat(600_000),
                None,
                None
            )])
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn prompt_delivers_next_turn_aside_once_after_user_message() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "reply",
            Default::default(),
        )],
        0,
    );
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    maho_ext_api::ExtensionActions::send_message(
        &actions,
        maho_ext_api::CustomMessage {
            custom_type: "aside".to_owned(),
            content: vec![maho_tools::definition::ToolContent::text("remember")],
            display: false,
            details: None,
        },
        maho_ext_api::SendMessageOptions {
            deliver_as: Some(maho_ext_api::DeliverAs::NextTurn),
            trigger_turn: false,
        },
    )
    .expect("queue");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("input", Default::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("prompt");
    let messages = session.messages();
    assert_eq!(
        messages.iter().map(AgentMessage::role).collect::<Vec<_>>(),
        ["user", "custom", "assistant"]
    );
    assert!(session.state().pending_next_turn_messages.is_empty());
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["type"] == "custom_message" && entry["customType"] == "aside")
            .count(),
        1
    );
}

#[tokio::test]
async fn rejected_prompt_restores_next_turn_asides_without_provider_call() {
    let session = test_session_with_stream_function(false);
    session.agent().set_model(test_model());
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(
        maho_ai::providers::faux::faux_provider(Default::default())
            .expect("valid faux provider")
            .provider,
    );
    let calls = Arc::new(AtomicU64::new(0));
    let captured = calls.clone();
    session
        .agent()
        .set_stream_function(Arc::new(move |_, _, _| {
            captured.fetch_add(1, Ordering::SeqCst);
            let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
            stream.end(Some(maho_ai::providers::faux::faux_assistant_message(
                "unexpected",
                Default::default(),
            )));
            stream
        }));
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    for (kind, content) in [
        ("oversized", "x".repeat(600_000)),
        ("second", "retained".to_owned()),
    ] {
        maho_ext_api::ExtensionActions::send_message(
            &actions,
            maho_ext_api::CustomMessage {
                custom_type: kind.to_owned(),
                content: vec![maho_tools::definition::ToolContent::text(content)],
                display: false,
                details: None,
            },
            maho_ext_api::SendMessageOptions {
                deliver_as: Some(maho_ext_api::DeliverAs::NextTurn),
                trigger_turn: false,
            },
        )
        .expect("queue");
    }
    for _ in 0..2 {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.prompt("input", Default::default()),
        )
        .await
        .expect("bounded rejection")
        .expect_err("required compaction");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(session.messages().is_empty());
        assert!(
            session
                .with_session_manager(|manager| conversation_entries(manager.entries()))
                .is_empty()
        );
        let state = session.state();
        let kinds = state
            .pending_next_turn_messages
            .iter()
            .map(|message| match message {
                AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(message)) => {
                    message.custom_type.as_str()
                }
                _ => panic!("custom aside"),
            })
            .collect::<Vec<_>>();
        assert_eq!(kinds, ["oversized", "second"]);
    }
}

#[test]
fn hook_source_context_uses_branded_json_paths() {
    let session = test_session();
    let sources = maho_ext_api::ExtensionContextActions::get_loaded_hook_sources(
        &SessionExtensionActions(Arc::downgrade(&session.inner)),
    );
    assert_eq!(
        sources.global_hooks_path,
        std::path::Path::new(&session.agent_dir()).join("hooks.json")
    );
    assert_eq!(
        sources.project_hooks_path,
        std::path::Path::new(&session.cwd())
            .join(crate::config::config_dir_name())
            .join("hooks.json")
    );
}

#[test]
fn compaction_context_reports_model_and_session_overrides() {
    let session = test_session();
    session.agent().set_model(test_model());
    session.with_settings_manager_mut(|manager| manager.set(crate::settings_manager::SettingsScope::Global,
        &Map::from_iter([("compaction".to_owned(), serde_json::json!({"enabled":true,"reserveTokens":100,
            "keepRecentTokens":200,"modelOverrides":{"faux/faux-1":{"reserveTokens":300,"keepRecentTokens":400}}}))])))
        .expect("settings");
    session.set_auto_compaction_enabled(false);
    let settings = maho_ext_api::ExtensionContextActions::get_compaction_settings(
        &SessionExtensionActions(Arc::downgrade(&session.inner)),
    );
    assert!(!settings.enabled);
    assert_eq!(settings.reserve_tokens, 300);
    assert_eq!(settings.keep_recent_tokens, 400);
}

fn test_definition(name: &str) -> ToolDefinition {
    ToolDefinition::new(
        name,
        &format!("{name} tool"),
        serde_json::json!({ "type": "object" }),
        Arc::new(|_| Box::pin(async { Ok(maho_tools::definition::ToolResult::text("ok")) })),
    )
}

#[tokio::test]
async fn lazy_activation_releases_session_state_before_extension_callback() {
    let session = test_session();
    session.register_tool_definition(
        test_definition("hidden"),
        empty_source_info(),
        test_tool("hidden"),
    );
    let weak = Arc::downgrade(&session.inner);
    session.add_lazy_tool_activator(Arc::new(move |name| {
        let inner = weak.upgrade().expect("live session");
        assert!(
            inner.state.try_lock().is_ok(),
            "extension callbacks must not inherit the session lock"
        );
        AgentSession { inner }.set_active_tools_by_name(vec![name.to_owned()]);
        true
    }));
    let result = session
        .execute_tool(
            "hidden",
            serde_json::json!({}),
            ExecuteToolOptions {
                activate_inactive_tool: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("lazy tool executes");
    assert!(!result.content.is_empty());
    assert!(
        session
            .get_active_tool_names()
            .contains(&"hidden".to_owned())
    );
}

#[test]
fn an_unresolvable_tool_name_is_returned_unchanged() {
    let session = test_session();
    assert_eq!(session.resolve_tool_call_name("missing"), "missing");
}

#[test]
fn registered_tools_are_reachable_by_name() {
    let session = test_session();
    session.register_tool_definition(
        test_definition("read"),
        empty_source_info(),
        test_tool("read"),
    );
    assert!(session.get_registered_tool("read").is_some());
    assert!(session.get_tool_definition("read").is_some());
    assert_eq!(session.resolve_tool_call_name("read"), "read");
}

#[test]
fn late_extension_tool_registration_installs_into_live_agent() {
    use maho_ext_api::ExtensionSessionActions;
    let session = test_session();
    let runtime = maho_ext_api::ExtensionRuntime::default();
    let factory: maho_ext_host::wrapper::ToolContextFactory =
        Arc::new(|| Err(maho_ext_api::ExtensionFailure::new("unused context")));
    session.state().extension_tool_context = Some((runtime, factory));
    SessionExtensionActions(Arc::downgrade(&session.inner))
        .install_registered_tool(maho_ext_api::RegisteredTool {
            definition: test_definition("late"),
            source_info: empty_source_info(),
        })
        .unwrap();
    assert!(session.get_registered_tool("late").is_some());
    assert!(session.get_active_tool_names().contains(&"late".to_owned()));
}

#[test]
fn unknown_names_are_ignored_when_setting_active_tools() {
    let session = test_session();
    session.register_tool_definition(
        test_definition("read"),
        empty_source_info(),
        test_tool("read"),
    );
    let revision = session.message_revision();
    session.set_active_tools_by_name(vec!["read".to_owned(), "nope".to_owned()]);
    assert_eq!(session.get_active_tool_names(), vec!["read".to_owned()]);
    assert!(!session.system_prompt().is_empty());
    assert_eq!(session.message_revision(), revision + 1);
    session.state().system_prompt_override = Some("turn hook override".to_owned());
    session.set_active_tools_by_name(vec!["read".to_owned()]);
    assert_eq!(session.system_prompt(), "turn hook override");
    assert_eq!(session.message_revision(), revision + 1);
}

#[tokio::test]
async fn active_tool_change_rebuilds_prompt_in_next_provider_request() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("done", Default::default()).into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let session = test_session_with_stream_function(false);
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    let mut definition = test_definition("read");
    definition.prompt_snippet = Some("fixture-active-tool-contributor".to_owned());
    session.register_tool_definition(definition, empty_source_info(), test_tool("read"));
    session.set_active_tools_by_name(Vec::new());
    let old_prompt = session.system_prompt();
    let received = Arc::new(Mutex::new(Vec::new()));
    let observed = received.clone();
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            lock(&observed).push(maho_ai::utils::transcript::get_current_system_prompt(
                &context.messages,
            ));
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));

    session.set_active_tools_by_name(vec!["read".to_owned()]);
    let rebuilt = session.system_prompt();
    assert_ne!(
        rebuilt, old_prompt,
        "tool change must distinguish the rebuilt prompt from stale context"
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt(
            "input",
            PromptOptions {
                session_title_prompt: Some(SessionTitlePrompt::Disabled),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("bounded faux request")
    .expect("prompt");
    session.dispose().await;
    assert_eq!(*lock(&received), vec![rebuilt]);
}

#[tokio::test]
async fn concurrent_reload_keeps_each_runtime_active_until_its_shutdown() {
    let session = test_session();
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let blocked = release.clone();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = calls.clone();
    let factory = maho_ext_host::loader::NativeAsyncExtensionFactory {
        path: "<inline:reload-order>".into(),
        source_info: Default::default(),
        factory: Arc::new(move |api| {
            let runtime = api.runtime.clone();
            let started = started.clone();
            let blocked = blocked.clone();
            let count = count.clone();
            api.on(
                maho_ext_api::EventKind::SessionShutdown,
                Arc::new(move |_, _| {
                    let runtime = runtime.clone();
                    let started = started.clone();
                    let blocked = blocked.clone();
                    let count = count.clone();
                    Box::pin(async move {
                        if count.fetch_add(1, Ordering::SeqCst) == 0 {
                            started.send(()).expect("shutdown observer");
                            blocked.notified().await;
                        }
                        runtime.assert_active()?;
                        Ok(maho_ext_api::EventResult::None)
                    })
                }),
            );
            Box::pin(async { Ok(()) })
        }),
    };
    let runner = maho_ext_host::ExtensionRunner::from_async_factories(
        vec![factory],
        test_extension_context(&session),
        Default::default(),
    )
    .await
    .expect("factory");
    session.set_extension_runner(runner).await;
    let first_session = session.clone();
    let first = tokio::spawn(async move { first_session.reload().await });
    tokio::time::timeout(std::time::Duration::from_secs(5), starts.recv())
        .await
        .expect("shutdown starts")
        .expect("shutdown event");
    let second = session.reload();
    tokio::pin!(second);
    assert!(futures::poll!(&mut second).is_pending());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        assert!(
            !first
                .await
                .expect("first task")
                .expect("first reload")
                .cancelled
        );
        assert!(!second.await.expect("second reload").cancelled);
    })
    .await
    .expect("bounded reloads");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    session.dispose().await;
}

/// senpi test/suite/regressions/issue-2852-overlapping-reloads.test.ts: a reload queued behind another does not
/// rebuild a session disposed while it waited, so no runner is installed that nothing would ever retire.
#[tokio::test]
async fn a_reload_queued_behind_another_skips_the_rebuild_of_a_disposed_session() {
    let session = test_session();
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let blocked = release.clone();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = calls.clone();
    let factory = maho_ext_host::loader::NativeAsyncExtensionFactory {
        path: "<inline:reload-disposed>".into(),
        source_info: Default::default(),
        factory: Arc::new(move |api| {
            let started = started.clone();
            let blocked = blocked.clone();
            let count = count.clone();
            api.on(
                maho_ext_api::EventKind::SessionShutdown,
                Arc::new(move |_, _| {
                    let started = started.clone();
                    let blocked = blocked.clone();
                    let count = count.clone();
                    Box::pin(async move {
                        if count.fetch_add(1, Ordering::SeqCst) == 0 {
                            started.send(()).expect("shutdown observer");
                            blocked.notified().await;
                        }
                        Ok(maho_ext_api::EventResult::None)
                    })
                }),
            );
            Box::pin(async { Ok(()) })
        }),
    };
    let runner = maho_ext_host::ExtensionRunner::from_async_factories(
        vec![factory],
        test_extension_context(&session),
        Default::default(),
    )
    .await
    .expect("factory");
    session.set_extension_runner(runner).await;
    let first_session = session.clone();
    let first = tokio::spawn(async move { first_session.reload().await });
    tokio::time::timeout(std::time::Duration::from_secs(5), starts.recv())
        .await
        .expect("shutdown starts")
        .expect("shutdown event");
    let second = session.reload();
    tokio::pin!(second);
    assert!(futures::poll!(&mut second).is_pending());
    // The queued reload waits for the admission; the session is disposed for real before the in-flight one ends.
    session.dispose().await;
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        // Neither reload may fail or report a veto on the disposed session; both settle without a rebuild.
        assert!(
            !first
                .await
                .expect("first task")
                .expect("first reload")
                .cancelled
        );
        assert!(!second.await.expect("second reload").cancelled);
    })
    .await
    .expect("bounded reloads");
    // Only the in-flight reload's shutdown ran a handler; the queued one saw the disposed session and rebuilt nothing.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// A `turn_start` handler that tells `started` when it begins and never settles.
fn held_turn_start_extension(
    session: &AgentSession,
    started: tokio::sync::mpsc::UnboundedSender<()>,
) -> maho_ext_api::LoadedExtension {
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:held>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::TurnStart,
        vec![Arc::new(move |_, _| {
            let started = started.clone();
            Box::pin(async move {
                let _ = started.send(());
                std::future::pending::<
                    Result<maho_ext_api::EventResult, maho_ext_api::ExtensionFailure>,
                >()
                .await
            })
        })],
    );
    extension
}

/// A session whose session.log lands in `agent_dir`.
fn test_session_in_agent_dir(agent_dir: &Path) -> AgentSession {
    let runtime = ModelRuntime::create_sync(crate::model_runtime::CreateModelRuntimeOptions {
        providers: Some(Vec::new()),
        ..Default::default()
    })
    .expect("valid model runtime");
    AgentSession::new(AgentSessionConfig {
        agent: stub_agent(),
        session_manager: SessionManager::in_memory("/tmp", None, None),
        settings_manager: SettingsManager::from_storage(
            Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: "/tmp".to_owned(),
        agent_dir: Some(agent_dir.to_string_lossy().into_owned()),
        fallback_now: None,
        retry_random: None,
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: BTreeMap::new(),
        custom_tools: Vec::new(),
        model_runtime: Some(runtime),
        model_registry: None,
        uses_default_stream_function: Some(false),
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: None,
    })
    .expect("session")
}

fn handler_budget_settings(session: &AgentSession, warn_ms: u64, timeout_ms: u64) {
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([
            ("extensionEventHandlerWarnMs".to_owned(), json!(warn_ms)),
            (
                "extensionEventHandlerTimeoutMs".to_owned(),
                json!(timeout_ms),
            ),
        ]))
    });
}

fn collect_extension_errors(session: &AgentSession) -> Arc<Mutex<Vec<ExtensionError>>> {
    let errors = Arc::new(Mutex::new(Vec::new()));
    let observed = errors.clone();
    session.state().extension_error_listener = Some(Arc::new(move |error: &ExtensionError| {
        lock(&observed).push(error.clone())
    }));
    errors
}

fn stalled_log_stages(agent_dir: &Path, handler_event: &str) -> Vec<String> {
    std::fs::read_to_string(agent_dir.join("logs").join("session.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| {
            line["event"] == "extension_handler_stalled" && line["handlerEvent"] == handler_event
        })
        .filter_map(|line| line["stage"].as_str().map(str::to_owned))
        .collect()
}

// senpi#3650: the session's turn deadline / abort path releases the current run's held handler waits.
#[tokio::test]
async fn a_held_lifecycle_handler_is_released_through_the_session() {
    let session = test_session();
    handler_budget_settings(&session, 0, 0);
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let extension = held_turn_start_extension(&session, started);
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    assert_eq!(session.release_held_extension_handlers().await, 0);
    let release = async {
        // The emission registers its held wait before the handler first runs.
        starts.recv().await.expect("held handler started");
        session.release_held_extension_handlers().await
    };
    let ((), released) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            session.dispatch_extension_event(maho_ext_api::ExtensionEvent::TurnStart {
                turn_index: 0,
                timestamp: 0,
            }),
            release
        )
    })
    .await
    .expect("the release ends the held emission");
    assert_eq!(released, 1);
}

// senpi#3650: the settings budget is bound to the runner: a handler past extensionEventHandlerTimeoutMs is
// stopped with an extension error, and the stall is logged to session.log.
#[tokio::test(start_paused = true)]
async fn the_settings_handler_timeout_stops_a_held_handler_and_logs_the_stall() {
    let agent_dir = tempfile::tempdir().expect("agent dir");
    let session = test_session_in_agent_dir(agent_dir.path());
    handler_budget_settings(&session, 0, 50);
    let errors = collect_extension_errors(&session);
    let (started, _starts) = tokio::sync::mpsc::unbounded_channel();
    let extension = held_turn_start_extension(&session, started);
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;

    // Without the bound budget the held handler is never stopped and this times out.
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        session.dispatch_extension_event(maho_ext_api::ExtensionEvent::TurnStart {
            turn_index: 0,
            timestamp: 0,
        }),
    )
    .await
    .expect("the handler budget stops the held handler");

    let errors = lock(&errors).clone();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].event, "turn_start");
    assert_eq!(errors[0].error, "handler timed out after 50ms");
    assert_eq!(
        stalled_log_stages(agent_dir.path(), "turn_start"),
        ["timeout"]
    );
}

// senpi#3650 "lets Esc release a held handler when the budget and the deadline are both disabled": the
// abort grace runs out on a run held by an extension handler, so the turn's held waits are released.
#[tokio::test(start_paused = true)]
async fn esc_releases_a_held_turn_start_handler_after_the_abort_grace() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    let agent_dir = tempfile::tempdir().expect("agent dir");
    let session = test_session_in_agent_dir(agent_dir.path());
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("unreached", Default::default()).into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));
    handler_budget_settings(&session, 0, 0);
    let errors = collect_extension_errors(&session);
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let extension = held_turn_start_extension(&session, started);
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;

    let esc = async {
        starts.recv().await.expect("held handler started");
        session.abort().await;
    };
    // Without the release after the abort grace, the held turn_start never settles and this times out.
    let (_prompted, ()) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        tokio::join!(session.prompt("start", Default::default()), esc)
    })
    .await
    .expect("the abort grace releases the held handler and the run settles");

    assert!(!session.is_streaming());
    let errors = lock(&errors).clone();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].event, "turn_start");
    assert_eq!(errors[0].error, "handler released by the turn deadline");
    assert_eq!(
        stalled_log_stages(agent_dir.path(), "turn_start"),
        ["released"]
    );
    session.dispose().await;
}

// senpi#4054 (ce3cc093a4, issue-4054-settlement "settles via escape"): an Esc that joins the open agent_end
// boundary signals the raw subscriber holding the core's finalization, so the run settles without waiting
// out that subscriber's 60-second budget.
#[tokio::test]
async fn esc_at_the_agent_end_boundary_releases_a_raw_subscriber_holding_the_run() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    let agent_dir = tempfile::tempdir().expect("agent dir");
    let session = test_session_in_agent_dir(agent_dir.path());
    let provider =
        faux_provider(RegisterFauxProviderOptions::default()).expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("Clean stop", Default::default()).into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));
    let (entered, mut ends) = tokio::sync::mpsc::unbounded_channel();
    session.agent.subscribe(Arc::new(move |event, _signal| {
        let entered = entered.clone();
        Box::pin(async move {
            if matches!(event, maho_agent::types::AgentEvent::AgentEnd { .. }) {
                let _ = entered.send(());
                std::future::pending::<()>().await;
            }
        })
    }));

    let esc = async {
        ends.recv()
            .await
            .expect("the raw subscriber holds agent_end");
        session.abort().await;
    };
    // Without the boundary signal the raw subscriber holds the run for its whole budget.
    let (_prompted, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.prompt("start", Default::default()), esc)
    })
    .await
    .expect("Esc at the boundary releases the raw subscriber's wait");

    assert!(!session.is_streaming());
    session.dispose().await;
}

// senpi#3227 / #3650: the session's own turn deadline, armed at prompt admission, stops a run held by an
// extension handler no abort reaches: it records the durable stop, captures it for the run's lifecycle,
// and releases the turn's held handler waits after the grace so the run settles.
#[tokio::test(start_paused = true)]
async fn the_turn_deadline_stops_a_held_run_and_releases_its_handlers() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    let agent_dir = tempfile::tempdir().expect("agent dir");
    let session = test_session_in_agent_dir(agent_dir.path());
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("unreached", Default::default()).into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));
    // No handler budget and no inactivity lease: only the max-runtime cap can end the held run.
    handler_budget_settings(&session, 0, 0);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([
            ("turn_inactivity_ms".to_owned(), json!(0)),
            ("turn_max_runtime_ms".to_owned(), json!(1_000)),
        ]))
    });
    let errors = collect_extension_errors(&session);
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let extension = held_turn_start_extension(&session, started);
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    assert_eq!(session.current_deadline(), None);

    let held = async {
        starts.recv().await.expect("held handler started");
        // The run is live and held; nothing but the deadline acts on it from here.
        assert!(session.agent_run_active.load(Ordering::SeqCst));
        lock(&session.lifecycle).run_id.clone().expect("run id")
    };
    // Without the armed deadline the held turn_start never settles and this times out.
    let (_prompted, run_id) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        tokio::join!(session.prompt("start", Default::default()), held)
    })
    .await
    .expect("the turn deadline ends the held run");

    assert!(!session.is_streaming());
    let deadline = session
        .current_deadline()
        .expect("the deadline that stopped the turn");
    assert_eq!(
        deadline.kind,
        crate::turn_deadline::TurnDeadlineKind::MaxRuntime
    );
    assert_eq!(deadline.limit_ms, 1_000);
    // The held handler is turn_start, which runs before the prompt's own message is appended, so the
    // durable entry is found on the branch rather than as a stop pending after the last user message.
    let recorded: Vec<Value> = session.with_session_manager(|manager| {
        manager
            .branch(None)
            .into_iter()
            .filter(|entry| entry["customType"] == crate::turn_deadline::TURN_DEADLINE_ENTRY_TYPE)
            .collect()
    });
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["data"]["kind"], "max_runtime");
    assert_eq!(recorded[0]["data"]["limitMs"], 1_000);
    let captured = lock(&session.lifecycle_deadline_stop)
        .clone()
        .expect("the lifecycle captured the stop");
    assert_eq!(captured.run_id, run_id);
    assert_eq!(
        captured.kind,
        crate::session_lifecycle_types::LifecycleDeadlineKind::MaxRuntime
    );
    assert_eq!(captured.persisted, None);
    let errors = lock(&errors).clone();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].event, "turn_start");
    assert_eq!(errors[0].error, "handler released by the turn deadline");
    session.dispose().await;
}

#[tokio::test]
async fn unbound_reload_keeps_flag_values_and_still_starts_the_rebuilt_extensions() {
    let session = test_session();
    let starts = Arc::new(Mutex::new(0_usize));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:reload-flags>",
        session.cwd().into(),
        Default::default(),
    );
    let counted = starts.clone();
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |_, _| {
            *lock(&counted) += 1;
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    let retained = extension.clone();
    let runtime = maho_ext_api::ExtensionRuntime::default();
    runtime.set_flag("no-ask-user", FlagValue::Boolean(true));
    let mut runner = maho_ext_host::ExtensionRunner::new(
        vec![extension],
        runtime,
        Default::default(),
        test_extension_context(&session),
    );
    runner.set_runtime_factory(Arc::new(move |context| {
        let extension = retained.clone();
        Box::pin(async move {
            Ok(maho_ext_host::ExtensionRunner::new(
                vec![extension],
                Default::default(),
                Default::default(),
                context,
            ))
        })
    }));
    session.set_extension_runner(runner).await;
    assert!(!session.reload().await.expect("reload").cancelled);
    let flag = session
        .extension_runner
        .lock()
        .await
        .as_ref()
        .and_then(|runner| runner.runtime.get_flag("no-ask-user"));
    assert_eq!(flag, Some(FlagValue::Boolean(true)));
    // senpi#8095 / #7546: a headless reload emits session_start { reason: "reload" } on the rebuilt runner.
    assert_eq!(*lock(&starts), 1);
    session.dispose().await;
}

/// senpi#7546: the surviving runner of a failed reload starts again with `session_start { reason: "reload" }`.
#[tokio::test]
async fn a_failed_reload_restarts_the_surviving_runner_with_a_reload_session_start() {
    let session = test_session();
    let reasons = Arc::new(Mutex::new(Vec::new()));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:reload-recovery>",
        session.cwd().into(),
        Default::default(),
    );
    let seen = reasons.clone();
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |event, _| {
            if let maho_ext_api::ExtensionEvent::SessionStart(start) = event {
                lock(&seen).push(start.reason);
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    // A bound runtime factory lets reload get past the recreation check and reach the resource load.
    let retained = extension.clone();
    let mut runner = maho_ext_host::ExtensionRunner::new(
        vec![extension],
        Default::default(),
        Default::default(),
        test_extension_context(&session),
    );
    runner.set_runtime_factory(Arc::new(move |context| {
        let extension = retained.clone();
        Box::pin(async move {
            Ok(maho_ext_host::ExtensionRunner::new(
                vec![extension],
                Default::default(),
                Default::default(),
                context,
            ))
        })
    }));
    session.set_extension_runner(runner).await;

    // An npm source whose name climbs out of the package install root is refused while its path is
    // computed (no network, no npm), so the resource load fails before the runner swap and reload
    // takes the Err branch: the surviving runner starts again and the error is returned.
    session.set_resource_loader_inputs(crate::resource_loader::ResourceLoaderInputs {
        additional_extension_paths: vec!["npm:../../outside".to_owned()],
        ..Default::default()
    });
    let error = session.reload().await.expect_err("resource load fails");

    assert!(!error.is_empty());
    // Only the resource-load Err branch emits this start: an earlier refusal (no factory) emits none,
    // and a load that succeeded would have returned Ok.
    assert_eq!(*lock(&reasons), vec![maho_ext_api::SessionReason::Reload]);
    // The surviving runner was never invalidated: its runtime is still active.
    let runner = session.extension_runner.lock().await.clone();
    let runner = runner.expect("the surviving runner is still installed");
    assert!(
        runner.runtime.assert_active().is_ok(),
        "the surviving runtime must not be stale"
    );
    session.dispose().await;
}

fn register_window(runtime: &mut ModelRuntime, window: f64) {
    runtime
        .register_provider(
            "fixture",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api: Some("openai-completions".into()),
                    base_url: Some("http://127.0.0.1:9".into()),
                    models: Some(vec![crate::model_config_schema::ModelsJsonModel {
                        id: "live".into(),
                        context_window: Some(window),
                        max_tokens: Some(100.0),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("register catalog model");
}

#[tokio::test]
async fn reload_replaces_the_live_model_with_the_refreshed_catalog_window() {
    let session = test_session();
    let mut runtime = session.model_runtime().clone();
    register_window(&mut runtime, 1_000.0);
    let model = session
        .model_runtime()
        .get_model("fixture", "live")
        .expect("catalog model");
    session.agent.set_model(model);
    register_window(&mut runtime, 8_000.0);
    assert_eq!(
        session.model().context_window,
        1_000,
        "a catalog rewrite must not mutate the session's copied model"
    );
    session.refresh_current_model_from_registry();
    assert_eq!(session.model().context_window, 8_000);

    register_window(&mut runtime, 16_000.0);
    assert!(!session.reload().await.expect("reload").cancelled);
    assert_eq!(session.model().context_window, 16_000);

    let runner = ExtensionRunner::new(
        Vec::new(),
        Default::default(),
        Default::default(),
        test_extension_context(&session),
    );
    session.set_extension_runner(runner).await;
    let extension_runtime = session
        .extension_runner
        .lock()
        .await
        .as_ref()
        .expect("runner")
        .runtime
        .clone();
    extension_runtime
        .register_provider(
            maho_ext_api::ProviderRegistration::Config {
                name: "fixture".into(),
                config: Box::new(maho_ext_api::ProviderConfig {
                    api: Some("openai-completions".into()),
                    models: Some(vec![maho_ext_api::ProviderModelConfig {
                        model_type: None,
                        output: None,
                        image_cost: None,
                        input_limits: None,
                        prompt_cache: None,
                        supports_assistant_prefill: None,
                        default_thinking_level: None,
                        id: "live".into(),
                        name: "live".into(),
                        upstream_model_id: None,
                        api: None,
                        base_url: Some("http://127.0.0.1:9".into()),
                        reasoning: false,
                        recover_text_tool_calls: None,
                        thinking_level_map: None,
                        input: vec![maho_ai::types::InputModality::Text],
                        cost: Default::default(),
                        context_window: 32_000,
                        max_tokens: 100,
                        headers: None,
                        extra_body: None,
                        compat: None,
                    }]),
                    ..Default::default()
                }),
            },
            "fixture",
        )
        .expect("reregister");
    assert_eq!(session.model().context_window, 32_000);
    session.dispose().await;
}

#[tokio::test]
async fn dispatched_context_reflects_bound_ui_and_mode_and_survives_runner_recreation() {
    let session = test_session();
    let seen = Arc::new(Mutex::new(Vec::<(ExtensionMode, bool)>::new()));
    let observed = seen.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:binding-contract>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |_, context| {
            lock(&observed).push((context.mode, context.has_ui));
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    let retained = extension.clone();
    let mut runner = maho_ext_host::ExtensionRunner::new(
        vec![extension],
        Default::default(),
        Default::default(),
        test_extension_context(&session),
    );
    runner.set_runtime_factory(Arc::new(move |context| {
        let extension = retained.clone();
        Box::pin(async move {
            Ok(maho_ext_host::ExtensionRunner::new(
                vec![extension],
                Default::default(),
                Default::default(),
                context,
            ))
        })
    }));
    session.set_extension_runner(runner).await;
    session
        .bind_extensions(ExtensionBindings {
            mode: Some(ExtensionMode::Print),
            ..Default::default()
        })
        .await;
    session
        .bind_extensions(ExtensionBindings {
            mode: Some(ExtensionMode::Json),
            ..Default::default()
        })
        .await;
    session
        .bind_extensions(ExtensionBindings {
            ui_context: Some(Arc::new(TestExtensionUi)),
            mode: Some(ExtensionMode::Rpc),
            ..Default::default()
        })
        .await;
    session
        .bind_extensions(ExtensionBindings {
            ui_context: Some(Arc::new(TestExtensionUi)),
            mode: Some(ExtensionMode::Tui),
            ..Default::default()
        })
        .await;
    session
        .reload()
        .await
        .expect("reload re-applies the bound mode and UI");
    assert_eq!(
        *lock(&seen),
        vec![
            (ExtensionMode::Print, false),
            (ExtensionMode::Json, false),
            (ExtensionMode::Rpc, true),
            (ExtensionMode::Tui, true),
            (ExtensionMode::Tui, true),
        ]
    );
}

#[tokio::test]
async fn binding_waits_for_startup_user_message_admission() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "welcome",
            Default::default(),
        )],
        0,
    );
    let captured = session.clone();
    let admitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = admitted.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:startup-admission>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |_, _| {
            maho_ext_api::ExtensionActions::send_user_message(
                &SessionExtensionActions(Arc::downgrade(&captured.inner)),
                maho_ext_api::UserMessageContent::Text("start".into()),
                Default::default(),
            )
            .expect("startup message");
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::InputDisposition,
        vec![Arc::new(move |event, _| {
            if matches!(
                event,
                maho_ext_api::ExtensionEvent::InputDisposition {
                    disposition: maho_ext_api::InputDisposition::Started,
                    ..
                }
            ) {
                observed.store(true, Ordering::SeqCst);
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.bind_extensions(Default::default()),
    )
    .await
    .expect("bounded binding");
    let ready_at_return = admitted.load(Ordering::SeqCst);
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("cleanup turn");
    assert!(
        ready_at_return,
        "binding returned before startup user-message admission"
    );
}

#[tokio::test]
async fn startup_user_binding_does_not_wait_for_provider_completion() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    let (started, entered) = tokio::sync::oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let (release, released) = tokio::sync::watch::channel(false);
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        scheduler_hook: Some(Arc::new(move || {
            let started = started.clone();
            let mut released = released.clone();
            Box::pin(async move {
                if let Some(started) = lock(&started).take() {
                    started.send(()).expect("provider observer");
                }
                released
                    .wait_for(|value| *value)
                    .await
                    .expect("release provider");
            })
        })),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("welcome", Default::default()).into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let session = test_session_with_stream_function(false);
    // senpi test/suite/harness.ts: the faux provider is registered, so `prompt()`'s auth gate admits it.
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));
    let captured = session.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:startup-held>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |_, _| {
            maho_ext_api::ExtensionActions::send_user_message(
                &SessionExtensionActions(Arc::downgrade(&captured.inner)),
                maho_ext_api::UserMessageContent::Text("start".into()),
                Default::default(),
            )
            .expect("startup message");
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.bind_extensions(Default::default()), async {
            entered.await.expect("provider entered");
        });
        assert!(
            session.get_last_assistant_text().is_none(),
            "provider is still held"
        );
    })
    .await;
    release.send_replace(true);
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("cleanup provider");
    result.expect("binding must finish without provider completion");
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("welcome")
    );
}

#[tokio::test]
async fn bound_shutdown_handler_replaces_session_dispose() {
    let session = test_session();
    let requested = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = requested.clone();
    session
        .bind_extensions(ExtensionBindings {
            shutdown_handler: Some(Arc::new(move || {
                observed.fetch_add(1, Ordering::SeqCst);
            })),
            ..Default::default()
        })
        .await;
    maho_ext_api::ExtensionContextActions::shutdown(&*session.extension_context_actions());
    assert_eq!(requested.load(Ordering::SeqCst), 1);
    assert!(!session.state().disposed);
}

#[tokio::test]
async fn extension_rpc_events_reach_session_listeners() {
    let session = test_session();
    let events = maho_ext_api::EventBus::default();
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            Vec::new(),
            Default::default(),
            events.clone(),
            test_extension_context(&session),
        ))
        .await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observed = seen.clone();
    session.add_extension_rpc_event_listener(Arc::new(move |name, data| {
        lock(&observed).push((name.to_owned(), data.clone()))
    }));
    events.emit(
        crate::event_bus::EXTENSION_RPC_EVENT_CHANNEL,
        &serde_json::json!({"name":"memory_updated","data":{"n":1}}),
    );
    assert_eq!(
        *lock(&seen),
        [("memory_updated".to_owned(), serde_json::json!({"n":1}))]
    );
}

#[tokio::test]
async fn bound_error_listener_receives_runner_errors_once() {
    let session = test_session();
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            Vec::new(),
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let errors = Arc::new(Mutex::new(Vec::new()));
    let observed = errors.clone();
    session
        .bind_extensions(ExtensionBindings {
            on_error: Some(Arc::new(move |error| lock(&observed).push(error.clone()))),
            ..Default::default()
        })
        .await;
    let error = ExtensionError {
        extension_path: "<inline:x>".to_owned(),
        event: "tool_call".to_owned(),
        error: "boom".to_owned(),
        stack: None,
        user_facing: None,
    };
    session
        .extension_runner
        .lock()
        .await
        .as_mut()
        .expect("bound runner")
        .emit_error(error.clone());
    assert_eq!(*lock(&errors), [error]);
}

#[tokio::test]
async fn attach_rebind_installs_context_without_repeating_startup() {
    let session = test_session();
    let dispatches = Arc::new(Mutex::new(Vec::<(
        ExtensionMode,
        bool,
        maho_ext_api::SessionReason,
    )>::new()));
    let observed = dispatches.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:attach-rebind>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |event, context| {
            if let maho_ext_api::ExtensionEvent::SessionStart(event) = event {
                lock(&observed).push((context.mode, context.has_ui, event.reason));
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    let retained = extension.clone();
    let mut runner = maho_ext_host::ExtensionRunner::new(
        vec![extension],
        Default::default(),
        Default::default(),
        test_extension_context(&session),
    );
    runner.set_runtime_factory(Arc::new(move |context| {
        let extension = retained.clone();
        Box::pin(async move {
            Ok(maho_ext_host::ExtensionRunner::new(
                vec![extension],
                Default::default(),
                Default::default(),
                context,
            ))
        })
    }));
    session.set_extension_runner(runner).await;

    assert!(!session.has_started_extension_lifecycle());
    session
        .bind_extensions(ExtensionBindings {
            mode: Some(ExtensionMode::Rpc),
            ..Default::default()
        })
        .await;
    assert_eq!(
        *lock(&dispatches),
        vec![(
            ExtensionMode::Rpc,
            false,
            maho_ext_api::SessionReason::Startup
        )]
    );
    assert!(session.has_started_extension_lifecycle());

    session
        .rebind_extension_context(ExtensionBindings {
            ui_context: Some(Arc::new(TestExtensionUi)),
            mode: Some(ExtensionMode::Rpc),
            ..Default::default()
        })
        .await;
    assert_eq!(lock(&dispatches).len(), 1);
    assert_eq!(session.state().extension_mode, ExtensionMode::Rpc);
    assert!(session.state().extension_ui_context.is_some());

    session
        .reload()
        .await
        .expect("reload re-applies the bound mode and UI");
    assert_eq!(
        *lock(&dispatches),
        vec![
            (
                ExtensionMode::Rpc,
                false,
                maho_ext_api::SessionReason::Startup
            ),
            (
                ExtensionMode::Rpc,
                true,
                maho_ext_api::SessionReason::Reload
            ),
        ]
    );
}

#[tokio::test]
async fn startup_binding_releases_readiness_for_handled_input() {
    let session = test_session();
    let captured = session.clone();
    let handled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = handled.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:startup-handled>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |_, _| {
            maho_ext_api::ExtensionActions::send_user_message(
                &SessionExtensionActions(Arc::downgrade(&captured.inner)),
                maho_ext_api::UserMessageContent::Text("handled".into()),
                Default::default(),
            )
            .expect("startup message");
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::Input,
        vec![Arc::new(move |_, _| {
            observed.store(true, Ordering::SeqCst);
            Box::pin(async {
                Ok(maho_ext_api::EventResult::Input(
                    maho_ext_api::InputEventResult::Handled,
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.bind_extensions(Default::default()),
    )
    .await
    .expect("handled input releases binding");
    assert!(handled.load(Ordering::SeqCst));
    assert!(lock(&session.binding_readiness).is_none());
    assert!(!session.work_barrier.has_active_work());
    assert!(session.messages().is_empty());
}

#[tokio::test]
async fn startup_binding_accepts_queued_input_during_compaction() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let signal = actions
        .begin_compaction(maho_ext_api::BeginCompactionOptions {
            reason: maho_ext_api::CompactionReason::Manual,
        })
        .expect("active compaction");
    let captured = session.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:startup-queued>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |_, _| {
            maho_ext_api::ExtensionActions::send_user_message(
                &SessionExtensionActions(Arc::downgrade(&captured.inner)),
                maho_ext_api::UserMessageContent::Text("queued startup".into()),
                maho_ext_api::SendUserMessageOptions {
                    deliver_as: Some(maho_ext_api::StreamingBehavior::FollowUp),
                    ..Default::default()
                },
            )
            .expect("startup message");
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.bind_extensions(Default::default()),
    )
    .await;
    let queued = session.get_follow_up_messages();
    let compacting_at_return = session.is_compacting();
    session.clear_queue(false);
    actions.end_compaction(maho_ext_api::EndCompactionOptions {
        reason: maho_ext_api::CompactionReason::Manual,
        signal: Some(signal),
        aborted: Some(false),
        error_message: None,
    });
    result.expect("queued input releases binding without waiting for compaction");
    assert!(compacting_at_return);
    assert_eq!(queued, ["queued startup"]);
    assert!(lock(&session.binding_readiness).is_none());
}

#[tokio::test]
async fn rejected_startup_input_releases_binding_readiness() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let signal = actions
        .begin_compaction(maho_ext_api::BeginCompactionOptions {
            reason: maho_ext_api::CompactionReason::Manual,
        })
        .expect("active compaction");
    let errors = Arc::new(Mutex::new(Vec::new()));
    let observed = errors.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::ContinuationError { error_message } = event {
            lock(&observed).push(error_message.clone());
        }
    }));
    let captured = session.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:startup-rejected>",
        session.cwd().into(),
        Default::default(),
    );
    let input_calls = Arc::new(AtomicU64::new(0));
    let calls = input_calls.clone();
    extension.handlers.insert(
        maho_ext_api::EventKind::Input,
        vec![Arc::new(move |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(maho_ext_api::EventResult::Input(
                    maho_ext_api::InputEventResult::Transform {
                        text: "must not transform retained input".into(),
                        images: None,
                    },
                ))
            })
        })],
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |_, _| {
            maho_ext_api::ExtensionActions::send_user_message(
                &SessionExtensionActions(Arc::downgrade(&captured.inner)),
                maho_ext_api::UserMessageContent::Text("no queue mode".into()),
                Default::default(),
            )
            .expect("dispatch startup");
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.bind_extensions(Default::default()),
    )
    .await;
    let retained = session.get_follow_up_messages();
    session.clear_queue(false);
    actions.end_compaction(maho_ext_api::EndCompactionOptions {
        reason: maho_ext_api::CompactionReason::Manual,
        signal: Some(signal),
        aborted: Some(false),
        error_message: None,
    });
    result.expect("rejected input releases binding");
    assert_eq!(retained, ["no queue mode"]);
    assert_eq!(input_calls.load(Ordering::SeqCst), 0);
    assert_eq!(lock(&errors).len(), 1);
    assert!(lock(&session.binding_readiness).is_none());
    assert!(!session.work_barrier.has_active_work());
}

#[tokio::test]
async fn rejected_startup_images_survive_one_later_provider_turn() {
    use maho_ext_api::ExtensionContextActions;
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "delivered",
            Default::default(),
        )],
        0,
    );
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let signal = actions
        .begin_compaction(maho_ext_api::BeginCompactionOptions {
            reason: maho_ext_api::CompactionReason::Manual,
        })
        .expect("compaction");
    let captured = session.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:retained-images>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |_, _| {
            maho_ext_api::ExtensionActions::send_user_message(
                &SessionExtensionActions(Arc::downgrade(&captured.inner)),
                maho_ext_api::UserMessageContent::Blocks(vec![
                    maho_ext_api::ToolContent::text("first"),
                    maho_ext_api::ToolContent::Image {
                        data: "aW1hZ2Ux".into(),
                        mime_type: "image/png".into(),
                    },
                    maho_ext_api::ToolContent::text("second"),
                    maho_ext_api::ToolContent::Image {
                        data: "aW1hZ2Uy".into(),
                        mime_type: "image/jpeg".into(),
                    },
                ]),
                Default::default(),
            )
            .expect("startup message");
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.bind_extensions(Default::default()),
    )
    .await
    .expect("binding");
    assert_eq!(session.get_follow_up_messages(), ["first\nsecond"]);
    actions.end_compaction(maho_ext_api::EndCompactionOptions {
        reason: maho_ext_api::CompactionReason::Manual,
        signal: Some(signal),
        aborted: Some(false),
        error_message: None,
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.continue_session(),
    )
    .await
    .expect("bounded delivery")
    .expect("delivery");
    let users: Vec<_> = session
        .messages()
        .into_iter()
        .filter(|message| message.role() == "user")
        .collect();
    assert_eq!(users.len(), 1);
    let value = serde_json::to_value(&users[0]).expect("user payload");
    assert_eq!(value["content"][0]["text"], "first\nsecond");
    assert_eq!(value["content"][1]["data"], "aW1hZ2Ux");
    assert_eq!(value["content"][2]["data"], "aW1hZ2Uy");
    assert_eq!(value["content"][1]["mimeType"], "image/png");
    assert_eq!(value["content"][2]["mimeType"], "image/jpeg");
    assert!(!session.agent.has_queued_messages());
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("delivered")
    );
}

#[tokio::test]
async fn pre_admission_settings_error_preserves_requested_steering() {
    let session = test_session();
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"enabled":true,"reserveTokens":"invalid"}),
        )]))
    });
    let captured = session.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:admission-rejected>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |_, _| {
            maho_ext_api::ExtensionActions::send_user_message(
                &SessionExtensionActions(Arc::downgrade(&captured.inner)),
                maho_ext_api::UserMessageContent::Text("retained steering".into()),
                maho_ext_api::SendUserMessageOptions {
                    deliver_as: Some(maho_ext_api::StreamingBehavior::Steer),
                    ..Default::default()
                },
            )
            .expect("dispatch");
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.bind_extensions(Default::default()),
    )
    .await
    .expect("bounded admission");
    let retained = session.get_steering_messages();
    let follow_up = session.get_follow_up_messages();
    session.clear_queue(false);
    assert_eq!(retained, ["retained steering"]);
    assert!(follow_up.is_empty());
    assert!(session.messages().is_empty());
    assert!(!session.work_barrier.has_active_work());
}

#[tokio::test]
async fn started_extension_failure_does_not_requeue_user_input() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "accepted",
            Default::default(),
        )],
        0,
    );
    let errors = Arc::new(Mutex::new(Vec::new()));
    let captured_errors = errors.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::ContinuationError { error_message } = event {
            lock(&captured_errors).push(error_message.clone());
        }
    }));
    let post_admission = session.clone();
    let captured = session.clone();
    let started = Arc::new(AtomicU64::new(0));
    let observed = started.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:started-error>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |_, _| {
            maho_ext_api::ExtensionActions::send_user_message(
                &SessionExtensionActions(Arc::downgrade(&captured.inner)),
                maho_ext_api::UserMessageContent::Text("once".into()),
                Default::default(),
            )
            .expect("dispatch");
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::InputDisposition,
        vec![Arc::new(move |event, _| {
            if matches!(
                event,
                maho_ext_api::ExtensionEvent::InputDisposition {
                    disposition: maho_ext_api::InputDisposition::Started,
                    ..
                }
            ) {
                observed.fetch_add(1, Ordering::SeqCst);
                post_admission.with_settings_manager_mut(|manager| {
                    manager.apply_overrides(&Map::from_iter([(
                        "compaction".to_owned(),
                        serde_json::json!({"enabled":true,"reserveTokens":"invalid"}),
                    )]))
                });
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        session.bind_extensions(Default::default()).await;
        session.wait_for_idle().await;
    })
    .await
    .expect("bounded failed turn");
    assert_eq!(started.load(Ordering::SeqCst), 1);
    assert_eq!(
        session
            .messages()
            .iter()
            .filter(|message| message.role() == "user")
            .count(),
        1
    );
    assert_eq!(session.pending_message_count(), 0);
    assert!(!session.agent.has_queued_messages());
    assert_eq!(
        lock(&errors).len(),
        1,
        "completion must reach the adapter error branch"
    );
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("accepted")
    );
}

#[tokio::test]
async fn extension_prompt_waits_for_pending_manual_compaction() {
    use std::{future::Future, task::Poll};
    let session = test_session();
    let admission = session.prompt_admission.lock().await;
    let mut compact = Box::pin(session.compact(None));
    std::future::poll_fn(|cx| {
        assert!(
            compact.as_mut().poll(cx).is_pending(),
            "compaction waits for admission"
        );
        Poll::Ready(())
    })
    .await;
    assert!(session.state().pending_compaction_admission.is_some());
    let mut prompt = Box::pin(session.prompt(
        "extension input",
        PromptOptions {
            source: Some(InputSource::Extension),
            ..Default::default()
        },
    ));
    let pending =
        std::future::poll_fn(|cx| Poll::Ready(prompt.as_mut().poll(cx).is_pending())).await;
    drop(prompt);
    drop(compact);
    drop(admission);
    assert!(!session.work_barrier.has_active_work());
    assert!(session.state().pending_compaction_admission.is_none());
    assert!(
        pending,
        "extension prompt must wait rather than reject during manual compaction"
    );
}

#[tokio::test]
async fn extension_prompt_stays_queued_after_pending_compaction_is_cancelled() {
    use std::{future::Future, task::Poll};
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "after compaction",
            Default::default(),
        )],
        0,
    );
    let admission = session.prompt_admission.lock().await;
    let mut compact = Box::pin(session.compact(None));
    std::future::poll_fn(|cx| {
        assert!(compact.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let mut prompt = Box::pin(session.prompt(
        "waiting extension",
        PromptOptions {
            source: Some(InputSource::Extension),
            ..Default::default()
        },
    ));
    std::future::poll_fn(|cx| {
        assert!(prompt.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    session.abort_compaction();
    drop(admission);
    let (compacted, prompted) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(compact, prompt)
    })
    .await
    .expect("released admission");
    assert_eq!(
        compacted.expect_err("cancelled compaction"),
        "Compaction cancelled"
    );
    assert_eq!(
        prompted.expect("extension retained"),
        PromptDisposition::Queued
    );
    assert!(session.get_last_assistant_text().is_none());
    assert!(session.messages().is_empty());
    assert_eq!(session.get_steering_messages(), ["waiting extension"]);
    assert!(session.agent.has_queued_messages());
    session.clear_queue(false);
    assert!(!session.work_barrier.has_active_work());
    assert!(!session.is_compacting());
}

#[tokio::test]
async fn extension_prompt_stays_queued_after_pending_compaction_fails() {
    use std::{future::Future, task::Poll};
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "must not run",
            Default::default(),
        )],
        0,
    );
    let admission = session.prompt_admission.lock().await;
    let mut compact = Box::pin(session.compact(None));
    std::future::poll_fn(|cx| {
        assert!(compact.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let mut prompt = Box::pin(session.prompt(
        "after failed compaction",
        PromptOptions {
            source: Some(InputSource::Extension),
            ..Default::default()
        },
    ));
    std::future::poll_fn(|cx| {
        assert!(prompt.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(admission);
    let (compacted, prompted) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(compact, prompt)
    })
    .await
    .expect("released admission");
    assert!(compacted.is_err());
    let queued = session.get_steering_messages();
    session.clear_queue(false);
    assert_eq!(
        prompted.expect("retained prompt"),
        PromptDisposition::Queued
    );
    assert_eq!(queued, ["after failed compaction"]);
    assert!(session.messages().is_empty());
    assert!(!session.work_barrier.has_active_work());
}

/// senpi#7582 (ledger row 197): a client's queued answer is written before the queue update announcing it, so a client
/// that binds its ledger after subscribing never sees the update first. The order is asserted against the event stream
/// itself, so it proves the emission order and not just that both happened.
#[tokio::test]
async fn a_queued_answer_precedes_the_queue_update_announcing_it() {
    use std::{future::Future, task::Poll};
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "must not run",
            Default::default(),
        )],
        0,
    );
    // `order` records both sides in the one sequence they happen in: a queued update from the session event stream and
    // the admission receipt the client would have answered on.
    let order = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&order);
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::QueueUpdate { .. }) {
            lock(&recorded).push("queue_update");
        }
    }));
    let admission = session.prompt_admission.lock().await;
    let mut compact = Box::pin(session.compact(None));
    std::future::poll_fn(|cx| {
        assert!(compact.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let receipt = Arc::clone(&order);
    let mut prompt = Box::pin(session.prompt(
        "answer me",
        PromptOptions {
            source: Some(InputSource::Extension),
            prompt_admitted: Some(Arc::new(move |disposition| {
                if disposition == PromptDisposition::Queued {
                    lock(&receipt).push("answer");
                }
            })),
            ..Default::default()
        },
    ));
    std::future::poll_fn(|cx| {
        assert!(prompt.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(admission);
    let (compacted, prompted) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(compact, prompt)
    })
    .await
    .expect("released admission");
    assert!(
        compacted.is_err(),
        "the compaction failed, so the input queues"
    );
    assert_eq!(
        prompted.expect("retained prompt"),
        PromptDisposition::Queued
    );
    // Snapshot before clearing: `clear_queue` emits its own `queue_update`, which must not be counted in the
    // answer→update ordering the test pins.
    let seen = lock(&order).clone();
    session.clear_queue(false);
    session.dispose().await;
    assert_eq!(
        seen,
        vec!["answer".to_owned(), "queue_update".to_owned()],
        "the answer goes out before the update announcing the input"
    );
}

#[tokio::test]
async fn extension_prompt_runs_after_pending_compaction_succeeds() {
    use std::{future::Future, task::Poll};
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "after digest",
            Default::default(),
        )],
        0,
    );
    session.with_settings_manager_mut(|manager| manager.apply_overrides(&Map::from_iter([
        ("compaction".into(), serde_json::json!({"reserveTokens":0,"reserveScalingEnabled":false,"keepRecentTokens":1})),
    ])));
    for text in ["old task".repeat(200), "recent task".repeat(200)] {
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({"role":"user","content":text,"timestamp":0}))
        });
    }
    session.rebuild_session_context().expect("history");
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:accepted-compaction>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(maho_ext_api::CompactionResult {
                            summary: "digest".into(),
                            first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                            tokens_before: event.preparation.tokens_before,
                            details: None,
                        }),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let admission = session.prompt_admission.lock().await;
    let mut compact = Box::pin(session.compact(None));
    std::future::poll_fn(|cx| {
        assert!(compact.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let mut prompt = Box::pin(session.prompt(
        "after successful compaction",
        PromptOptions {
            source: Some(InputSource::Extension),
            ..Default::default()
        },
    ));
    std::future::poll_fn(|cx| {
        assert!(prompt.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(admission);
    let (compacted, prompted) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(compact, prompt)
    })
    .await
    .expect("successful release");
    assert_eq!(compacted.expect("compaction").summary, "digest");
    assert_eq!(prompted.expect("provider turn"), PromptDisposition::Started);
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("after digest")
    );
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .iter()
            .any(|entry| entry["type"] == "compaction")
    );
    assert_eq!(session.pending_message_count(), 0);
    assert!(!session.agent.has_queued_messages());
    assert!(!session.work_barrier.has_active_work());
}

#[tokio::test]
async fn extension_prompt_cancels_without_releasing_pending_compaction() {
    use std::{future::Future, task::Poll};
    let session = test_session();
    let admission = session.prompt_admission.lock().await;
    let mut compact = Box::pin(session.compact(None));
    std::future::poll_fn(|cx| {
        assert!(compact.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let controller = maho_ai::utils::abort::AbortController::new();
    let mut prompt = Box::pin(session.prompt(
        "cancelled extension",
        PromptOptions {
            source: Some(InputSource::Extension),
            signal: Some(controller.signal()),
            ..Default::default()
        },
    ));
    std::future::poll_fn(|cx| {
        assert!(prompt.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    controller.abort(None);
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), &mut prompt)
        .await
        .expect("cancelled admission");
    assert_eq!(result, Err("Prompt cancelled".into()));
    assert!(session.state().pending_compaction_admission.is_some());
    assert!(session.messages().is_empty());
    drop(prompt);
    drop(compact);
    drop(admission);
    assert!(!session.work_barrier.has_active_work());
    assert!(session.state().pending_compaction_admission.is_none());
}

#[tokio::test]
async fn cancelled_binding_clears_its_readiness_scope() {
    let session = test_session();
    let (entered, observed) = tokio::sync::oneshot::channel();
    let entered = Arc::new(Mutex::new(Some(entered)));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:cancel-binding>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |_, _| {
            let entered = entered.clone();
            Box::pin(async move {
                lock(&entered)
                    .take()
                    .expect("single startup")
                    .send(())
                    .expect("observer");
                std::future::pending::<()>().await;
                Ok(maho_ext_api::EventResult::None)
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let mut binding = Box::pin(session.bind_extensions(Default::default()));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            () = &mut binding => panic!("startup handler must stay pending"),
            result = observed => result.expect("startup entered"),
        }
    })
    .await
    .expect("bounded startup signal");
    assert!(lock(&session.binding_readiness).is_some());
    drop(binding);
    assert!(lock(&session.binding_readiness).is_none());
    assert!(!session.work_barrier.has_active_work());
}

#[tokio::test]
async fn agent_end_publishes_the_session_envelope_with_will_retry() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "done",
            Default::default(),
        )],
        0,
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let _subscription =
        session.subscribe(Arc::new(move |event| lock(&captured).push(event.clone())));
    session
        .prompt("hello", PromptOptions::default())
        .await
        .expect("prompt");
    let events = lock(&events);
    let (messages, will_retry, aborted) = events
        .iter()
        .find_map(|event| match event {
            AgentSessionEvent::AgentEnd {
                messages,
                will_retry,
                aborted,
                ..
            } => Some((messages, *will_retry, *aborted)),
            _ => None,
        })
        .expect("session agent_end envelope");
    assert_eq!((will_retry, aborted), (false, false));
    assert!(
        messages
            .iter()
            .any(|message| message.as_assistant().is_some())
    );
    assert!(events.iter().all(|event| !matches!(
        event,
        AgentSessionEvent::Agent(maho_agent::types::AgentEvent::AgentEnd { .. })
    )));
}

/// senpi test/suite/regressions/3228-agent-end-provider-failure.test.ts and 4328-provider-failure-route:
/// the agent_end projection names the failing route and, when a fallback ran it, the selected model.
#[tokio::test]
async fn agent_end_failure_names_the_selected_model_of_an_active_fallback() {
    use maho_ai::providers::faux::{
        FauxAssistantMessageOptions, FauxModelDefinition, RegisterFauxProviderOptions,
        faux_assistant_message, faux_provider, faux_streams,
    };
    let failed = || {
        faux_assistant_message(
            "",
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some("provider failed".into()),
                ..Default::default()
            },
        )
    };
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        models: Some(
            ["faux-1", "faux-2"]
                .into_iter()
                .map(|id| FauxModelDefinition {
                    id: id.to_owned(),
                    ..Default::default()
                })
                .collect(),
        ),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![failed().into(), failed().into()]);
    let streams = faux_streams(provider.core.clone());
    let session = test_session_with_stream_function(false);
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));
    session.with_settings_manager_mut(|manager| manager.set(crate::settings_manager::SettingsScope::Global, &serde_json::from_value(
        serde_json::json!({"retry":{"enabled":false,"maxRetries":0,"modelFallback":false,"fallbackRevertPolicy":"never"}})
    ).expect("settings")).expect("save settings"));
    let prompt = |text: &'static str| {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            session.prompt(text, PromptOptions::default()),
        )
    };
    // The request ran on the selected model: no selection is reported beside it.
    prompt("first")
        .await
        .expect("bounded prompt")
        .expect("prompt");
    let failure = session.last_provider_failure().expect("failure");
    assert_eq!(
        (failure.provider.as_str(), failure.model.as_deref()),
        ("faux", Some("faux-1"))
    );
    assert_eq!(
        (failure.selected_provider, failure.selected_model),
        (None, None)
    );
    // A fallback rung ran the request: the chain original is the selection.
    session
        .retry_fallback
        .lock()
        .await
        .as_mut()
        .expect("controller")
        .state = Some(crate::retry_fallback::controller::ActiveFallbackState {
        chain_key: "fixture".to_owned(),
        original_selector: "faux/faux-2".to_owned(),
        original_thinking_level: None,
        last_applied_thinking_level: None,
        pinned_by_billing: false,
        pinned: false,
    });
    prompt("second")
        .await
        .expect("bounded prompt")
        .expect("prompt");
    let failure = session.last_provider_failure().expect("failure");
    assert_eq!(failure.model.as_deref(), Some("faux-1"));
    assert_eq!(
        (
            failure.selected_provider.as_deref(),
            failure.selected_model.as_deref()
        ),
        (Some("faux"), Some("faux-2"))
    );
    assert!(
        crate::provider_failure::format_provider_failure(&failure)
            .starts_with("faux-1 on faux (selected: faux-2 on faux) failed: ")
    );
}

#[tokio::test]
async fn begin_compaction_bridges_the_controller_abort_to_the_extension_signal() {
    let session = retry_session(Vec::new(), 0);
    let signal = session
        .extension_context_actions()
        .begin_compaction(maho_ext_api::BeginCompactionOptions {
            reason: maho_ext_api::CompactionReason::Manual,
        })
        .expect("feedback signal");
    let controller = session
        .state()
        .compaction_abort_controller
        .clone()
        .expect("controller");
    controller.abort();
    tokio::time::timeout(std::time::Duration::from_secs(2), signal.cancelled())
        .await
        .expect("controller abort propagates to extension signal");
    assert!(signal.is_aborted());
}

#[tokio::test]
async fn an_extension_abort_reaches_the_compaction_controller() {
    let session = retry_session(Vec::new(), 0);
    let signal = session
        .extension_context_actions()
        .begin_compaction(maho_ext_api::BeginCompactionOptions {
            reason: maho_ext_api::CompactionReason::Manual,
        })
        .expect("feedback signal");
    let controller = session
        .state()
        .compaction_abort_controller
        .clone()
        .expect("controller");
    signal.abort();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        controller.signal().cancelled(),
    )
    .await
    .expect("extension abort propagates to controller");
    assert!(controller.aborted());
}

#[tokio::test]
async fn binding_enforces_builtin_defaults_without_removing_user_tools() {
    let session = test_session();
    session.state().default_tool_names = Some(BTreeSet::from(["read".to_owned()]));
    for (name, builtin) in [("read", true), ("bash", true), ("user-tool", false)] {
        let mut source = empty_source_info();
        source.source = if builtin { "builtin" } else { "inline" }.to_owned();
        source.path = if builtin {
            format!("<builtin:{name}>")
        } else {
            format!("<inline:{name}>")
        };
        session.register_tool_definition(test_definition(name), source, test_tool(name));
    }
    session.set_active_tools_by_name(vec![
        "read".to_owned(),
        "bash".to_owned(),
        "user-tool".to_owned(),
    ]);
    session.bind_extensions(Default::default()).await;
    assert_eq!(session.get_active_tool_names(), ["read", "user-tool"]);
    assert!(session.get_tool_definition("bash").is_some());
}

#[test]
fn all_tools_includes_inactive_definitions_with_source_metadata() {
    let session = test_session();
    let mut definition = test_definition("inactive");
    definition.label = "Inactive label".to_owned();
    definition.exposure = Some(ToolExposure::Search);
    definition.prompt_guidelines = Some(vec!["use with context".to_owned()]);
    let source = SourceInfo {
        path: "inline-extension".to_owned(),
        source: "inline".to_owned(),
        scope: SourceScope::Project,
        origin: SourceOrigin::Package,
        base_dir: Some("/tmp".to_owned()),
    };
    session.register_tool_definition(definition, source.clone(), test_tool("inactive"));
    assert!(
        !session
            .get_active_tool_names()
            .contains(&"inactive".to_owned())
    );
    let tools = session.get_all_tools();
    let info = tools.iter().find(|tool| tool.name == "inactive").unwrap();
    assert_eq!(info.label, "Inactive label");
    assert_eq!(info.source_info, source);
    assert_eq!(info.exposure, ToolExposure::Search);
    assert_eq!(
        info.prompt_guidelines,
        Some(vec!["use with context".to_owned()])
    );
    let exposed = maho_ext_api::ExtensionActions::get_all_tools(&SessionExtensionActions(
        Arc::downgrade(&session.inner),
    ))
    .unwrap();
    assert_eq!(
        exposed
            .iter()
            .find(|tool| tool.name == "inactive")
            .unwrap()
            .label,
        "Inactive label"
    );
}

#[test]
fn all_tools_includes_inactive_definitions_and_preserves_labels() {
    use maho_ext_api::ExtensionActions;
    let session = test_session();
    let mut definition = test_definition("read");
    definition.label = "Read files".into();
    definition.search_keywords = Some(vec!["files".into()]);
    session.register_tool_definition(definition, empty_source_info(), test_tool("read"));
    assert!(session.get_active_tool_names().is_empty());
    let tools = SessionExtensionActions(Arc::downgrade(&session.inner))
        .get_all_tools()
        .unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].label, "Read files");
    assert_eq!(tools[0].search_keywords, ["files"]);
}

#[test]
fn late_search_tool_registration_does_not_expose_it_as_direct() {
    use maho_ext_api::ExtensionSessionActions;
    let session = test_session();
    session.state().extension_tool_context = Some((
        maho_ext_api::ExtensionRuntime::default(),
        Arc::new(|| Err("unused context".into())),
    ));
    let mut definition = test_definition("lookup");
    definition.exposure = Some(ToolExposure::Search);
    SessionExtensionActions(Arc::downgrade(&session.inner))
        .install_registered_tool(maho_ext_api::RegisteredTool {
            definition,
            source_info: empty_source_info(),
        })
        .unwrap();
    assert!(session.get_active_tool_names().is_empty());
    assert_eq!(session.get_all_tools()[0].exposure, ToolExposure::Search);
    assert!(session.get_registered_tool("lookup").is_some());
}

#[test]
fn armed_eval_only_tools_are_withheld_and_restorable() {
    let session = test_session_with_eval_only(vec!["workflow".to_owned()]);
    session.register_tool_definition(
        test_definition("eval"),
        empty_source_info(),
        test_tool("eval"),
    );
    session.register_tool_definition(
        test_definition("workflow"),
        empty_source_info(),
        test_tool("workflow"),
    );
    session.register_tool_definition(
        test_definition("read"),
        empty_source_info(),
        test_tool("read"),
    );
    session.set_active_tools_by_name(vec!["workflow".to_owned(), "read".to_owned()]);
    assert_eq!(session.get_active_tool_names(), vec!["read".to_owned()]);
    assert!(
        session
            .requested_active_tool_names()
            .unwrap()
            .contains(&"workflow".to_owned())
    );
    assert!(
        session
            .agent()
            .removed_tool_hints()
            .contains_key("workflow")
    );
}

#[test]
fn eval_exposed_tools_are_withheld_by_default_once_eval_is_registered() {
    let session = test_session();
    let mut bash = test_definition("bash");
    bash.exposure = Some(ToolExposure::Eval);
    session.register_tool_definition(bash, empty_source_info(), test_tool("bash"));
    session.register_tool_definition(
        test_definition("read"),
        empty_source_info(),
        test_tool("read"),
    );
    session.set_active_tools_by_name(vec!["bash".to_owned(), "read".to_owned()]);
    assert_eq!(
        session.get_active_tool_names(),
        vec!["bash".to_owned(), "read".to_owned()]
    );

    session.register_tool_definition(
        test_definition("eval"),
        empty_source_info(),
        test_tool("eval"),
    );
    session.set_active_tools_by_name(vec![
        "eval".to_owned(),
        "bash".to_owned(),
        "read".to_owned(),
    ]);
    assert_eq!(
        session.get_active_tool_names(),
        vec!["eval".to_owned(), "read".to_owned()]
    );
    assert!(session.agent().removed_tool_hints().contains_key("bash"));
}

#[test]
fn rebuilt_prompt_uses_dynamic_builder_without_custom_prompt() {
    let session = test_session();
    session.rebuild_system_prompt();
    let prompt = session.system_prompt();
    assert!(prompt.contains("## Intent Gate"));
    assert!(prompt.contains("<workstation>"));
    assert!(!prompt.contains("Current date: "));
}

#[test]
fn custom_system_prompt_is_used_verbatim_with_appends() {
    let session = test_session();
    session.set_system_prompt_sources(
        Some("custom baseline".to_owned()),
        vec!["append context".to_owned()],
    );
    assert_eq!(session.system_prompt(), "custom baseline\n\nappend context");
}

#[test]
fn armed_eval_only_shell_and_grep_get_eval_routing_sentences() {
    let session = test_session_with_eval_only(vec!["bash".to_owned(), "grep".to_owned()]);
    session.register_tool_definition(
        test_definition("eval"),
        empty_source_info(),
        test_tool("eval"),
    );
    session.register_tool_definition(
        test_definition("bash"),
        empty_source_info(),
        test_tool("bash"),
    );
    session.register_tool_definition(
        test_definition("grep"),
        empty_source_info(),
        test_tool("grep"),
    );
    session.set_active_tools_by_name(vec![
        "eval".to_owned(),
        "bash".to_owned(),
        "grep".to_owned(),
    ]);
    let prompt = session.system_prompt();
    assert!(prompt.contains("Shell commands run ONLY inside eval cells via tool.bash({ command: \"...\" }); hooks and permissions still apply."));
    assert!(prompt.ends_with("Text search runs ONLY inside eval cells via tool.grep({ pattern: \"...\", path: \"...\" }); it returns structured matches, respects .gitignore, and applies hooks and permissions - prefer it over rg/grep in tool.bash."));
}

#[test]
fn extension_prompt_options_carry_snippets_and_guidelines_of_withheld_eval_only_tools() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session_with_eval_only(vec!["grep".to_owned()]);
    let mut grep = test_definition("grep");
    grep.prompt_snippet = Some("Search file contents".to_owned());
    grep.prompt_guidelines = Some(vec!["Prefer grep for search".to_owned()]);
    session.register_tool_definition(
        test_definition("eval"),
        empty_source_info(),
        test_tool("eval"),
    );
    session.register_tool_definition(grep, empty_source_info(), test_tool("grep"));
    session.set_active_tools_by_name(vec!["eval".to_owned(), "grep".to_owned()]);
    let options =
        SessionExtensionActions(Arc::downgrade(&session.inner)).get_system_prompt_options();
    assert!(!options.tools.contains(&"grep".to_owned()));
    assert_eq!(
        options.tool_snippets.get("grep").map(String::as_str),
        Some("Search file contents")
    );
    assert_eq!(
        options.prompt_guidelines,
        vec!["Prefer grep for search".to_owned()]
    );
}

fn test_session_with_eval_only(names: Vec<String>) -> AgentSession {
    let runtime = ModelRuntime::create_sync(crate::model_runtime::CreateModelRuntimeOptions {
        providers: Some(Vec::new()),
        ..Default::default()
    })
    .expect("valid model runtime");
    AgentSession::new(AgentSessionConfig {
        agent: stub_agent(),
        session_manager: SessionManager::in_memory("/tmp", None, None),
        settings_manager: SettingsManager::from_storage(
            Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: "/tmp".to_owned(),
        agent_dir: None,
        fallback_now: None,
        retry_random: None,
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: BTreeMap::new(),
        custom_tools: Vec::new(),
        model_runtime: Some(runtime),
        model_registry: None,
        uses_default_stream_function: None,
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: Some(names),
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: None,
    })
    .expect("session")
}

fn test_model() -> Model {
    serde_json::from_value(serde_json::json!({
        "id": "faux-1", "name": "faux-1", "api": "faux", "provider": "faux",
        "baseUrl": "", "reasoning": false, "input": [], "contextWindow": 128000, "maxTokens": 4096,
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 }
    }))
    .expect("model")
}

#[test]
fn stream_request_settings_fill_unpinned_timeouts_retries_and_service_tier() {
    let session = test_session();
    let mut model = test_model();
    model.api = "openai-responses".to_owned();
    session.agent.set_model(model.clone());
    session.set_session_fast_mode(true);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([
            ("httpIdleTimeoutMs".into(), serde_json::json!(0)),
            ("websocketConnectTimeoutMs".into(), serde_json::json!(4_000)),
            (
                "retry".into(),
                serde_json::json!({"provider": {"maxRetries": 4, "maxRetryDelayMs": 9_000}}),
            ),
        ]))
    });
    let mut options = maho_ai::types::SimpleStreamOptions::default();
    session
        .apply_stream_request_settings(&model, &mut options)
        .expect("valid settings");
    assert_eq!(options.stream.request.timeout_ms, Some(i32::MAX as u64));
    assert_eq!(options.stream.request.max_retries, Some(4));
    assert_eq!(options.stream.request.max_retry_delay_ms, Some(9_000));
    assert_eq!(options.stream.websocket_connect_timeout_ms, Some(4_000));
    assert_eq!(options.service_tier, Some(ServiceTierPreference::Priority));
    let mut pinned = maho_ai::types::SimpleStreamOptions::default();
    pinned.stream.request.timeout_ms = Some(5);
    session
        .apply_stream_request_settings(&model, &mut pinned)
        .expect("valid settings");
    assert_eq!(pinned.stream.request.timeout_ms, Some(5));
}

#[test]
fn declared_provider_request_policy_owns_the_transport_retry_budget() {
    let session = test_session();
    session.agent.set_model(test_model());
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "retry".into(),
            serde_json::json!({"provider": {"maxRetries": 4}}),
        )]))
    });
    let mut runtime = session.model_runtime().clone();
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                retry_policy: Some(
                    maho_ai::utils::retry_profile::profiles::KIMI_CODE_RETRY_PROFILE.clone(),
                ),
                ..Default::default()
            },
        )
        .expect("provider");
    let mut options = maho_ai::types::SimpleStreamOptions::default();
    session
        .apply_stream_request_settings(&test_model(), &mut options)
        .expect("valid settings");
    assert_eq!(options.stream.request.max_retries, Some(0));
}

#[test]
fn request_headers_merge_over_provider_attribution_headers() {
    let session = test_session();
    // SAFETY-DIVERGENCE(senpi packages/coding-agent/src/core/telemetry.ts): attribution headers are opt-in; enable explicitly to cover the merge.
    session.with_settings_manager_mut(|manager| {
        manager
            .set(
                crate::settings_manager::SettingsScope::Global,
                &crate::settings_manager::Settings::from_iter([(
                    "enableInstallTelemetry".to_owned(),
                    Value::Bool(true),
                )]),
            )
            .expect("enable install telemetry");
    });
    let mut model = test_model();
    model.provider = "openrouter".to_owned();
    let request: ProviderHeaders = [
        ("HTTP-Referer".to_owned(), None),
        ("x-request".to_owned(), Some("1".to_owned())),
    ]
    .into_iter()
    .collect();
    let headers = session.merge_request_attribution_headers(&model, None, request);
    assert_eq!(
        headers.get("X-OpenRouter-Categories"),
        Some(&Some("cli-agent".to_owned()))
    );
    assert_eq!(headers.get("HTTP-Referer"), Some(&None));
    assert_eq!(headers.get("x-request"), Some(&Some("1".to_owned())));
}

#[test]
fn request_headers_carry_no_attribution_headers_by_default() {
    let session = test_session();
    let mut model = test_model();
    model.provider = "openrouter".to_owned();
    let request: ProviderHeaders = [("x-request".to_owned(), Some("1".to_owned()))]
        .into_iter()
        .collect();
    let headers = session.merge_request_attribution_headers(&model, None, request);
    assert!(!headers.contains_key("X-OpenRouter-Categories"));
    assert_eq!(headers.get("x-request"), Some(&Some("1".to_owned())));
}

#[test]
fn cursor_admission_caps_tool_results_only_for_cursor_providers() {
    let session = test_session();
    let long = "a".repeat(5000);
    let message: AgentMessage = serde_json::from_value(serde_json::json!({
        "role": "toolResult", "toolCallId": "1", "toolName": "read", "isError": false, "timestamp": 0,
        "content": [{ "type": "text", "text": long }]
    })).expect("message");
    session.agent.set_model(test_model());
    assert_eq!(
        session.admit_cursor_context(vec![message.clone()]),
        vec![message.clone()]
    );
    let mut cursor = test_model();
    cursor.provider = "cursor".to_owned();
    cursor.id = "maho-test-cursor-admission-unobserved".to_owned();
    session.agent.set_model(cursor);
    let admitted = serde_json::to_value(session.admit_cursor_context(vec![message])).expect("json");
    let text = admitted[0]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(text.ends_with("...[truncated]"));
    assert!(text.chars().count() <= crate::cursor_history_admission::CURSOR_TOOL_RESULT_MAX_CHARS);
}

#[test]
fn declared_retry_profile_ignores_global_budget_and_accepts_provider_override() {
    let session = test_session();
    session.agent.set_model(test_model());
    session
        .with_settings_manager_mut(|manager| {
            manager.set(
                crate::settings_manager::SettingsScope::Global,
                &Map::from_iter([(
                    "retry".to_owned(),
                    serde_json::json!({"maxRetries": 2, "baseDelayMs": 1}),
                )]),
            )
        })
        .expect("settings");
    let mut runtime = session.model_runtime().clone();
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                retry_policy: Some(
                    maho_ai::utils::retry_profile::profiles::KIMI_CODE_RETRY_PROFILE.clone(),
                ),
                ..Default::default()
            },
        )
        .expect("provider");
    let profile = session.resolve_retry_profile();
    assert_eq!(
        (profile.turn.max_retries, profile.turn.backoff.base_delay_ms),
        (9, 500.0)
    );
    session
        .with_settings_manager_mut(|manager| {
            manager.set(
                crate::settings_manager::SettingsScope::Global,
                &Map::from_iter([(
                    "retry".to_owned(),
                    serde_json::json!({"providers": {"faux": {
                        "turn": {"maxRetries": 3, "baseDelayMs": 7, "enabled": false}
                    }}}),
                )]),
            )
        })
        .expect("override");
    let profile = session.resolve_retry_profile();
    assert_eq!(
        (profile.turn.max_retries, profile.turn.backoff.base_delay_ms),
        (3, 7.0)
    );
    assert!(!profile.turn.enabled);
}

#[test]
fn extension_context_on_user_activity_forwards_until_unsubscribed() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let seen: Arc<Mutex<Vec<UserActivityKind>>> = Arc::default();
    let recorded = Arc::clone(&seen);
    let unsubscribe = actions
        .on_user_activity(Arc::new(move |kind| lock(&recorded).push(kind)))
        .expect("session reports activity");
    session.record_user_activity(UserActivityKind::Draft);
    session.record_user_activity(UserActivityKind::Prompt);
    unsubscribe();
    session.record_user_activity(UserActivityKind::Draft);
    assert_eq!(
        lock(&seen).clone(),
        vec![UserActivityKind::Draft, UserActivityKind::Prompt]
    );
}

#[tokio::test]
async fn extension_context_prompt_cache_prefix_request_is_the_empty_turn_prefix() {
    use maho_ext_api::{
        ExtensionContextActions, PromptCachePrefixRequestOptions, PromptCachePrefixResult,
    };
    let session = test_session();
    session.agent.set_model(test_model());
    session.register_tool_definition(
        test_definition("read"),
        empty_source_info(),
        test_tool("read"),
    );
    session.set_active_tools_by_name(vec!["read".to_owned()]);
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let result = actions
        .get_prompt_cache_prefix_request(PromptCachePrefixRequestOptions {
            sizes_only: true,
            signal: None,
        })
        .await
        .expect("live session");
    let PromptCachePrefixResult::Ready(request) = result else {
        panic!("prefix skipped");
    };
    assert_eq!(request.model.id, "faux-1");
    assert!(request.context.messages.is_empty());
    assert_eq!(
        request.context.system_prompt.as_deref(),
        Some(session.state().base_system_prompt.as_str())
    );
    assert_eq!(
        request
            .context
            .tools
            .unwrap_or_default()
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        vec!["read"]
    );
    assert_eq!(
        request.options.stream.session_id,
        Some(session.session_id())
    );
    assert!(request.options.stream.request.api_key.is_none());

    let controller = maho_ai::utils::abort::AbortController::new();
    controller.abort(None);
    let cancelled = actions
        .get_prompt_cache_prefix_request(PromptCachePrefixRequestOptions {
            sizes_only: true,
            signal: Some(controller.signal()),
        })
        .await
        .expect("live session");
    assert!(matches!(cancelled, PromptCachePrefixResult::Skipped(_)));
}

/// senpi#2115 and `ready`: a prefix build waits for the session start to settle, and a prompt
/// composing its turn cancels every in-flight build with the prompt-started reason.
#[tokio::test]
async fn prefix_builds_wait_for_session_start_and_a_prompt_cancels_them() {
    use maho_ext_api::{PromptCachePrefixRequestOptions, PromptCachePrefixResult};
    fn pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) -> bool {
        future
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            .is_pending()
    }
    let options = || PromptCachePrefixRequestOptions {
        sizes_only: true,
        signal: None,
    };
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "done",
            Default::default(),
        )],
        0,
    );
    let settlement = session.begin_session_start_settlement();
    let mut cancelled = std::pin::pin!(session.prompt_cache_prefix_request(options()));
    assert!(pending(cancelled.as_mut()));
    session
        .prompt("hello", PromptOptions::default())
        .await
        .expect("prompt");
    match cancelled.await {
        PromptCachePrefixResult::Skipped(reason) => assert_eq!(
            reason,
            crate::prompt_cache_prefix_request::PROMPT_STARTED_REASON
        ),
        PromptCachePrefixResult::Ready(_) => panic!("a prompt must cancel the build"),
    }
    let mut waiting = std::pin::pin!(session.prompt_cache_prefix_request(options()));
    assert!(pending(waiting.as_mut()));
    drop(settlement);
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("settled build completes"),
        PromptCachePrefixResult::Ready(_)
    ));
}

#[test]
fn extension_context_reads_configured_settings_and_timeout_bounds() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    session.register_tool_definition(
        test_definition("read"),
        empty_source_info(),
        test_tool("read"),
    );
    session.set_active_tools_by_name(vec!["read".to_owned()]);
    let options =
        SessionExtensionActions(Arc::downgrade(&session.inner)).get_system_prompt_options();
    assert_eq!(options.tools, vec!["read"]);
    assert_eq!(options.cwd, std::path::PathBuf::from(session.cwd()));
    session.set_system_prompt_sources(
        Some("custom baseline".to_owned()),
        vec!["append context".to_owned()],
    );
    let options =
        SessionExtensionActions(Arc::downgrade(&session.inner)).get_system_prompt_options();
    assert_eq!(options.custom_prompt.as_deref(), Some("custom baseline"));
    assert_eq!(
        options.append_system_prompt.as_deref(),
        Some("append context")
    );
    session
        .agent
        .set_system_prompt("hook selected prompt".to_owned());
    assert_eq!(session.system_prompt(), "hook selected prompt");
    session.with_settings_manager_mut(|manager| manager.set(
        crate::settings_manager::SettingsScope::Global,
        &Map::from_iter([
            ("promptCache".to_owned(), serde_json::json!({"goalBackstopMaxSeconds": 99, "cacheAwareTimeouts": false,
                "keepAlive": {"enabled": true, "maxRequestsPerSession": 8, "maxCostUsdPerSession": 0.2, "marginSeconds": 12}})),
            ("lookAt".to_owned(), serde_json::json!({"enabled": false, "models": ["faux/faux-1"]})),
            ("askUser".to_owned(), serde_json::json!({"enabled": false, "timeoutMinutes": 130.5})),
            ("images".to_owned(), serde_json::json!({"autoResize": false, "blockImages": true})),
        ]),
    )).expect("settings");
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    assert_eq!(actions.get_prompt_cache_safe_wait_seconds(), None);
    assert_eq!(actions.get_prompt_cache_goal_backstop_max_seconds(), 99.0);
    let keep_alive = actions.get_prompt_cache_keep_alive_settings();
    assert!(keep_alive.enabled);
    assert_eq!(
        (
            keep_alive.max_requests_per_session,
            keep_alive.margin_seconds
        ),
        (8, 12.0)
    );
    assert_eq!(keep_alive.max_cost_usd_per_session, 0.2);
    assert!(!actions.get_look_at_settings().enabled);
    assert_eq!(
        actions.get_look_at_settings().models,
        Some(vec!["faux/faux-1".to_owned()])
    );
    assert!(!actions.get_ask_user_settings().enabled);
    assert_eq!(actions.get_ask_user_settings().timeout_minutes, 120.0);
    assert!(!actions.get_image_settings().auto_resize);
    assert!(actions.get_image_settings().block_images);
}

#[test]
fn provider_turn_override_applies_all_validated_backoff_knobs() {
    let session = test_session();
    session.agent.set_model(test_model());
    let mut runtime = session.model_runtime().clone();
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                retry_policy: Some(
                    maho_ai::utils::retry_profile::profiles::KIMI_CODE_RETRY_PROFILE.clone(),
                ),
                ..Default::default()
            },
        )
        .expect("provider");
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "retry".to_owned(),
            serde_json::json!({"providers": {"faux": {"turn": {
                "growthFactor": 3, "perAttemptCapMs": null, "serverHintMaxDelayMs": 45,
                "jitter": {"mode": "subtractive", "ratio": 0.5}
            }}}}),
        )]))
    });
    let profile = session.resolve_retry_profile();
    assert_eq!(profile.turn.backoff.growth_factor, 3.0);
    assert_eq!(profile.turn.backoff.per_attempt_cap_ms, None);
    assert_eq!(
        profile.turn.backoff.jitter,
        maho_ai::utils::retry_profile::types::RetryJitterPolicy::Subtractive { ratio: 0.5 }
    );
    assert!(matches!(profile.turn.server_hint,
        maho_ai::utils::retry_profile::types::RetryServerHintPolicy::Override { ceiling, .. }
            if ceiling.max_delay_ms == Some(45)));
}

#[tokio::test]
async fn handoff_window_keeps_the_reload_gate_closed_after_compaction_finishes() {
    use maho_ext_api::ExtensionContextActions;
    // Given a compaction whose transcript is already written but whose extension resume has not been sent.
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    assert!(!actions.is_compacting());
    session.state().compaction_handoff_pending = true;

    // Then the extension-facing gate still reports compaction, so a config reload defers instead of
    // replacing the runtime under the resume send.
    assert!(actions.is_compacting());
    assert!(!session.is_compacting());

    // And the wake admission path is untouched: the resume itself may still start a turn.
    session.state().compaction_handoff_pending = false;
    assert!(!actions.is_compacting());
}

#[tokio::test]
async fn extension_compaction_signal_tracks_abort_and_feedback_completion() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let signal = actions
        .begin_compaction(maho_ext_api::BeginCompactionOptions {
            reason: maho_ext_api::CompactionReason::Manual,
        })
        .expect("feedback admitted");
    assert!(session.is_compacting());
    assert!(
        actions
            .begin_compaction(maho_ext_api::BeginCompactionOptions {
                reason: maho_ext_api::CompactionReason::Manual,
            })
            .is_none()
    );
    let cancelled = signal.cancelled();
    tokio::pin!(cancelled);
    session.abort_compaction();
    tokio::time::timeout(std::time::Duration::from_secs(1), cancelled)
        .await
        .expect("abort signal");
    actions.end_compaction(maho_ext_api::EndCompactionOptions {
        reason: maho_ext_api::CompactionReason::Manual,
        signal: Some(signal.clone()),
        aborted: Some(true),
        error_message: None,
    });
    assert!(signal.is_aborted());
    assert!(!session.is_compacting());
    assert_eq!(session.compaction_state().status(), "aborted");
    assert_eq!(session.compaction_state().generation(), 1);
}

#[tokio::test]
async fn custom_message_end_persists_custom_entry() {
    // Given a session and an extension custom message.
    let session = test_session();
    let message = AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(
        maho_agent::harness::messages::CustomMessage {
            role: "custom".to_owned(),
            custom_type: "notice".to_owned(),
            content: maho_agent::harness::messages::CustomMessageContent::Text(
                "payload".to_owned(),
            ),
            display: true,
            details: Some(serde_json::json!({"origin": "extension"})),
            timestamp: 0,
        },
    ));
    // When the finalized message passes through session persistence.
    session
        .process_agent_event(
            maho_agent::types::AgentEvent::MessageEnd { message },
            maho_ai::utils::abort::AbortController::new().signal(),
        )
        .await;
    // Then it is stored as a custom entry, not an LLM message.
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["type"], "custom_message");
    assert_eq!(entries[0]["customType"], "notice");
    assert_eq!(entries[0]["content"], "payload");
    assert_eq!(entries[0]["details"]["origin"], "extension");
    assert_eq!(session.message_revision(), 1);
}

#[tokio::test]
async fn nontriggering_custom_messages_flush_at_turn_end() {
    let session = test_session();
    session
        .state()
        .pending_custom_messages
        .push(maho_agent::harness::messages::CustomMessage {
            role: "custom".into(),
            custom_type: "aside".into(),
            content: maho_agent::harness::messages::CustomMessageContent::Text("after turn".into()),
            display: true,
            details: None,
            timestamp: 0,
        });
    session
        .process_agent_event(
            maho_agent::types::AgentEvent::TurnEnd {
                message: make_user_message("turn", None, None),
                tool_results: Vec::new(),
            },
            maho_ai::utils::abort::AbortController::new().signal(),
        )
        .await;
    assert!(session.state().pending_custom_messages.is_empty());
    assert_eq!(session.messages()[0].role(), "custom");
    assert_eq!(
        session
            .with_session_manager(|manager| manager.entries())
            .len(),
        1
    );
}

#[tokio::test]
async fn replacement_is_retained_in_later_turn_events() {
    // Given an earlier message_end replacement and a later turn_end carrying the original.
    let session = test_session();
    let original = make_user_message("original", None, None);
    let replacement = make_user_message("replacement", None, None);
    session
        .state()
        .message_replacements
        .push((original.clone(), replacement.clone()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let _subscription =
        session.subscribe(Arc::new(move |event| lock(&captured).push(event.clone())));
    // When the turn ends.
    session
        .process_agent_event(
            maho_agent::types::AgentEvent::TurnEnd {
                message: original,
                tool_results: Vec::new(),
            },
            maho_ai::utils::abort::AbortController::new().signal(),
        )
        .await;
    // Then listeners receive the replacement, and the next turn advances.
    assert!(matches!(&lock(&events)[0], AgentSessionEvent::Agent(
        maho_agent::types::AgentEvent::TurnEnd { message, .. }
    ) if message == &replacement));
    assert_eq!(session.state().turn_index, 1);
}

#[tokio::test]
async fn extension_idle_tracks_prompt_work_before_streaming() {
    let session = test_session();
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    assert!(maho_ext_api::ExtensionContextActions::is_idle(&actions));
    let work = session.work_barrier.begin();
    // senpi: input hooks run before `_isAgentRunActive` flips, so admission work alone is idle.
    assert!(maho_ext_api::ExtensionContextActions::is_idle(&actions));
    session.agent_run_active.store(true, Ordering::SeqCst);
    assert!(!maho_ext_api::ExtensionContextActions::is_idle(&actions));
    drop(work);
    session.emit_agent_settled().await;
    assert!(maho_ext_api::ExtensionContextActions::is_idle(&actions));
    session.dispose().await;
}

#[tokio::test]
async fn agent_start_resets_turn_index() {
    // Given a session whose previous run ended on a later turn.
    let session = test_session();
    session.state().turn_index = 4;
    // When a new run starts.
    session
        .process_agent_event(
            maho_agent::types::AgentEvent::AgentStart,
            maho_ai::utils::abort::AbortController::new().signal(),
        )
        .await;
    // Then its first extension turn starts at zero.
    assert_eq!(session.state().turn_index, 0);
}

#[tokio::test]
async fn agent_start_closes_previous_agent_end_boundary() {
    // Given a run that ended and left its agent_end boundary open (retry/continuation).
    let session = test_session();
    let boundary = session
        .state()
        .abort_provenance
        .begin_agent_end(Vec::new(), true, false);
    session.state().abort_provenance.end_agent_end(&boundary);
    // When the next run starts.
    session
        .process_agent_event(
            maho_agent::types::AgentEvent::AgentStart,
            maho_ai::utils::abort::AbortController::new().signal(),
        )
        .await;
    // Then a user abort is no longer swallowed as a late join of the finished run.
    let mut state = session.state();
    assert!(!state.abort_provenance.has_open_agent_end_boundary());
    assert!(
        state
            .abort_provenance
            .join_open_boundary(maho_ext_api::AbortSource::User)
            .is_none()
    );
}

fn retry_session(
    responses: Vec<maho_ai::types::AssistantMessage>,
    max_retries: u32,
) -> AgentSession {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(responses.into_iter().map(Into::into).collect());
    let streams = faux_streams(provider.core.clone());
    let session = test_session_with_stream_function(false);
    // senpi test/suite/harness.ts: the faux provider is registered, so `prompt()`'s auth gate admits it.
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));
    session.with_settings_manager_mut(|manager| manager.set(crate::settings_manager::SettingsScope::Global, &serde_json::from_value(
        serde_json::json!({"retry":{"enabled":true,"maxRetries":max_retries,"baseDelayMs":0,"modelFallback":false}})
    ).expect("settings")).expect("save settings"));
    session
}

#[tokio::test]
async fn generated_branch_summary_is_attached_at_target_with_source_identity() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("branch digest", Default::default())
            .into(),
    ]);
    let session = test_session_with_stream_function(false);
    route_agent_stream_to_model_runtime(&session);
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("faux auth");
    let root = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"root","timestamp":0}))
    });
    let old = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"branch","timestamp":1}))
    });
    session.rebuild_session_context().expect("context");
    let result = session
        .navigate_tree(
            root["id"].as_str().expect("root"),
            TreeNavigationOptions {
                summarize: Some(true),
                intent: Some(TreeNavigationIntent::Resume),
                ..Default::default()
            },
        )
        .await
        .expect("summary navigation");
    let summary = result.summary_entry.expect("summary entry");
    assert_eq!(summary["fromId"], old["id"]);
    assert!(
        summary["summary"]
            .as_str()
            .expect("summary")
            .ends_with("branch digest")
    );
    assert_eq!(summary["fromHook"], false);
    assert_eq!(
        session.with_session_manager(|manager| manager.leaf_id().map(str::to_owned)),
        root["id"].as_str().map(str::to_owned)
    );
    assert_eq!(session.messages().len(), 1);
}

#[tokio::test]
async fn stalled_summary_aborts_request_under_its_duration_override() {
    struct StalledStreams(std::sync::Mutex<Option<maho_ai::utils::abort::AbortSignal>>);
    impl maho_ai::types::ProviderStreams for StalledStreams {
        fn stream(
            &self,
            _: &Model,
            _: &maho_ai::types::Context,
            _: Option<maho_ai::types::StreamOptions>,
        ) -> maho_ai::types::AssistantMessageEventStream {
            panic!("summary runs through the agent stream function")
        }
        fn stream_simple(
            &self,
            _: &Model,
            _: &maho_ai::types::Context,
            options: Option<maho_ai::types::SimpleStreamOptions>,
        ) -> maho_ai::types::AssistantMessageEventStream {
            *self.0.lock().expect("signal") =
                options.and_then(|options| options.stream.request.signal);
            maho_ai::types::AssistantMessageEventStream::assistant()
        }
    }
    let streams = Arc::new(StalledStreams(std::sync::Mutex::new(None)));
    let session = test_session_with_stream_function(false);
    route_agent_stream_to_model_runtime(&session);
    let mut model = test_model();
    model.provider = "stalled-summary".to_owned();
    session.agent.set_model(model.clone());
    let provider = maho_ai::models::create_provider(maho_ai::models::CreateProviderOptions {
        id: model.provider.clone(),
        name: None,
        base_url: None,
        headers: None,
        auth: None,
        models: vec![model],
        fetch_models: None,
        restore_models: None,
        filter_models: None,
        api: maho_ai::models::ProviderApi::Single(streams.clone()),
        images: Default::default(),
    })
    .expect("valid stalled provider");
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider);
    runtime
        .register_provider(
            "stalled-summary",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("stalled-fixture".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("fixture auth");
    let controller = maho_ai::utils::abort::AbortController::new();
    // senpi `completeSummarization(..., summarizationMaxDurationMsOverride)`: compaction passes
    // the `compaction.summarizationMaxDurationMs` setting; branch summaries pass none.
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        session.complete_summary_stream(
            &session.model(),
            &maho_ai::types::Context::default(),
            Some(maho_ai::types::StreamOptions {
                request: maho_ai::types::ProviderRequestOptions {
                    signal: Some(controller.signal()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            None,
            Some(1.0),
        ),
    )
    .await
    .expect("summary deadline");
    let error = result.expect_err("stalled provider").to_string();
    assert!(error.contains("wall-clock budget"), "{error}");
    assert!(
        streams
            .0
            .lock()
            .expect("signal")
            .as_ref()
            .expect("request signal")
            .aborted()
    );
    assert!(!controller.signal().aborted());
    assert!(session.with_session_manager(|manager| manager.entries().is_empty()));
    session.dispose().await;
}

#[tokio::test]
async fn aborted_branch_summary_does_not_request_or_change_context() {
    let session = test_session_with_stream_function(false);
    let controller = maho_ai::utils::abort::AbortController::new();
    let signal = controller.signal();
    session.state().branch_summary_abort_controller = Some(controller);
    session.abort_branch_summary();
    let result = session.generate_branch_summary_with_signal(&[serde_json::json!({
        "type":"message","id":"branch","parentId":null,"message":{"role":"user","content":"branch task","timestamp":0}
    })], None, false, signal).await.unwrap();
    assert_eq!(result["aborted"], true);
    assert!(session.messages().is_empty());
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .is_empty()
    );
}

#[tokio::test]
async fn aborted_branch_provider_response_preserves_navigation_context() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message(
            "",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Aborted),
                ..Default::default()
            },
        )
        .into(),
    ]);
    let session = test_session_with_stream_function(false);
    route_agent_stream_to_model_runtime(&session);
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("faux auth");
    let root = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"root","timestamp":0}))
    });
    let leaf = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"branch","timestamp":1}))
    });
    session.rebuild_session_context().expect("context");
    let result = session
        .navigate_tree(
            root["id"].as_str().expect("root"),
            TreeNavigationOptions {
                summarize: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("cancelled navigation");
    assert!(result.cancelled);
    assert_eq!(result.aborted, Some(true));
    assert_eq!(
        session.with_session_manager(|manager| manager.leaf_id().map(str::to_owned)),
        leaf["id"].as_str().map(str::to_owned)
    );
    assert_eq!(
        session.with_session_manager(|manager| manager.entries().len()),
        2
    );
    assert!(!session.is_compacting());
}

#[tokio::test]
async fn manual_compaction_runs_faux_summary_and_records_file_details() {
    let (session, provider) = faux_compaction_session().await;
    let result = session.compact(None).await.expect("compaction");
    assert_eq!(
        result.summary,
        "digest\n\n---\n\n**Turn Context (split turn):**\n\nprefix digest"
    );
    assert!(result.details.expect("file details")["readFiles"].is_array());
    assert!(result.usage.is_some());
    assert_eq!(
        result.estimated_tokens_after,
        Some(
            session
                .with_session_manager(|manager| manager.current_context())
                .messages
                .iter()
                .map(crate::compaction::compaction::estimate_tokens)
                .sum::<u64>() as i64
        )
    );
    assert!(!session.is_compacting());
    assert_eq!(session.compaction_state().status(), "completed");
    assert_eq!(session.compaction_state().generation(), 1);
    assert_eq!(session.model().id, "faux-1");
    assert_eq!(
        provider
            .get_call_log()
            .iter()
            .map(|call| call.model_id.as_str())
            .collect::<Vec<_>>(),
        ["summary", "summary"]
    );
    assert_eq!(
        session.with_session_manager(|manager| {
            manager.entries().last().expect("entry")["type"].clone()
        }),
        "compaction"
    );
}

/// A faux session with two summary responses and a context big enough to compact.
async fn faux_compaction_session() -> (AgentSession, maho_ai::providers::faux::FauxProviderHandle) {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        models: Some(vec![
            maho_ai::providers::faux::FauxModelDefinition {
                id: "faux-1".to_owned(),
                ..Default::default()
            },
            maho_ai::providers::faux::FauxModelDefinition {
                id: "summary".to_owned(),
                ..Default::default()
            },
        ]),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("digest", Default::default()).into(),
        maho_ai::providers::faux::faux_assistant_message("prefix digest", Default::default())
            .into(),
    ]);
    let session = test_session_with_stream_function(false);
    route_agent_stream_to_model_runtime(&session);
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("auth");
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"keepRecentTokens":1,"model":"faux/summary"}),
        )]))
    });
    session.with_session_manager_mut(|manager| {
        manager
            .append_message(serde_json::json!({"role":"user","content":"old task","timestamp":0}))
    });
    session.with_session_manager_mut(|manager| {
        manager.append_message(
            serde_json::json!({"role":"user","content":"recent task","timestamp":1}),
        )
    });
    session.with_session_manager_mut(|manager| {
        manager.append_message(
            serde_json::to_value(maho_ai::providers::faux::faux_assistant_message(
                "recent answer",
                Default::default(),
            ))
            .expect("assistant"),
        )
    });
    session.rebuild_session_context().expect("context");
    (session, provider)
}

/// An extension's `ctx.compact` reaches the log as `extension`, so an automatic trigger is never
/// reported as the user's `/compact` and the circuit breaker keeps governing it.
#[tokio::test]
async fn extension_compaction_is_labeled_extension() {
    let (session, _provider) = faux_compaction_session().await;
    let reasons = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&reasons);
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::CompactionStart { reason, .. }
        | AgentSessionEvent::CompactionEnd { reason, .. } = event
        {
            lock(&seen).push(*reason);
        }
    }));
    session
        .compact_from_extension(None)
        .await
        .expect("extension compaction");
    assert_eq!(
        lock(&reasons).clone(),
        [
            maho_ext_api::CompactionReason::Extension,
            maho_ext_api::CompactionReason::Extension
        ]
    );
}

// A relative reset keeps the account cooldown off the wall clock the test session runs on.
const SPENT_ACCOUNT_LIMIT: &str = r#"429 {"error":{"type":"rate_limit_error","message":"You have hit your session limit; resets in 5 hours"}}"#;

/// senpi test/suite/regressions/3131-spent-account.test.ts fixture: a keyed faux session whose primary
/// account was spent by a real account-limited turn, plus authenticated alternates on other providers.
async fn spent_account_session(
    alternates: &[(&str, u64)],
    compaction: Value,
) -> (AgentSession, maho_ai::providers::faux::FauxProviderHandle) {
    use maho_ai::providers::faux::{
        FauxAssistantMessageOptions, FauxModelDefinition, RegisterFauxProviderOptions,
        faux_assistant_message, faux_provider,
    };
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        models: Some(vec![FauxModelDefinition {
            id: "primary".to_owned(),
            context_window: Some(1_000_000),
            ..Default::default()
        }]),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        faux_assistant_message(
            "",
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some(SPENT_ACCOUNT_LIMIT.to_owned()),
                ..Default::default()
            },
        )
        .into(),
    ]);
    let session = test_session_with_stream_function(false);
    route_agent_stream_to_model_runtime(&session);
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    for (name, context_window) in alternates {
        let alternate = faux_provider(RegisterFauxProviderOptions {
            provider: Some((*name).to_owned()),
            tokens_per_second: Some(0.0),
            models: Some(vec![FauxModelDefinition {
                id: (*name).to_owned(),
                context_window: Some(*context_window),
                max_tokens: Some(*context_window / 10),
                ..Default::default()
            }]),
            ..Default::default()
        })
        .expect("valid alternate provider");
        alternate.set_responses(vec![
            faux_assistant_message(format!("{name} summary"), Default::default()).into(),
            faux_assistant_message(format!("{name} prefix"), Default::default()).into(),
        ]);
        runtime.register_native_provider(alternate.provider.clone());
    }
    for name in std::iter::once("faux").chain(alternates.iter().map(|(name, _)| *name)) {
        runtime
            .register_provider(
                name,
                crate::provider_composer::ProviderConfigInput {
                    config: crate::model_config_schema::ModelsJsonProvider {
                        api_key: Some("faux-test".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .expect("auth");
    }
    session
        .agent
        .set_model(provider.get_model(Some("primary")).expect("model"));
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([
            ("compaction".to_owned(), compaction),
            ("retry".to_owned(), serde_json::json!({"enabled":false})),
        ]))
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("hit the account limit", Default::default()),
    )
    .await
    .expect("bounded account-limited turn")
    .ok();
    for text in ["older turn", "recent turn"] {
        session.with_session_manager_mut(|manager| {
            manager.append_message(
                serde_json::json!({"role":"user","content":text.repeat(100),"timestamp":1}),
            )
        });
        session.with_session_manager_mut(|manager| {
            manager.append_message(
                serde_json::to_value(maho_ai::providers::faux::faux_assistant_message(
                    "prior answer".repeat(100),
                    Default::default(),
                ))
                .expect("assistant"),
            )
        });
    }
    session.rebuild_session_context().expect("context");
    (session, provider)
}

fn spent_primary_calls(provider: &maho_ai::providers::faux::FauxProviderHandle) -> usize {
    provider.get_call_log().len()
}

/// senpi 3131-spent-account.test.ts "reports the account limit without a summary request when no usable
/// model exists": the spent account fails compaction with the account advice and makes no request.
#[tokio::test]
async fn spent_account_without_usable_model_fails_compaction_without_a_summary_request() {
    let (session, provider) =
        spent_account_session(&[], serde_json::json!({"keepRecentTokens":1})).await;
    assert!(
        session
            .retry_fallback
            .lock()
            .await
            .as_mut()
            .expect("controller")
            .is_provider_spent("faux")
    );
    let ends = Arc::new(Mutex::new(Vec::new()));
    let observed = ends.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::CompactionEnd { error_message, .. } = event {
            lock(&observed).push(error_message.clone());
        }
    }));
    let calls_before = spent_primary_calls(&provider);
    let error = session.compact(None).await.expect_err("spent account");
    assert_eq!(
        error,
        "The faux account usage limit has been reached (resets in 5 hours). Switch to another provider with /model, or configure another provider in retry.fallbackChains."
    );
    assert_eq!(spent_primary_calls(&provider), calls_before);
    let last_end = lock(&ends)
        .last()
        .cloned()
        .flatten()
        .expect("compaction_end error");
    assert!(
        last_end.contains(
            "The faux account usage limit has been reached (resets in 5 hours). Switch to another provider with /model"
        ),
        "compaction_end errorMessage: {last_end}"
    );
}

/// The resolver reads the spent accounts the controller publishes, so a task holding the controller lock
/// cannot make a spent provider look usable.
#[tokio::test]
async fn spent_account_stays_spent_while_the_controller_lock_is_held() {
    let (session, _provider) =
        spent_account_session(&[], serde_json::json!({"keepRecentTokens":1})).await;
    let held = session.retry_fallback.lock().await;
    let error = session
        .resolve_compaction_model(&session.model())
        .expect_err("spent account under contention");
    drop(held);
    assert_eq!(
        error,
        "The faux account usage limit has been reached (resets in 5 hours). Switch to another provider with /model, or configure another provider in retry.fallbackChains."
    );
}

/// senpi 3131-spent-account.test.ts "skips an authenticated summary alternate whose context window cannot
/// fit the input": a spent account summarizes on the first authenticated model that fits.
#[tokio::test]
async fn spent_account_compacts_on_an_authenticated_alternate_that_fits() {
    let (session, provider) = spent_account_session(
        &[("tiny", 1_000), ("roomy", 128_000)],
        serde_json::json!({"keepRecentTokens":1}),
    )
    .await;
    let calls_before = spent_primary_calls(&provider);
    let resolved = session
        .resolve_compaction_model(&session.model())
        .expect("usable alternate");
    assert_eq!(
        (resolved.provider.as_str(), resolved.id.as_str()),
        ("roomy", "roomy")
    );
    let result = session.compact(None).await.expect("compaction");
    assert!(result.summary.starts_with("roomy summary"));
    assert_eq!(spent_primary_calls(&provider), calls_before);
    assert_eq!(session.model().id, "primary");
}

/// senpi `_resolveCompactionModel`: a spent account uses a usable configured override before any other
/// authenticated model, and a deliberate manual selection clears the spent account (3131 "allows a
/// deliberate manual model selection to probe an account again").
#[tokio::test]
async fn spent_account_prefers_the_override_and_a_manual_selection_clears_it() {
    let (session, _provider) = spent_account_session(
        &[("roomy", 128_000), ("other", 128_000)],
        serde_json::json!({"keepRecentTokens":1,"model":"other/other"}),
    )
    .await;
    let resolved = session
        .resolve_compaction_model(&session.model())
        .expect("override");
    assert_eq!(resolved.provider, "other");
    let primary = session.model();
    session
        .set_session_model(primary.clone())
        .await
        .expect("manual selection");
    assert!(
        !session
            .retry_fallback
            .lock()
            .await
            .as_mut()
            .expect("controller")
            .is_provider_spent("faux")
    );
    assert_eq!(
        session
            .resolve_compaction_model(&primary)
            .expect("healthy override")
            .provider,
        "other"
    );
}

/// senpi#7870: the refusal a spent account with nowhere to route ends a turn on is recorded, so a binding that
/// only receives the failure as a string can answer its `errorCode` and the reset the provider stated.
#[tokio::test]
async fn the_usage_limit_refusal_is_recorded_with_the_stated_reset() {
    let (session, _provider) =
        spent_account_session(&[], serde_json::json!({"keepRecentTokens":1})).await;
    let error = session
        .resolve_compaction_model(&session.model())
        .expect_err("spent account");
    let refusal = session
        .usage_limit_refusal_for(&error)
        .expect("the refusal the turn ended on");
    assert_eq!(
        refusal.message,
        "The faux account usage limit has been reached (resets in 5 hours). Switch to another provider with /model, or configure another provider in retry.fallbackChains."
    );
    // "resets in 5 hours" is a stated length, so the instant it lifts at travels with the refusal.
    let now = session.fallback_now();
    let resets_at = refusal.resets_at.expect("a stated reset");
    assert!(
        (resets_at as f64 - (now + 5.0 * 3_600_000.0)).abs() < 60_000.0,
        "resets_at {resets_at} should be five hours past {now}"
    );
    assert_eq!(
        refusal,
        session.last_usage_limit_refusal().expect("recorded")
    );
}

/// senpi#7870 HIGH 1: the turn's own refusal. A prompt turn that ends because the account is spent (the model
/// answers with the account limit) must record the refusal together with the instant the controller holds, so a
/// client reads `errorCode` and `errorData.resetsAt` off that same episode - and it must survive the follow-up
/// lookup through the advice text.
#[tokio::test]
async fn a_controller_refused_turn_records_the_stated_reset_for_prompt() {
    let (session, provider) =
        spent_account_session(&[], serde_json::json!({"keepRecentTokens":1})).await;
    assert!(
        session
            .retry_fallback
            .lock()
            .await
            .as_mut()
            .expect("controller")
            .is_provider_spent("faux"),
        "the account must be spent for this turn to be refused by the controller"
    );
    // From here the turn is refused without any compaction resolver involvement. The next prompt still ends on
    // the account limit, and the refusal it left is what a binding reads back.
    session.clear_usage_limit_refusal_for_test();
    // spent_account_session consumed its only queued faux response; queue the same account-limit error so this
    // prompt ends on the account limit (otherwise faux returns "No more faux responses queued" and no refusal is
    // recorded).
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message(
            "",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some(SPENT_ACCOUNT_LIMIT.to_owned()),
                ..Default::default()
            },
        )
        .into(),
    ]);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("another try", Default::default()),
    )
    .await
    .expect("bounded account-limited turn")
    .ok();
    let refusal = session
        .last_usage_limit_refusal()
        .expect("the refusal this turn ended on");
    let now = session.fallback_now();
    let resets_at = refusal
        .resets_at
        .expect("the controller's recorded instant must reach the refusal");
    assert!(
        (resets_at as f64 - (now + 5.0 * 3_600_000.0)).abs() < 60_000.0,
        "resets_at {resets_at} should be five hours past {now}"
    );
    let looked_up = session
        .usage_limit_refusal_for(&refusal.message)
        .expect("the advice names the refusal");
    assert_eq!(looked_up.resets_at, Some(resets_at));
    assert_eq!(looked_up.message, refusal.message);
}

/// senpi#7870 HIGH 1: the turn's own refusal. A prompt turn that ends because the account is spent (the model
/// answers with the account limit) must record the refusal together with the instant the controller holds, so a
/// client reads `errorCode` and `errorData.resetsAt` off that same episode - not only when the compaction resolver
/// happened to be the one that refused.
#[tokio::test]
async fn a_turn_refused_by_the_account_limit_records_the_stated_reset() {
    use maho_ai::providers::faux::{
        FauxAssistantMessageOptions, FauxModelDefinition, RegisterFauxProviderOptions,
        faux_assistant_message, faux_provider,
    };
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        models: Some(vec![FauxModelDefinition {
            id: "primary".to_owned(),
            context_window: Some(1_000_000),
            ..Default::default()
        }]),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        faux_assistant_message(
            "",
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some(SPENT_ACCOUNT_LIMIT.to_owned()),
                ..Default::default()
            },
        )
        .into(),
    ]);
    let session = test_session_with_stream_function(false);
    route_agent_stream_to_model_runtime(&session);
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("auth");
    session
        .agent
        .set_model(provider.get_model(Some("primary")).expect("model"));
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "retry".to_owned(),
            serde_json::json!({"enabled":false}),
        )]))
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("hit the account limit", Default::default()),
    )
    .await
    .expect("bounded account-limited turn")
    .ok();
    let refusal = session
        .last_usage_limit_refusal()
        .expect("the turn's own refusal is recorded");
    let now = session.fallback_now();
    let resets_at = refusal
        .resets_at
        .expect("the stated instant reaches the refusal");
    assert!(
        (resets_at as f64 - (now + 5.0 * 3_600_000.0)).abs() < 60_000.0,
        "resets_at {resets_at} should be five hours past {now}"
    );
    // And a client that only has the advice string reads the same refusal.
    let looked_up = session
        .usage_limit_refusal_for(&refusal.message)
        .expect("the advice names the refusal");
    assert_eq!(looked_up.resets_at, Some(resets_at));
}

/// A refused follow-up that names no instant in its text still answers the instant the controller holds: the
/// early-return in `usage_limit_refusal_for` prefers the recording, so the code and the reset travel together.
#[tokio::test]
async fn the_recorded_instant_survives_a_repromoted_advice_text() {
    let (session, _provider) =
        spent_account_session(&[], serde_json::json!({"keepRecentTokens":1})).await;
    let advice = "The faux account usage limit has been reached (resets in 5 hours). Switch to another provider with /model, or configure another provider in retry.fallbackChains.";
    let now = session.fallback_now();
    let recorded = session
        .record_usage_limit_refusal(advice, Some(now + 7_200_000.0))
        .expect("recorded");
    assert_eq!(
        session.usage_limit_refusal_for(advice).expect("recorded"),
        recorded
    );
}

/// A guessed hold states no instant, so the refusal carries none: a client is never told a time the provider
/// did not give (senpi#7870).
#[test]
fn a_guessed_hold_carries_no_reset_instant() {
    let refusal = crate::retry_fallback::usage_limit::account_usage_limit_refusal(
        "faux",
        Some("429 usage limit reached"),
        None,
    );
    assert_eq!(refusal.resets_at, None);
    assert_eq!(
        refusal.message,
        "The faux account usage limit has been reached. Switch to another provider with /model, or configure another provider in retry.fallbackChains."
    );
}

/// A refusal read from the failure string alone carries that string verbatim, so a caller comparing `message` with
/// the error it passed in always sees them equal. Neither a stated nor a guessed advice invents an instant here:
/// with no recorded episode, the shape names the refusal but proves no reset.
#[tokio::test]
async fn a_refusal_read_from_the_string_alone_keeps_the_text_verbatim() {
    let (session, _provider) =
        spent_account_session(&[], serde_json::json!({"keepRecentTokens":1})).await;
    // This case is the string alone: no live episode is on record.
    session.clear_usage_limit_refusal_for_test();
    let stated = "The faux account usage limit has been reached (resets in 5 hours). Switch to another provider with /model, or configure another provider in retry.fallbackChains.";
    let guessed = "The faux account usage limit has been reached. Switch to another provider with /model, or configure another provider in retry.fallbackChains.";
    for error in [stated, guessed] {
        let refusal = session
            .usage_limit_refusal_for(error)
            .expect("the advice shape names the refusal");
        assert_eq!(refusal.message, error);
        assert_eq!(refusal.resets_at, None);
    }
    // Anything that is not the advice shape is not a refusal.
    assert!(
        session
            .usage_limit_refusal_for("Authentication failed for \"faux\".")
            .is_none()
    );
}

/// MEDIUM: an episode's recorded instant must not answer a later episode. "(resets in 5 hours)" is the same text
/// every time, so a hold that already passed is dropped rather than reported as this turn's reset.
#[tokio::test]
async fn an_expired_recording_never_answers_a_later_episode() {
    let (session, _provider) =
        spent_account_session(&[], serde_json::json!({"keepRecentTokens":1})).await;
    let advice = "The faux account usage limit has been reached (resets in 5 hours). Switch to another provider with /model, or configure another provider in retry.fallbackChains.";
    let now = session.fallback_now();
    // An instant already past is the previous episode's, whatever the text says.
    session
        .record_usage_limit_refusal(advice, Some(now - 1_000.0))
        .expect("recorded");
    let refusal = session
        .usage_limit_refusal_for(advice)
        .expect("the advice shape still names the code");
    assert_eq!(refusal.resets_at, None, "a stale instant is never reported");
    assert_eq!(refusal.message, advice);
    // A live instant is this episode's and is reported.
    session
        .record_usage_limit_refusal(advice, Some(now + 3_600_000.0))
        .expect("recorded");
    assert_eq!(
        session
            .usage_limit_refusal_for(advice)
            .expect("the recorded refusal")
            .resets_at,
        Some((now + 3_600_000.0) as i64)
    );
}

/// A served turn is not a refusal: the record must not survive it, so the next failure cannot inherit the code.
#[tokio::test]
async fn a_served_turn_clears_the_recorded_refusal() {
    let (session, _provider) =
        spent_account_session(&[], serde_json::json!({"keepRecentTokens":1})).await;
    let advice = "The faux account usage limit has been reached (resets in 5 hours). Switch to another provider with /model, or configure another provider in retry.fallbackChains.";
    let now = session.fallback_now();
    session
        .record_usage_limit_refusal(advice, Some(now + 3_600_000.0))
        .expect("recorded");
    assert!(session.last_usage_limit_refusal().is_some());
    // A new turn starts a new episode.
    session.clear_usage_limit_refusal_for_test();
    assert!(session.last_usage_limit_refusal().is_none());
    // The code is still recoverable from the text; only the instant is gone.
    assert_eq!(
        session
            .usage_limit_refusal_for(advice)
            .expect("the advice shape")
            .resets_at,
        None
    );
}

/// senpi 3131-spent-account.test.ts "uses the held target for %s compaction without calling the spent
/// provider" (manual and pre-prompt): a spent account whose transcript holds a downswitch summarizes on
/// the held target, and the spent primary is never called.
async fn held_target_compacts_without_calling_the_spent_provider(pre_prompt: bool) {
    use maho_ai::providers::faux::{
        FauxModelDefinition, FauxResponseStep, RegisterFauxProviderOptions, faux_assistant_message,
        faux_provider,
    };
    let (session, primary_provider) =
        spent_account_session(&[], serde_json::json!({"keepRecentTokens":1})).await;
    let target_provider = faux_provider(RegisterFauxProviderOptions {
        provider: Some("usable".to_owned()),
        tokens_per_second: Some(0.0),
        models: Some(vec![FauxModelDefinition {
            id: "target".to_owned(),
            context_window: Some(372_000),
            max_tokens: Some(32_000),
            ..Default::default()
        }]),
        ..Default::default()
    })
    .expect("valid target provider");
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(target_provider.provider.clone());
    runtime
        .register_provider(
            "usable",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-key".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("auth");
    let target = session
        .model_runtime()
        .get_model("usable", "target")
        .expect("missing target fixture");
    let primary = session.model();
    for text in ["large live context ".repeat(30_000), "continue".to_owned()] {
        session.with_session_manager_mut(|manager| {
            manager.append_message(
                serde_json::json!({"role":"user","content":[{"type":"text","text":text}],"timestamp":1}),
            )
        });
        let mut response = faux_assistant_message("earlier response", Default::default());
        response.provider = primary.provider.clone();
        response.model = primary.id.clone();
        response.usage.input = 320_000;
        response.usage.total_tokens = 321_000;
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::to_value(response).expect("assistant"))
        });
    }
    session.rebuild_session_context().expect("context");
    session
        .set_model(target.clone())
        .await
        .expect("held switch");
    assert_eq!(
        session.pending_model_switch().expect("pending").model.id,
        "target"
    );
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let step = || {
        let requests = requests.clone();
        FauxResponseStep::Factory(Arc::new(move |_context, _options, _state, model| {
            lock(&requests).push(format!("{}/{}", model.provider, model.id));
            Box::pin(std::future::ready(faux_assistant_message(
                "a usable model summary",
                Default::default(),
            )))
        }))
    };
    target_provider.set_responses(vec![step(), step(), step()]);
    let reduced = Arc::new(Mutex::new(0usize));
    let observed = reduced.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::ResumeContextReduced { .. }) {
            *lock(&observed) += 1;
        }
    }));
    let primary_calls_before = spent_primary_calls(&primary_provider);

    if pre_prompt {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            session.prompt("continue after switching", Default::default()),
        )
        .await
        .expect("bounded pre-prompt turn")
        .expect("pre-prompt turn");
    } else {
        tokio::time::timeout(std::time::Duration::from_secs(10), session.compact(None))
            .await
            .expect("bounded manual compaction")
            .expect("manual compaction");
    }

    let requests = lock(&requests).clone();
    assert_eq!(requests.first().map(String::as_str), Some("usable/target"));
    assert!(!requests.iter().any(|request| request == "faux/primary"));
    assert_eq!(spent_primary_calls(&primary_provider), primary_calls_before);
    let compaction = session
        .with_session_manager(|manager| manager.entries())
        .into_iter()
        .rev()
        .find(|entry| entry["type"] == "compaction")
        .expect("compaction entry");
    assert!(
        compaction["summary"]
            .as_str()
            .is_some_and(|summary| summary.contains("a usable model summary"))
    );
    assert_eq!(*lock(&reduced), 0);
    if pre_prompt {
        assert_eq!(session.model().provider, "usable");
        assert!(session.pending_model_switch().is_none());
    }
}

#[tokio::test]
async fn held_target_serves_manual_compaction_without_calling_the_spent_provider() {
    held_target_compacts_without_calling_the_spent_provider(false).await;
}

#[tokio::test]
async fn held_target_serves_pre_prompt_compaction_without_calling_the_spent_provider() {
    held_target_compacts_without_calling_the_spent_provider(true).await;
}

/// senpi `_resolveCompactionModel` (healthy session): an empty `compaction.model` is unset (`!override`),
/// so the session model serves and no `compaction_model_fallback` notice is recorded.
#[test]
fn empty_compaction_model_override_is_unset() {
    let session = keyed_test_session();
    session.agent.set_model(test_model());
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"model":""}),
        )]))
    });
    let resolved = session
        .resolve_compaction_model(&session.model())
        .expect("session model");
    assert_eq!(resolved.id, test_model().id);
    assert_eq!(session.state().compaction_model_fallback_notice, None);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"model":"no-slash"}),
        )]))
    });
    session
        .resolve_compaction_model(&session.model())
        .expect("session model");
    assert_eq!(
        session.state().compaction_model_fallback_notice.as_deref(),
        Some("no-slash\u{0}malformed")
    );
}

/// senpi `_resolveCompactionModel` (healthy session): an override on a spent provider keeps the session
/// model.
#[tokio::test]
async fn healthy_session_keeps_its_model_when_the_override_provider_is_spent() {
    let (session, _provider) = spent_account_session(
        &[("other", 128_000)],
        serde_json::json!({"keepRecentTokens":1,"model":"faux/primary"}),
    )
    .await;
    let other = session
        .model_runtime()
        .get_model("other", "other")
        .expect("other");
    session.agent.set_model(other.clone());
    let resolved = session
        .resolve_compaction_model(&other)
        .expect("session model");
    assert_eq!(resolved.provider, "other");
}

#[tokio::test]
async fn cancelled_compaction_hook_makes_no_summary_request() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    let session = test_session_with_stream_function(false);
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("auth");
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"keepRecentTokens":1}),
        )]))
    });
    for (index, text) in ["old task", "recent task"].into_iter().enumerate() {
        session.with_session_manager_mut(|manager| {
            manager
                .append_message(serde_json::json!({"role":"user","content":text,"timestamp":index}))
        });
    }
    session.rebuild_session_context().expect("context");
    let messages = session.messages();
    let entries = session.with_session_manager(|manager| conversation_entries(manager.entries()));
    let (started, entered) = tokio::sync::oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:compaction-abort>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(move |event, _| {
            let started = started.clone();
            Box::pin(async move {
                let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                    panic!("compaction event");
                };
                lock(&started)
                    .take()
                    .expect("single hook")
                    .send(())
                    .expect("observer");
                event.signal.cancelled().await;
                Ok(maho_ext_api::EventResult::None)
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let (result, prompted) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.compact(None), async {
            use std::{future::Future, task::Poll};
            entered.await.expect("hook started");
            let mut prompt = Box::pin(session.prompt(
                "retained after running compaction",
                PromptOptions {
                    source: Some(InputSource::Extension),
                    streaming_behavior: Some(StreamingBehavior::FollowUp),
                    ..Default::default()
                },
            ));
            std::future::poll_fn(|cx| {
                assert!(prompt.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            session.abort_compaction();
            prompt.await
        })
    })
    .await
    .expect("bounded compaction cancellation");
    assert!(result.is_err());
    assert_eq!(
        prompted.expect("retained extension prompt"),
        PromptDisposition::Queued
    );
    assert_eq!(
        session.get_follow_up_messages(),
        ["retained after running compaction"]
    );
    session.clear_queue(false);
    assert!(provider.get_call_log().is_empty());
    assert_eq!(session.messages(), messages);
    assert_eq!(
        session.with_session_manager(|manager| conversation_entries(manager.entries())),
        entries
    );
    assert_eq!(session.compaction_state().status(), "aborted");
    assert!(!session.is_compacting());
}

#[tokio::test]
async fn summary_retry_preserves_affinity_and_isolates_request_identity() {
    use maho_ai::providers::faux::{
        FauxAssistantMessageOptions, FauxResponseStep, RegisterFauxProviderOptions,
        faux_assistant_message, faux_provider,
    };
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    let options_seen = Arc::new(Mutex::new(Vec::new()));
    let make_response = |failure: bool| {
        let options_seen = options_seen.clone();
        FauxResponseStep::Factory(Arc::new(move |_, options, _, _| {
            lock(&options_seen).push(options.expect("summary options").stream.clone());
            Box::pin(async move {
                faux_assistant_message(
                    if failure { "" } else { "summary" },
                    FauxAssistantMessageOptions {
                        stop_reason: failure.then_some(maho_ai::types::StopReason::Error),
                        error_message: failure.then(|| "socket hang up".to_owned()),
                        ..Default::default()
                    },
                )
            })
        }))
    };
    provider.set_responses(vec![make_response(true), make_response(false)]);
    let session = test_session();
    route_agent_stream_to_model_runtime(&session);
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("auth");
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "retry".into(),
            serde_json::json!({"enabled":true,"maxRetries":1,"baseDelayMs":0}),
        )]))
    });
    let model = provider.get_model(Some("faux-1")).expect("model");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.complete_summary_stream(
            &model,
            &maho_ai::types::Context::default(),
            Some(maho_ai::types::StreamOptions {
                session_id: Some("caller-affinity".into()),
                ..Default::default()
            }),
            None,
            None,
        ),
    )
    .await;
    session.dispose().await;
    let response = result.expect("bounded retries").expect("retried summary");
    assert_eq!(
        maho_ai::utils::text::content_text(&response.content, ""),
        "summary"
    );
    let seen = lock(&options_seen);
    assert_eq!(seen.len(), 2);
    assert_ne!(seen[0].session_id.as_deref(), Some("caller-affinity"));
    assert_eq!(seen[0].session_id, seen[1].session_id);
    assert_eq!(
        seen[0].request.affinity_session_id.as_deref(),
        Some("caller-affinity")
    );
    assert_eq!(
        seen[1].request.affinity_session_id.as_deref(),
        Some("caller-affinity")
    );
    assert_eq!(
        seen[0].cache_retention,
        Some(maho_ai::types::CacheRetention::None)
    );
    assert_eq!(
        seen[1].cache_retention,
        Some(maho_ai::types::CacheRetention::None)
    );
}

#[tokio::test]
async fn deterministic_summary_failure_preserves_explicit_retention_without_retry() {
    use maho_ai::providers::faux::{
        FauxAssistantMessageOptions, FauxResponseStep, RegisterFauxProviderOptions,
        faux_assistant_message, faux_provider,
    };
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    provider.set_responses(vec![FauxResponseStep::Factory(Arc::new(
        move |_, options, _, _| {
            lock(&captured).push(options.expect("summary options").stream.clone());
            Box::pin(async {
                faux_assistant_message(
                    "",
                    FauxAssistantMessageOptions {
                        stop_reason: Some(maho_ai::types::StopReason::Error),
                        error_message: Some("invalid request fixture".into()),
                        ..Default::default()
                    },
                )
            })
        },
    ))]);
    let session = test_session();
    route_agent_stream_to_model_runtime(&session);
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("auth");
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "retry".into(),
            serde_json::json!({"enabled":true,"maxRetries":3,"baseDelayMs":0}),
        )]))
    });
    let model = provider.get_model(Some("faux-1")).expect("model");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.complete_summary_stream(
            &model,
            &maho_ai::types::Context::default(),
            Some(maho_ai::types::StreamOptions {
                cache_retention: Some(maho_ai::types::CacheRetention::Short),
                session_id: Some("caller".into()),
                request: maho_ai::types::ProviderRequestOptions {
                    affinity_session_id: Some("explicit-affinity".into()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            None,
            None,
        ),
    )
    .await;
    session.dispose().await;
    let response = result
        .expect("bounded deterministic error")
        .expect("error response returned");
    assert_eq!(response.stop_reason, maho_ai::types::StopReason::Error);
    assert_eq!(
        crate::compaction::compaction::get_summarization_failure(&response, "Branch summarization")
            .as_deref(),
        Some("Branch summarization failed: invalid request fixture")
    );
    let seen = lock(&seen);
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].cache_retention,
        Some(maho_ai::types::CacheRetention::Short)
    );
    assert_eq!(
        seen[0].request.affinity_session_id.as_deref(),
        Some("explicit-affinity")
    );
    assert_ne!(seen[0].session_id.as_deref(), Some("caller"));
}

#[tokio::test]
async fn session_abort_cancels_started_summary_without_late_apply() {
    use maho_ai::providers::faux::{FauxResponseStep, RegisterFauxProviderOptions, faux_provider};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    let (started, entered) = tokio::sync::oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let (cancelled, observed) = tokio::sync::oneshot::channel();
    let cancelled = Arc::new(Mutex::new(Some(cancelled)));
    provider.set_responses(vec![FauxResponseStep::Factory(Arc::new(
        move |_, options, _, _| {
            let signal = options
                .expect("summary options")
                .stream
                .request
                .signal
                .clone()
                .expect("request signal");
            let started = started.clone();
            let cancelled = cancelled.clone();
            Box::pin(async move {
                lock(&started)
                    .take()
                    .expect("single summary request")
                    .send(())
                    .expect("request observer");
                signal.cancelled().await;
                lock(&cancelled)
                    .take()
                    .expect("single cancellation")
                    .send(())
                    .expect("cancellation observer");
                maho_ai::providers::faux::faux_assistant_message("late summary", Default::default())
            })
        },
    ))]);
    let session = test_session_with_stream_function(false);
    route_agent_stream_to_model_runtime(&session);
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("auth");
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"keepRecentTokens":1}),
        )]))
    });
    for (index, text) in ["old task", "recent task"].into_iter().enumerate() {
        session.with_session_manager_mut(|manager| {
            manager
                .append_message(serde_json::json!({"role":"user","content":text,"timestamp":index}))
        });
    }
    session.rebuild_session_context().expect("context");
    let messages = session.messages();
    let entries = session.with_session_manager(|manager| conversation_entries(manager.entries()));
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (result, ()) = tokio::join!(session.compact(None), async {
            entered.await.expect("actual summary started");
            session.abort().await;
            observed.await.expect("request cancelled");
        });
        result
    })
    .await;
    let after_messages = session.messages();
    let after_entries =
        session.with_session_manager(|manager| conversation_entries(manager.entries()));
    let status = session.compaction_state().status().to_owned();
    let compacting = session.is_compacting();
    let calls = provider.get_call_log().len();
    let cleanup = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        if result.is_err() {
            session.abort().await;
        }
        session.dispose().await;
    })
    .await;
    cleanup.expect("bounded session cleanup");
    assert!(result.expect("bounded request cancellation").is_err());
    assert_eq!(calls, 1);
    assert_eq!(after_messages, messages);
    assert_eq!(after_entries, entries);
    assert_eq!(status, "aborted");
    assert!(!compacting);
}

#[tokio::test]
async fn disposal_cancels_title_and_prevents_late_background_launch() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider};
    let (started, entered) = tokio::sync::oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let (release, released) = tokio::sync::watch::channel(false);
    let provider = faux_provider(RegisterFauxProviderOptions {
        scheduler_hook: Some(Arc::new(move || {
            let started = started.clone();
            let mut released = released.clone();
            Box::pin(async move {
                if let Some(started) = lock(&started).take() {
                    started.send(()).expect("observer");
                }
                released
                    .wait_for(|released| *released)
                    .await
                    .expect("release");
            })
        })),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message(
            "<title>Stale Title</title>",
            Default::default(),
        )
        .into(),
    ]);
    let session = test_session_with_stream_function(false);
    session.agent.set_timeout_ms(Some(12_345));
    session.agent.set_max_retry_delay_ms(Some(678));
    session
        .agent
        .set_transport(Some(maho_ai::types::Transport::Sse));
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("auth");
    // The title runs through `agent.streamFunction` now, so the stub has to reach the runtime.
    route_agent_stream_to_model_runtime(&session);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            session.generate_session_title_if_needed("Implement a native session"),
            async {
                entered.await.expect("title request started");
                assert!(session.state().session_title_abort_controller.is_some());
                session.dispose().await;
                release.send_replace(true);
            }
        );
    })
    .await
    .expect("bounded title cancellation");
    assert!(session.session_name().is_none());
    let calls = provider.get_call_log();
    let options = calls[0].options.as_ref().expect("title options");
    assert_eq!(options.request.timeout_ms, Some(12_345));
    assert_eq!(options.request.max_retry_delay_ms, Some(678));
    assert_eq!(options.transport, Some(maho_ai::types::Transport::Sse));
    assert!(
        provider.get_call_log()[0]
            .options
            .as_ref()
            .expect("options")
            .request
            .signal
            .as_ref()
            .expect("signal")
            .aborted()
    );
    session
        .generate_session_title_if_needed("Implement another feature")
        .await;
    assert_eq!(provider.get_call_log().len(), 1);
    assert!(session.state().session_title_abort_controller.is_none());
}

#[tokio::test]
async fn title_generation_retries_one_transient_error() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message(
            "",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some("503 Service Unavailable".to_owned()),
                ..Default::default()
            },
        )
        .into(),
        maho_ai::providers::faux::faux_assistant_message(
            "<title>Native Session Recovery</title>",
            Default::default(),
        )
        .into(),
    ]);
    let session = test_session_with_stream_function(false);
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("auth");
    route_agent_stream_to_model_runtime(&session);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "retry".to_owned(),
            serde_json::json!({"enabled":true,"maxRetries":5,"baseDelayMs":0}),
        )]))
    });
    session
        .generate_session_title_if_needed("Recover native session calls")
        .await;
    assert_eq!(
        session.session_name().as_deref(),
        Some("Native Session Recovery")
    );
    assert_eq!(provider.get_call_log().len(), 2);
    assert!(session.state().session_title_abort_controller.is_none());
}

#[tokio::test]
async fn auto_title_emits_session_info_changed_before_agent_settled_and_skips_aborted_run() {
    let session = retry_session(
        vec![
            maho_ai::providers::faux::faux_assistant_message("turn complete", Default::default()),
            maho_ai::providers::faux::faux_assistant_message(
                "<title>QA session</title>",
                Default::default(),
            ),
        ],
        0,
    );
    session.state().auto_title_sessions = true;
    let order = Arc::new(Mutex::new(Vec::<String>::new()));
    let order_sink = order.clone();
    let (idle_tx, mut idle_rx) = tokio::sync::watch::channel(false);
    let _sub = session.subscribe(Arc::new(move |event| {
        let label = match event {
            AgentSessionEvent::SessionInfoChanged { .. } => Some("session_info_changed"),
            AgentSessionEvent::AgentSettled => Some("agent_settled"),
            AgentSessionEvent::AgentIdle => Some("agent_idle"),
            _ => None,
        };
        if let Some(label) = label {
            lock(&order_sink).push(label.to_owned());
            if label == "agent_idle" {
                let _ = idle_tx.send(true);
            }
        }
    }));
    session
        .prompt("write a file", Default::default())
        .await
        .expect("prompt");
    idle_rx.wait_for(|done| *done).await.expect("agent_idle");
    assert_eq!(session.session_name().as_deref(), Some("QA session"));
    assert_eq!(
        *lock(&order),
        vec!["session_info_changed", "agent_settled", "agent_idle"]
    );
}

#[tokio::test]
async fn scheduled_continuation_does_not_clear_a_later_user_abort() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "unexpected",
            Default::default(),
        )],
        0,
    );
    session.agent.follow_up(
        session_message_from_value(
            serde_json::json!({"role":"user","content":"queued","timestamp":0}),
        )
        .expect("queued message"),
    );
    let generation = session.user_abort_generation.load(Ordering::SeqCst);
    let admission = session.prompt_admission.lock().await;
    let continuation = session.continue_session_internal(Some(generation));
    tokio::pin!(continuation);
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(continuation.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    session.abort().await;
    drop(admission);
    continuation.await.expect("suppressed continuation");
    assert!(session.state().user_aborted);
    assert!(session.agent.has_queued_messages());
    assert!(session.messages().is_empty());
    assert!(!session.work_barrier.has_active_work());
}

#[tokio::test]
async fn custom_turn_before_agent_start_preserves_validated_delivery_source() {
    let delivery = serde_json::json!({"delivery_id":"delivery-1","source":"session_control","deliverAs":"steer"});
    for (role, custom_type, details, expected) in [
        ("custom", "notice", None, "extension"),
        ("custom", "notice", Some(delivery.clone()), "extension"),
        (
            "custom",
            "session_control_delivery",
            Some(delivery.clone()),
            "delivery",
        ),
        (
            "custom",
            "session_control_delivery",
            Some(
                serde_json::json!({"delivery_id":"","source":"session_control","deliverAs":"followUp"}),
            ),
            "delivery",
        ),
        (
            "other",
            "session_control_delivery",
            Some(delivery),
            "extension",
        ),
        ("custom", "session_control_delivery", None, "extension"),
        (
            "custom",
            "session_control_delivery",
            Some(
                serde_json::json!({"delivery_id":1,"source":"session_control","deliverAs":"steer"}),
            ),
            "extension",
        ),
        (
            "custom",
            "session_control_delivery",
            Some(
                serde_json::json!({"delivery_id":"delivery-1","source":"extension","deliverAs":"steer"}),
            ),
            "extension",
        ),
        (
            "custom",
            "session_control_delivery",
            Some(
                serde_json::json!({"delivery_id":"delivery-1","source":"session_control","deliverAs":"nextTurn"}),
            ),
            "extension",
        ),
    ] {
        let session = retry_session(
            vec![maho_ai::providers::faux::faux_assistant_message(
                "done",
                Default::default(),
            )],
            0,
        );
        let observed = Arc::new(Mutex::new(Vec::new()));
        let captured = observed.clone();
        let mut extension = maho_ext_api::LoadedExtension::new(
            "<inline:turn-source>",
            session.cwd().into(),
            Default::default(),
        );
        extension.handlers.insert(
            maho_ext_api::EventKind::BeforeAgentStart,
            vec![Arc::new(move |event, _| {
                let maho_ext_api::ExtensionEvent::BeforeAgentStart(event) = event else {
                    panic!("before agent start");
                };
                lock(&captured).push((event.trigger.clone(), event.preview, event.prompt.clone()));
                Box::pin(async { Ok(maho_ext_api::EventResult::None) })
            })],
        );
        session
            .set_extension_runner(maho_ext_host::ExtensionRunner::new(
                vec![extension],
                Default::default(),
                Default::default(),
                test_extension_context(&session),
            ))
            .await;
        let message = maho_agent::harness::messages::CustomMessage {
            role: role.into(),
            custom_type: custom_type.into(),
            content: maho_agent::harness::messages::CustomMessageContent::Text("same text".into()),
            display: true,
            details,
            timestamp: 0,
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.trigger_custom_message_turn(
                message,
                None,
                session.user_abort_generation.load(Ordering::SeqCst),
            ),
        )
        .await
        .expect("bounded custom turn")
        .expect("custom turn");
        assert_eq!(
            *lock(&observed),
            [(expected.to_owned(), false, "same text".to_owned())]
        );
        session.dispose().await;
    }
}

#[tokio::test]
async fn user_prompt_before_agent_start_reports_non_preview_prompt_source() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "done",
            Default::default(),
        )],
        0,
    );
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:prompt-source>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![Arc::new(move |event, _| {
            let maho_ext_api::ExtensionEvent::BeforeAgentStart(event) = event else {
                panic!("before agent start");
            };
            lock(&captured).push((event.trigger.clone(), event.preview));
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("same text", PromptOptions::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("prompt");
    assert_eq!(*lock(&observed), [("prompt".to_owned(), false)]);
    session.dispose().await;
}

#[tokio::test]
async fn idle_custom_trigger_respects_abort_before_scheduled_admission() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "unexpected",
            Default::default(),
        )],
        0,
    );
    let admission = session.prompt_admission.lock().await;
    maho_ext_api::ExtensionActions::send_message(
        &SessionExtensionActions(Arc::downgrade(&session.inner)),
        maho_ext_api::CustomMessage {
            custom_type: "notice".to_owned(),
            content: vec![maho_tools::definition::ToolContent::text("saved notice")],
            display: true,
            details: None,
        },
        maho_ext_api::SendMessageOptions {
            trigger_turn: true,
            deliver_as: None,
        },
    )
    .expect("custom trigger");
    session.abort().await;
    drop(admission);
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("settled scheduled work");
    assert!(session.state().user_aborted);
    assert!(session.messages().is_empty());
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .is_empty()
    );
    assert!(!session.agent.has_queued_messages());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_custom_trigger_from_a_short_lived_runtime_still_runs_the_turn() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "woken",
            Default::default(),
        )],
        0,
    );
    let (finished, received) = tokio::sync::oneshot::channel();
    let finished = Arc::new(Mutex::new(Some(finished)));
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::AgentIdle)
            && let Some(finished) = lock(&finished).take()
        {
            finished.send(()).expect("observer");
        }
    }));
    // A completion notifier drains on a foreign thread through a throwaway runtime that is
    // dropped as soon as the synchronous send returns Ok.
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("throwaway runtime");
        runtime.block_on(async {
            maho_ext_api::ExtensionActions::send_message(
                &actions,
                maho_ext_api::CustomMessage {
                    custom_type: "wake".to_owned(),
                    content: vec![maho_tools::definition::ToolContent::text("task done")],
                    display: false,
                    details: None,
                },
                maho_ext_api::SendMessageOptions {
                    trigger_turn: true,
                    deliver_as: Some(maho_ext_api::DeliverAs::Steer),
                },
            )
            .expect("accepted wake");
        });
    })
    .join()
    .expect("sender thread");
    tokio::time::timeout(std::time::Duration::from_secs(5), received)
        .await
        .expect("accepted wake must run its turn after the sender runtime is gone")
        .expect("settled");
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["customType"] == "wake")
            .count(),
        1
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry["message"]["role"] == "assistant")
    );
    session.dispose().await;
}

#[tokio::test]
async fn custom_trigger_delivery_receipt_settles_only_after_transcript_append_or_loss() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "woken",
            Default::default(),
        )],
        0,
    );
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));

    // 1. An idle wake canceled before admission must resolve its receipt as Failed (never Delivered).
    let admission = session.prompt_admission.lock().await;
    let aborted_receipt = maho_ext_api::ExtensionActions::send_message_with_receipt(
        &actions,
        maho_ext_api::CustomMessage {
            custom_type: "omo-senpi:wake".to_owned(),
            content: vec![maho_tools::definition::ToolContent::text("aborted wake")],
            display: false,
            details: None,
        },
        maho_ext_api::SendMessageOptions {
            trigger_turn: true,
            deliver_as: Some(maho_ext_api::DeliverAs::Steer),
        },
    )
    .expect("wake accepted");
    assert!(
        aborted_receipt.outcome().is_none(),
        "acceptance is not delivery: receipt must stay pending before append"
    );
    let (abort_tx, abort_rx) = tokio::sync::oneshot::channel();
    aborted_receipt.on_settled(move |outcome| {
        let _ = abort_tx.send(outcome);
    });
    session.abort().await;
    drop(admission);
    let abort_outcome = tokio::time::timeout(std::time::Duration::from_secs(5), abort_rx)
        .await
        .expect("aborted wake receipt must settle")
        .expect("abort outcome");
    assert!(abort_outcome.is_err());

    // 2. A wake deferred into an open settled window that is then canceled must resolve Failed.
    lock(&session.settled_delivery).begin(session.user_abort_generation.load(Ordering::SeqCst));
    let deferred_receipt = maho_ext_api::ExtensionActions::send_message_with_receipt(
        &actions,
        maho_ext_api::CustomMessage {
            custom_type: "omo-senpi:wake".to_owned(),
            content: vec![maho_tools::definition::ToolContent::text(
                "dropped settled wake",
            )],
            display: false,
            details: None,
        },
        maho_ext_api::SendMessageOptions {
            trigger_turn: true,
            deliver_as: Some(maho_ext_api::DeliverAs::Steer),
        },
    )
    .expect("deferred wake accepted");
    assert!(deferred_receipt.outcome().is_none());
    lock(&session.settled_delivery).cancel();
    assert!(matches!(deferred_receipt.outcome(), Some(Err(_))));

    // 3. A wake steered into a queue that is cleared before a run consumes it must resolve Failed.
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:abort-during-admission>",
        session.cwd().into(),
        Default::default(),
    );
    let abort_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let abort_flag = Arc::clone(&abort_once);
    let abort_session = session.clone();
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![Arc::new(move |_, _| {
            if abort_flag.swap(false, Ordering::SeqCst) {
                abort_session
                    .user_abort_generation
                    .fetch_add(1, Ordering::SeqCst);
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let queued_receipt = maho_ext_api::ExtensionActions::send_message_with_receipt(
        &actions,
        maho_ext_api::CustomMessage {
            custom_type: "omo-senpi:wake".to_owned(),
            content: vec![maho_tools::definition::ToolContent::text(
                "steered for later",
            )],
            display: false,
            details: None,
        },
        maho_ext_api::SendMessageOptions {
            trigger_turn: true,
            deliver_as: Some(maho_ext_api::DeliverAs::Steer),
        },
    )
    .expect("wake accepted");
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("rejected admission turn settles");
    assert!(session.agent.has_queued_messages());
    assert!(
        queued_receipt.outcome().is_none(),
        "wake sitting in steering queue is not yet in transcript"
    );
    session.clear_queue(false);
    assert!(matches!(queued_receipt.outcome(), Some(Err(_))));

    // 4. A normal idle wake resolves Delivered only once the entry is in the session transcript.
    let (delivered_tx, delivered_rx) = tokio::sync::oneshot::channel();
    let delivered_receipt = maho_ext_api::ExtensionActions::send_message_with_receipt(
        &actions,
        maho_ext_api::CustomMessage {
            custom_type: "omo-senpi:wake".to_owned(),
            content: vec![maho_tools::definition::ToolContent::text("delivered wake")],
            display: false,
            details: None,
        },
        maho_ext_api::SendMessageOptions {
            trigger_turn: true,
            deliver_as: Some(maho_ext_api::DeliverAs::Steer),
        },
    )
    .expect("wake accepted");
    delivered_receipt.on_settled(move |outcome| {
        let _ = delivered_tx.send(outcome);
    });
    let delivered_outcome = tokio::time::timeout(std::time::Duration::from_secs(5), delivered_rx)
        .await
        .expect("delivered wake receipt settles")
        .expect("delivered outcome");
    assert_eq!(delivered_outcome, Ok(()));
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["customType"] == "omo-senpi:wake")
            .count(),
        1
    );
    session.dispose().await;
}

#[tokio::test]
async fn dropped_pending_compaction_releases_its_admission_owner() {
    let session = test_session();
    let admission = session.prompt_admission.lock().await;
    {
        let compact = session.compact(None);
        tokio::pin!(compact);
        std::future::poll_fn(|context| {
            assert!(std::future::Future::poll(compact.as_mut(), context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(session.is_compacting());
    }
    assert!(!session.is_compacting());
    assert!(!session.work_barrier.has_active_work());
    drop(admission);
}

#[tokio::test]
async fn pending_manual_compaction_is_visible_and_abortable_before_admission() {
    let session = test_session();
    let admission = session.prompt_admission.lock().await;
    let compact = session.compact(None);
    tokio::pin!(compact);
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(compact.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert!(session.is_compacting());
    session.abort_compaction();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), compact)
            .await
            .expect("cancellation without lock release")
            .expect_err("cancelled admission"),
        "Compaction cancelled"
    );
    drop(admission);
    assert!(!session.is_compacting());
    assert_eq!(session.compaction_state().generation(), 0);
    assert!(!session.work_barrier.has_active_work());
}

#[tokio::test]
async fn precomputed_compaction_reuses_feedback_id_and_reports_rejection() {
    use maho_ext_api::ExtensionContextActions;
    for reject in [false, true] {
        let session = test_session();
        session.agent.set_model(test_model());
        let retained = session.with_session_manager_mut(|manager| {
            manager
                .append_message(serde_json::json!({"role":"user","content":"recent","timestamp":0}))
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = events.clone();
        let _subscription = session.subscribe(Arc::new(move |event| {
            if matches!(
                event,
                AgentSessionEvent::CompactionStart { .. } | AgentSessionEvent::CompactionEnd { .. }
            ) {
                lock(&captured).push(event.clone());
            }
        }));
        let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
        let signal = actions
            .begin_compaction(maho_ext_api::BeginCompactionOptions {
                reason: maho_ext_api::CompactionReason::Extension,
            })
            .expect("feedback");
        let applied = actions
            .apply_compaction(
                maho_ext_api::CompactionResult {
                    summary: if reject {
                        "x".repeat(600_000)
                    } else {
                        "digest".to_owned()
                    },
                    first_kept_entry_id: retained["id"].as_str().expect("retained").to_owned(),
                    tokens_before: 100,
                    details: None,
                },
                maho_ext_api::ApplyCompactionOptions {
                    reason: maho_ext_api::CompactionReason::Extension,
                    expected_revision: Some(session.message_revision()),
                    expected_warm_anchor: None,
                    signal: Some(signal),
                },
            )
            .await
            .expect("application result");
        assert_eq!(
            applied,
            if reject {
                maho_ext_api::ApplyCompactionResult::Rejected
            } else {
                maho_ext_api::ApplyCompactionResult::Applied
            }
        );
        assert!(!session.is_compacting());
        assert_eq!(session.compaction_state().generation(), 1);
        assert_eq!(
            session.compaction_state().status(),
            if reject { "failed" } else { "completed" }
        );
        let events = lock(&events);
        assert_eq!(events.len(), 2);
        let AgentSessionEvent::CompactionStart { request_id, .. } = &events[0] else {
            panic!("start");
        };
        assert!(
            matches!(&events[1], AgentSessionEvent::CompactionEnd { request_id: end, accepted: Some(accepted), error_message, .. }
            if end == request_id && *accepted != reject && error_message.is_some() == reject)
        );
        assert_eq!(
            session
                .with_session_manager(|manager| conversation_entries(manager.entries()))
                .len(),
            if reject { 1 } else { 2 }
        );
    }
}

#[tokio::test]
async fn precomputed_extension_compaction_preserves_provenance_and_rejects_stale_revision() {
    use maho_ext_api::ExtensionContextActions;
    let session = test_session();
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(
            event,
            AgentSessionEvent::CompactionStart { .. } | AgentSessionEvent::CompactionEnd { .. }
        ) {
            lock(&captured).push(event.clone());
        }
    }));
    session.agent.set_model(test_model());
    let retained = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"recent","timestamp":0}))
    });
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let result = maho_ext_api::CompactionResult {
        summary: "digest".to_owned(),
        first_kept_entry_id: retained["id"].as_str().expect("retained").to_owned(),
        tokens_before: 100,
        details: None,
    };
    let options = |revision| maho_ext_api::ApplyCompactionOptions {
        reason: maho_ext_api::CompactionReason::Extension,
        expected_revision: Some(revision),
        expected_warm_anchor: None,
        signal: None,
    };
    assert_eq!(
        actions
            .apply_compaction(result.clone(), options(session.message_revision() + 1))
            .await
            .expect("stale"),
        maho_ext_api::ApplyCompactionResult::Stale
    );
    assert_eq!(
        session
            .with_session_manager(|manager| manager.entries())
            .len(),
        1
    );
    assert!(lock(&events).is_empty());
    assert_eq!(
        actions
            .apply_compaction(result, options(session.message_revision()))
            .await
            .expect("applied"),
        maho_ext_api::ApplyCompactionResult::Applied
    );
    assert_eq!(
        session.with_session_manager(|manager| {
            manager.entries().last().expect("compaction")["fromHook"].clone()
        }),
        true
    );
    assert_eq!(session.compaction_state().status(), "completed");
    let events = lock(&events);
    let AgentSessionEvent::CompactionStart { request_id, .. } = &events[0] else {
        panic!("start");
    };
    assert!(
        matches!(&events[1], AgentSessionEvent::CompactionEnd { request_id: completed, accepted: Some(true), .. } if completed == request_id)
    );
    assert_eq!(events.len(), 2);
}

#[tokio::test]
async fn extension_applied_compaction_dispatches_session_compact() {
    let session = test_session();
    session.agent.set_model(test_model());
    let retained = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"recent","timestamp":0}))
    });
    let seen = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:apply-compact>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionCompact,
        vec![Arc::new(move |event, _| {
            if let maho_ext_api::ExtensionEvent::SessionCompact(
                maho_ext_api::SessionCompactEvent::Accepted { from_extension, .. },
            ) = event
            {
                lock(&captured).push(*from_extension);
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let result = maho_ext_api::CompactionResult {
        summary: "digest".to_owned(),
        first_kept_entry_id: retained["id"].as_str().expect("retained").to_owned(),
        tokens_before: 100,
        details: None,
    };
    assert_eq!(
        maho_ext_api::ExtensionContextActions::apply_compaction(
            &actions,
            result,
            maho_ext_api::ApplyCompactionOptions {
                reason: maho_ext_api::CompactionReason::Extension,
                expected_revision: Some(session.message_revision()),
                expected_warm_anchor: None,
                signal: None,
            },
        )
        .await
        .expect("applied"),
        maho_ext_api::ApplyCompactionResult::Applied
    );
    assert_eq!(*lock(&seen), [true]);
}

#[tokio::test]
async fn superseded_pending_compaction_cannot_release_the_new_admission() {
    let session = test_session();
    let admission = session.prompt_admission.lock().await;
    let first = session.compact(None);
    tokio::pin!(first);
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(first.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let second = session.compact(None);
    tokio::pin!(second);
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(second.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), first)
            .await
            .expect("superseded claimant")
            .expect_err("superseded"),
        "Compaction cancelled"
    );
    assert!(session.is_compacting());
    assert!(session.work_barrier.has_active_work());
    session.abort_compaction();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), second)
            .await
            .expect("current claimant")
            .expect_err("aborted"),
        "Compaction cancelled"
    );
    drop(admission);
    assert!(!session.is_compacting());
    assert!(!session.work_barrier.has_active_work());
}

#[tokio::test]
async fn before_switch_handler_can_read_inventory_and_cancel_replacement() {
    let session = test_session();
    let captured = Arc::downgrade(&session.inner);
    let observed = Arc::new(AtomicU64::new(0));
    let calls = observed.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:before-switch-inventory>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeSwitch,
        vec![Arc::new(move |_, _| {
            let session = AgentSession {
                inner: captured.upgrade().expect("live session"),
            };
            let calls = calls.clone();
            Box::pin(async move {
                assert!(
                    session
                        .has_extension_handlers(maho_ext_api::EventKind::SessionBeforeSwitch)
                        .await
                );
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        cancel: Some(true),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let original_id = session.session_id();
    let result =
        tokio::time::timeout(std::time::Duration::from_secs(1), session.new_session(None)).await;
    let current_id = session.session_id();
    session.dispose().await;
    assert!(
        !result
            .expect("bounded reentrant before-switch handler")
            .expect("replacement disposition")
    );
    assert_eq!(current_id, original_id);
    assert_eq!(observed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shutdown_handler_can_read_live_extension_inventory_without_reentrant_lock() {
    let session = test_session();
    let captured = Arc::downgrade(&session.inner);
    let observed = Arc::new(AtomicU64::new(0));
    let calls = observed.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:shutdown-inventory>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionShutdown,
        vec![Arc::new(move |_, _| {
            let session = AgentSession {
                inner: captured.upgrade().expect("live session"),
            };
            let calls = calls.clone();
            Box::pin(async move {
                assert!(
                    session
                        .has_extension_handlers(maho_ext_api::EventKind::SessionShutdown)
                        .await
                );
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(maho_ext_api::EventResult::None)
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        session.emit_session_shutdown(maho_ext_api::SessionReason::Resume),
    )
    .await;
    session.dispose().await;
    result.expect("bounded reentrant shutdown handler");
    assert_eq!(observed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn runtime_shutdown_carries_replacement_target_and_live_signal() {
    let session = test_session();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:replacement-shutdown>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionShutdown,
        vec![Arc::new(move |event, _| {
            let maho_ext_api::ExtensionEvent::SessionShutdown(event) = event else {
                panic!("shutdown");
            };
            assert_eq!(event.reason, maho_ext_api::SessionReason::Resume);
            assert!(!event.signal.as_ref().expect("shutdown signal").is_aborted());
            lock(&captured).push(event.target_session_file.clone());
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session
        .runtime_shutdown_to(
            maho_ext_api::SessionReason::Resume,
            Some("target.jsonl".to_owned()),
        )
        .await;
    session
        .emit_session_shutdown(maho_ext_api::SessionReason::Resume)
        .await;
    assert_eq!(*lock(&observed), [Some("target.jsonl".to_owned()), None]);
}

/// senpi#7785 (ledger row 150): a bare `dispose()` delivers `session_shutdown` exactly once to the bound generation,
/// before the runner is invalidated, so a handler that re-locks `extension_runner` through its ctx does not deadlock
/// dispose. A quit that already delivered one is not delivered to again.
#[tokio::test]
async fn dispose_delivers_session_shutdown_once_before_invalidating() {
    let session = test_session();
    let captured = Arc::downgrade(&session.inner);
    let order = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&order);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:dispose-shutdown>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionShutdown,
        vec![Arc::new(move |event, _| {
            let maho_ext_api::ExtensionEvent::SessionShutdown(event) = event else {
                panic!("shutdown");
            };
            let inner = captured.upgrade().expect("live session");
            let session = AgentSession { inner };
            let recorded = Arc::clone(&recorded);
            Box::pin(async move {
                // Re-locking the runner from inside the handler is what a `dispose()` holding the guard would deadlock
                // on; the session-level flag read is the same reentrancy through a different door.
                lock(&recorded).push("started".to_owned());
                let live = session
                    .extension_runner
                    .lock()
                    .await
                    .as_ref()
                    .is_some_and(|runner| runner.runtime.assert_active().is_ok());
                lock(&recorded).push(if live {
                    "live".to_owned()
                } else {
                    "retired".to_owned()
                });
                lock(&recorded).push(format!("{:?}", event.reason));
                Ok(maho_ext_api::EventResult::None)
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let disposed = tokio::time::timeout(std::time::Duration::from_secs(1), session.dispose()).await;
    disposed.expect("a handler that re-locks the runner must not deadlock dispose");
    assert_eq!(
        *lock(&order),
        vec![
            "started".to_owned(),
            "live".to_owned(),
            // The event was delivered before `invalidate`, so the handler still saw the bound runner.
            format!("{:?}", maho_ext_api::SessionReason::Quit),
        ],
        "one delivery, before retirement"
    );
}

#[tokio::test]
async fn dispose_after_a_quit_shutdown_does_not_redeliver() {
    let session = test_session();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:quit-once>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionShutdown,
        vec![Arc::new(move |event, _| {
            let maho_ext_api::ExtensionEvent::SessionShutdown(event) = event else {
                panic!("shutdown");
            };
            lock(&captured).push(event.reason);
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session.emit_session_shutdown_for_quit(false).await;
    session.dispose().await;
    assert_eq!(
        *lock(&observed),
        vec![maho_ext_api::SessionReason::Quit],
        "a quit path already delivered it; dispose must not deliver a second one"
    );
}

#[tokio::test]
async fn a_new_runner_generation_gets_its_own_shutdown_on_dispose() {
    // A replacement binds a new generation to the same session; the old generation already delivered its shutdown, so
    // the flag must not carry over (senpi#7785): dispose still delivers one to the new generation.
    let session = test_session();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let make = |marker: &'static str| {
        let captured = Arc::clone(&observed);
        let mut extension = maho_ext_api::LoadedExtension::new(
            "<inline:generation-shutdown>",
            session.cwd().into(),
            Default::default(),
        );
        extension.handlers.insert(
            maho_ext_api::EventKind::SessionShutdown,
            vec![Arc::new(move |event, _| {
                let maho_ext_api::ExtensionEvent::SessionShutdown(event) = event else {
                    panic!("shutdown");
                };
                lock(&captured).push(format!("{marker}:{:?}", event.reason));
                Box::pin(async { Ok(maho_ext_api::EventResult::None) })
            })],
        );
        maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        )
    };
    session.set_extension_runner(make("first")).await;
    session
        .emit_session_shutdown(maho_ext_api::SessionReason::Reload)
        .await;
    // A reload installs the next generation.
    session.set_extension_runner(make("second")).await;
    session.dispose().await;
    assert_eq!(
        *lock(&observed),
        vec![
            format!("first:{:?}", maho_ext_api::SessionReason::Reload),
            format!("second:{:?}", maho_ext_api::SessionReason::Quit),
        ],
        "the new generation still gets its shutdown"
    );
}

#[tokio::test]
async fn a_restored_session_refuses_a_closed_tickets_resend() {
    // A session whose file holds a closed work-custody record: the lifecycle fold drops the record and keeps only its
    // ticket hash, so the restored registry must answer `closed` to a resend of that ticket (senpi#7621, row 234).
    let dir = tempfile::tempdir().expect("tempdir");
    let mut manager =
        SessionManager::create("/tmp", Some(dir.path().to_str().expect("utf8")), None);
    let session_id = manager.session_id().to_owned();
    manager.append_custom(
        "work-custody",
        Some(json!({
            "sessionId": session_id,
            "id": "custody-1",
            "key": "delivery:peer-1",
            "kind": "background",
            "state": "passive",
            "ticketId": "closed-ticket",
        })),
    );
    let session = test_session_with_manager(manager);
    // The fold itself keeps the ticket after dropping the record: that is what the registry is handed.
    let folded = session.with_session_manager(|manager| {
        let session_id = manager.session_id().to_owned();
        manager
            .reduce_history(&crate::lifecycle_history::LIFECYCLE_HISTORY)
            .closed_tickets(&session_id)
    });
    assert!(
        folded.has("closed-ticket"),
        "the fold keeps the closed ticket after dropping its record"
    );
    let folded_entries = session.with_session_manager(|manager| {
        manager
            .reduce_history(&crate::lifecycle_history::LIFECYCLE_HISTORY)
            .entries()
    });
    // Narrow to custody: a session-lifecycle record may be written at session creation, so only custody entries
    // must be empty after the fold drops the closed record.
    assert!(
        folded_entries
            .iter()
            .filter(|e| e["customType"] == "work-custody")
            .count()
            == 0,
        "the closed custody record left the fold: only its ticket is left"
    );
    assert_eq!(
        session.with_work_obligations(|registry| registry.admission("closed-ticket")),
        crate::work_obligations::TicketAdmission::Closed,
        "the folded closed ticket answers closed after restore"
    );
    let refused = session.send_work_ticket(
        "closed-ticket",
        crate::work_custody_record::CustodyPayload {
            message: json!({"customType":"work","content":"resend","display":false}),
            deliver_as: None,
            item_ids: None,
        },
        false,
    );
    assert!(
        refused.is_err(),
        "a closed ticket's resend is refused after restore"
    );
    session.dispose().await;
}

#[tokio::test]
async fn a_truncated_title_surfaces_once_and_leaves_the_session_unnamed() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider};
    let provider =
        faux_provider(RegisterFauxProviderOptions::default()).expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message(
            "<title>half a tit",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Length),
                ..Default::default()
            },
        )
        .into(),
    ]);
    let session = test_session_with_stream_function(false);
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("auth");
    route_agent_stream_to_model_runtime(&session);
    let errors = Arc::new(Mutex::new(Vec::new()));
    let observed = errors.clone();
    session.state().extension_error_listener =
        Some(Arc::new(move |error| lock(&observed).push(error.clone())));
    session
        .generate_session_title_if_needed("Inspect the workspace")
        .await;
    let errors = lock(&errors);
    // Truncation used to parse as "no title", so it vanished silently. It is a failure now.
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].extension_path, "<runtime>");
    assert_eq!(errors[0].event, "session_title_generation");
    assert!(
        errors[0].error.contains("token limit"),
        "unexpected error: {}",
        errors[0].error
    );
    assert!(session.session_name().is_none());
    assert!(session.state().session_title_abort_controller.is_none());
    // `Length` is not retryable, so the single response is consumed once.
    assert_eq!(provider.get_call_log().len(), 1);
}

#[tokio::test]
async fn title_generation_holds_the_prompt_until_it_settles() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider};
    let provider =
        faux_provider(RegisterFauxProviderOptions::default()).expect("valid faux provider");
    // One response for the turn. The title reply comes from the gated stream function below.
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("done", Default::default()).into(),
    ]);
    let session = test_session_with_stream_function(false);
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("auth");
    session.state().auto_title_sessions = true;

    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let streams = provider.provider.clone();
    let gate = streams.clone();
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            let is_title = context.system_prompt.as_deref()
                == Some(crate::session_title_generator::TITLE_SYSTEM_PROMPT);
            if !is_title {
                return gate.stream_simple(model, context, options.map(|options| options.simple));
            }
            // The title request must be the one this gate holds: no faux response backs it.
            let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
            let output = stream.clone();
            let started_tx = started_tx.clone();
            let mut released = release_rx.clone();
            tokio::spawn(async move {
                if let Some(started) = lock(&started_tx).take() {
                    started.send(()).expect("observer");
                }
                released
                    .wait_for(|released| *released)
                    .await
                    .expect("release");
                // `result()` pends forever on a stream that ends without one, so the terminal event
                // is what settles the title request.
                output.push(maho_ai::types::AssistantMessageEvent::Done {
                    reason: maho_ai::types::DoneReason::Stop,
                    message: maho_ai::providers::faux::faux_assistant_message(
                        "<title>Settled Title</title>",
                        Default::default(),
                    ),
                });
                output.end(None);
            });
            stream
        }));

    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let _subscription =
        session.subscribe(Arc::new(move |event| lock(&observed).push(event.clone())));

    let mut handle = tokio::spawn({
        let session = session.clone();
        async move {
            session
                .prompt("Port the session title generator", PromptOptions::default())
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
        .await
        .expect("title request entered the gate")
        .expect("title request started");
    // The decisive assertion: the prompt owns the title, so it cannot settle while that request is
    // still in flight. Before the fix the title was a detached task and this returned at once.
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), &mut handle)
            .await
            .is_err(),
        "prompt must not settle while the title request is in flight"
    );
    release_tx.send_replace(true);
    tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("prompt settles once the title does")
        .expect("prompt task")
        .expect("prompt result");

    assert_eq!(session.session_name().as_deref(), Some("Settled Title"));
    let events = lock(&events);
    let sequence: Vec<String> = events
        .iter()
        .map(|event| {
            format!("{event:?}")
                .split(['(', '{', ' '])
                .next()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    let index_of =
        |predicate: &dyn Fn(&AgentSessionEvent) -> bool| events.iter().position(predicate);
    let agent_end = index_of(&|event| matches!(event, AgentSessionEvent::AgentEnd { .. }))
        .expect("agent_end emitted");
    let named = index_of(&|event| {
        matches!(event, AgentSessionEvent::SessionInfoChanged { name: Some(name), .. }
            if name == "Settled Title")
    })
    .expect("the title lands in the run's own stream");
    let settled = index_of(&|event| matches!(event, AgentSessionEvent::AgentSettled))
        .expect("agent_settled emitted");
    assert!(
        agent_end < named && named < settled,
        "expected agent_end ({agent_end}) < session_info_changed ({named}) < agent_settled ({settled}); saw {sequence:?}"
    );
}

#[tokio::test]
async fn title_failure_is_reported_as_runtime_extension_error() {
    let session = test_session_with_stream_function(false);
    session.agent.set_model(test_model());
    let errors = Arc::new(Mutex::new(Vec::new()));
    let observed = errors.clone();
    session.state().extension_error_listener =
        Some(Arc::new(move |error| lock(&observed).push(error.clone())));
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let _subscription =
        session.subscribe(Arc::new(move |event| lock(&observed).push(event.clone())));
    // The title runs through `agent.streamFunction` now, so the stub has to reach the runtime.
    route_agent_stream_to_model_runtime(&session);
    session
        .generate_session_title_if_needed("Inspect the workspace")
        .await;
    let errors = lock(&errors);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].extension_path, "<runtime>");
    assert_eq!(errors[0].event, "session_title_generation");
    assert!(!errors[0].error.is_empty());
    assert!(
        !lock(&events)
            .iter()
            .any(|event| matches!(event, AgentSessionEvent::ContinuationError { .. }))
    );
    assert!(session.state().session_title_abort_controller.is_none());
}

#[tokio::test]
async fn runner_errors_reach_the_bound_error_listener_once() {
    let session = test_session();
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            Vec::new(),
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let errors = Arc::new(Mutex::new(Vec::new()));
    let observed = errors.clone();
    session
        .bind_extensions(ExtensionBindings {
            on_error: Some(Arc::new(move |error: &ExtensionError| {
                lock(&observed).push(error.clone())
            })),
            ..Default::default()
        })
        .await;
    let error = ExtensionError {
        extension_path: "ext.rs".to_owned(),
        event: "tool_call".to_owned(),
        error: "boom".to_owned(),
        stack: None,
        user_facing: None,
    };
    if let Some(runner) = session.extension_runner.lock().await.as_mut() {
        runner.emit_error(error.clone());
    }
    assert_eq!(
        lock(&errors)
            .iter()
            .map(|error| error.error.clone())
            .collect::<Vec<_>>(),
        ["boom".to_owned()]
    );
}

#[tokio::test]
async fn extension_compaction_rejection_has_no_execution_failure_event() {
    let session = test_session();
    let terminal = Arc::new(Mutex::new(Vec::new()));
    let observed = terminal.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::CompactionEnd { .. }) {
            lock(&observed).push(event.clone());
        }
    }));
    session.agent.set_model(test_model());
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"keepRecentTokens":1}),
        )]))
    });
    for text in ["old task", "recent task"] {
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({"role":"user","content":text,"timestamp":0}))
        });
    }
    session.rebuild_session_context().expect("context");
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:compaction-rejection>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|_, _| {
            Box::pin(async {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        cancel: Some(true),
                        rejection_cause: Some(
                            maho_ext_api::CompactionRejectionCause::CircuitBreaker,
                        ),
                        reason: Some("cooldown active".to_owned()),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    for kind in [
        maho_ext_api::EventKind::SessionCompact,
        maho_ext_api::EventKind::SessionCompactFailed,
    ] {
        let captured = events.clone();
        extension.handlers.insert(
            kind,
            vec![Arc::new(move |event, _| {
                lock(&captured).push(event.clone());
                Box::pin(async { Ok(maho_ext_api::EventResult::None) })
            })],
        );
    }
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    assert!(session.compact(None).await.is_err());
    assert_eq!(session.compaction_state().status(), "failed");
    assert!(
        matches!(&lock(&terminal)[0], AgentSessionEvent::CompactionEnd {
        aborted: true, error_message: Some(message), accepted: Some(false), ..
    } if message == "Compaction rejected: cooldown active")
    );
    assert!(
        matches!(session.compaction_state(), crate::compaction::lifecycle::CompactionLifecycleState::Failed(_, _, Some(cause), _)
        if cause == "circuit-breaker")
    );
    let events = lock(&events);
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        maho_ext_api::ExtensionEvent::SessionCompact(maho_ext_api::SessionCompactEvent::Rejected {
            rejection_cause: maho_ext_api::CompactionRejectionCause::CircuitBreaker,
            ..
        })
    ));
}

#[tokio::test]
async fn provider_owned_compaction_bypasses_native_final_admission() {
    let session = test_session();
    let mut model = test_model();
    model.context_window = 128;
    session.agent.set_model(model.clone());
    session.with_settings_manager_mut(|manager| manager.apply_overrides(&Map::from_iter([
        ("compaction".to_owned(), serde_json::json!({"keepRecentTokens":1,"reserveTokens":0,"reserveScalingEnabled":false})),
    ])));
    for text in ["old task", "recent task"] {
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({"role":"user","content":text,"timestamp":0}))
        });
    }
    session.rebuild_session_context().expect("context");
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:provider-owner>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|_, _| {
            Box::pin(async {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        cancel: Some(true),
                        rejection_cause: Some(
                            maho_ext_api::CompactionRejectionCause::ExternalOwner,
                        ),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    assert!(session.compact(None).await.is_err());
    assert!(session.is_compaction_delegated());
    let additions = [session_message_from_value(serde_json::json!({
        "role":"custom", "customType":"admission-aside", "content":"large input ".repeat(200), "display":true, "timestamp":0,
    })).expect("custom addition")];
    session
        .enforce_final_provider_admission(&additions)
        .await
        .expect("provider owns oversized admission");
    model.id = "other-model".to_owned();
    session.agent.set_model(model);
    assert!(!session.is_compaction_delegated());
    assert!(
        session
            .enforce_final_provider_admission(&additions)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn late_queued_input_requires_final_admission_without_consuming_queue() {
    let session = test_session();
    let mut model = test_model();
    model.context_window = 128;
    session.agent.set_model(model);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"reserveTokens":0,"reserveScalingEnabled":false}),
        )]))
    });
    let additions = [make_user_message("small prompt", None, None)];
    session
        .enforce_final_provider_admission(&additions)
        .await
        .expect("user-only admission");
    session
        .steer(&"late steering ".repeat(200), None, Default::default())
        .await
        .expect("steer");
    session
        .follow_up("late followup", None, Default::default())
        .await
        .expect("followup");
    assert!(
        session
            .enforce_final_provider_admission(&additions)
            .await
            .is_err()
    );
    assert!(session.messages().is_empty());
    assert!(
        session
            .with_session_manager(|manager| conversation_entries(manager.entries()))
            .is_empty()
    );
    let cleared = session.clear_queue(false);
    assert_eq!(cleared.steering, ["late steering ".repeat(200)]);
    assert_eq!(cleared.follow_up, ["late followup"]);
}

#[tokio::test]
async fn footer_reads_on_a_compacted_session_do_not_materialize_the_history() {
    let session = test_session();
    session.agent.set_model(test_model());
    session.with_session_manager_mut(|manager| {
        let root = manager
            .append_message(serde_json::json!({"role":"user","content":"first","timestamp":0}));
        manager.append_message(
            serde_json::json!({"role":"user","content":"x".repeat(64 * 1024),"timestamp":1}),
        );
        manager.append_compaction(
            "digest",
            root["id"].as_str().expect("root"),
            1000,
            None,
            None,
            None,
        );
        manager.append_message(serde_json::json!({"role":"user","content":"after","timestamp":2}));
    });
    session.with_session_manager(|manager| manager.drop_materialized_cache());

    let stats = session.get_session_stats();

    assert_eq!(stats.user_messages, 3);
    assert!(stats.context_usage.is_some());
    assert!(!session.with_session_manager(|manager| manager.has_materialized_view()));
}

#[tokio::test]
async fn context_usage_ignores_compaction_on_an_abandoned_branch() {
    let session = test_session();
    session.agent.set_model(test_model());
    let mut assistant =
        maho_ai::providers::faux::faux_assistant_message("answer", Default::default());
    assistant.usage.input = 1000;
    let selected = session.with_session_manager_mut(|manager| {
        let root = manager
            .append_message(serde_json::json!({"role":"user","content":"small","timestamp":0}));
        let selected = manager.append_message(serde_json::to_value(&assistant).expect("assistant"));
        manager.append_compaction(
            "abandoned digest",
            root["id"].as_str().expect("root"),
            1000,
            None,
            None,
            None,
        );
        selected
    });
    session
        .with_session_manager_mut(|manager| manager.set_leaf(selected["id"].as_str()))
        .expect("leaf");
    session.rebuild_session_context().expect("selected context");
    assert_eq!(
        session.get_context_usage().expect("usage").tokens,
        Some(1000)
    );
}

#[tokio::test]
async fn continuation_uses_post_compaction_usage_by_persistence_order() {
    for post_boundary in [false, true] {
        let session = test_session();
        let mut model = test_model();
        model.context_window = 128;
        session.agent.set_model(model);
        session.with_settings_manager_mut(|manager| manager.apply_overrides(&Map::from_iter([
            ("compaction".to_owned(), serde_json::json!({"reserveTokens":0,"reserveScalingEnabled":false,"keepRecentTokens":1})),
        ])));
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message("answer", Default::default());
        assistant.usage.input = 1000;
        assistant.timestamp = 0;
        session.with_session_manager_mut(|manager| {
            let kept = manager
                .append_message(serde_json::json!({"role":"user","content":"small","timestamp":0}));
            manager.append_message(serde_json::to_value(&assistant).expect("assistant"));
            manager.append_compaction(
                "digest",
                kept["id"].as_str().expect("kept"),
                1000,
                None,
                None,
                None,
            );
            if post_boundary {
                manager.append_message(serde_json::to_value(&assistant).expect("assistant"));
            }
        });
        session.rebuild_session_context().expect("context");
        let mut extension = maho_ext_api::LoadedExtension::new(
            "<inline:usage-admission>",
            session.cwd().into(),
            Default::default(),
        );
        extension.handlers.insert(
            maho_ext_api::EventKind::SessionBeforeCompact,
            vec![Arc::new(|_, _| {
                Box::pin(async {
                    Ok(maho_ext_api::EventResult::SessionBefore(
                        maho_ext_api::SessionBeforeEventResult {
                            cancel: Some(true),
                            ..Default::default()
                        },
                    ))
                })
            })],
        );
        session
            .set_extension_runner(maho_ext_host::ExtensionRunner::new(
                vec![extension],
                Default::default(),
                Default::default(),
                test_extension_context(&session),
            ))
            .await;
        clear_request_prefix(&session);
        assert_eq!(
            session
                .revalidate_scheduled_continuation_admission()
                .await
                .is_err(),
            post_boundary
        );
    }
}

#[tokio::test]
async fn recompact_continuation_excludes_failed_assistant_from_provider_context() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "resumed",
            Default::default(),
        )],
        0,
    );
    let mut model = session.model();
    model.context_window = 128_000;
    session.agent.set_model(model);
    session.with_settings_manager_mut(|manager| manager.apply_overrides(&Map::from_iter([
        ("compaction".to_owned(), serde_json::json!({"reserveTokens":0,"reserveScalingEnabled":false,"keepRecentTokens":1})),
    ])));
    for text in ["old task".repeat(18_000), "recent task".repeat(18_000)] {
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({"role":"user","content":text,"timestamp":0}))
        });
    }
    let mut failed =
        maho_ai::providers::faux::faux_assistant_message("failed tail", Default::default());
    failed.stop_reason = StopReason::Error;
    failed.error_message = Some("failed request".to_owned());
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::to_value(failed).expect("failed assistant"))
    });
    session.rebuild_session_context().expect("context");
    session.agent.follow_up(
        session_message_from_value(
            serde_json::json!({"role":"user","content":"queued","timestamp":0}),
        )
        .expect("queued"),
    );
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:retire-failed-tail>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(maho_ext_api::CompactionResult {
                            summary: "digest".to_owned(),
                            first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                            tokens_before: event.preparation.tokens_before,
                            details: None,
                        }),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session
        .continue_session()
        .await
        .expect("recompacted continuation");
    assert_eq!(
        session
            .messages()
            .iter()
            .filter(|message| message.role() == "assistant")
            .count(),
        1
    );
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .iter()
            .any(|entry| entry["message"]["errorMessage"] == "failed request")
    );
}

#[tokio::test]
async fn continuation_admission_only_hard_failure_blocks() {
    for (hard_limit, reject, cooldown) in [
        (false, false, false),
        (false, true, false),
        (true, true, false),
        (true, true, true),
    ] {
        let session = test_session();
        let mut model = test_model();
        model.context_window = 128;
        session.agent.set_model(model);
        session.with_settings_manager_mut(|manager| manager.apply_overrides(&Map::from_iter([
            ("compaction".to_owned(), serde_json::json!({"reserveTokens":0,"reserveScalingEnabled":false,"keepRecentTokens":1})),
        ])));
        for text in ["old task", "recent task"] {
            let text = text.repeat(if hard_limit { 800 } else { 13 });
            session.with_session_manager_mut(|manager| {
                manager
                    .append_message(serde_json::json!({"role":"user","content":text,"timestamp":0}))
            });
        }
        session.rebuild_session_context().expect("context");
        let mut extension = maho_ext_api::LoadedExtension::new(
            "<inline:continuation-admission>",
            session.cwd().into(),
            Default::default(),
        );
        extension.handlers.insert(
            maho_ext_api::EventKind::SessionBeforeCompact,
            vec![Arc::new(move |event, _| {
                let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                    panic!("preparation");
                };
                assert_eq!(event.reason, maho_ext_api::CompactionReason::PrePrompt);
                let result = maho_ext_api::CompactionResult {
                    summary: "digest".to_owned(),
                    first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                    tokens_before: event.preparation.tokens_before,
                    details: None,
                };
                Box::pin(async move {
                    Ok(maho_ext_api::EventResult::SessionBefore(
                        maho_ext_api::SessionBeforeEventResult {
                            cancel: reject.then_some(true),
                            rejection_cause: cooldown
                                .then_some(maho_ext_api::CompactionRejectionCause::CircuitBreaker),
                            compaction: (!reject).then_some(result),
                            ..Default::default()
                        },
                    ))
                })
            })],
        );
        session
            .set_extension_runner(maho_ext_host::ExtensionRunner::new(
                vec![extension],
                Default::default(),
                Default::default(),
                test_extension_context(&session),
            ))
            .await;
        clear_request_prefix(&session);
        let result = session.revalidate_scheduled_continuation_admission().await;
        assert_eq!(result.is_err(), hard_limit && reject && !cooldown);
        assert_eq!(session.compaction_state().generation(), 1);
    }
}

#[tokio::test]
async fn non_triggering_custom_message_waits_for_streaming_turn_end() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "finished",
            Default::default(),
        )],
        0,
    );
    let captured = session.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:quiet-custom>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::MessageStart,
        vec![Arc::new(move |event, _| {
            if let maho_ext_api::ExtensionEvent::MessageStart { message } = event
                && message.role() == "user"
            {
                assert!(captured.is_streaming());
                maho_ext_api::ExtensionActions::send_message(
                    &SessionExtensionActions(Arc::downgrade(&captured.inner)),
                    maho_ext_api::CustomMessage {
                        custom_type: "quiet-notice".to_owned(),
                        content: vec![maho_tools::definition::ToolContent::text("notice")],
                        display: true,
                        details: None,
                    },
                    maho_ext_api::SendMessageOptions {
                        trigger_turn: false,
                        deliver_as: None,
                    },
                )
                .expect("non-triggering message");
                assert!(!captured.agent.has_queued_messages());
                assert!(
                    !captured
                        .messages()
                        .iter()
                        .any(|message| message.role() == "custom")
                );
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("work", Default::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("prompt");
    assert_eq!(
        session
            .messages()
            .iter()
            .filter(|message| message.role() == "assistant")
            .count(),
        1
    );
    assert_eq!(session.messages().last().expect("notice").role(), "custom");
    assert_eq!(
        session
            .with_session_manager(|manager| manager.entries())
            .iter()
            .filter(|entry| entry["customType"] == "quiet-notice")
            .count(),
        1
    );
    assert!(session.state().pending_custom_messages.is_empty());
}

#[tokio::test]
async fn compaction_preserves_only_its_matching_hook_diagnostic() {
    for (matching_request, replace_prefix) in [(true, false), (false, false), (true, true)] {
        let session = test_session();
        session.agent.set_model(test_model());
        session.with_settings_manager_mut(|manager| {
            manager.apply_overrides(&Map::from_iter([(
                "compaction".to_owned(),
                serde_json::json!({"keepRecentTokens":1}),
            )]))
        });
        for text in ["old task", "recent task"] {
            session.with_session_manager_mut(|manager| {
                manager
                    .append_message(serde_json::json!({"role":"user","content":text,"timestamp":0}))
            });
        }
        session.rebuild_session_context().expect("context");
        let captured = session.clone();
        let mut extension = maho_ext_api::LoadedExtension::new(
            "<inline:compaction-diagnostic>",
            session.cwd().into(),
            Default::default(),
        );
        extension.handlers.insert(
            maho_ext_api::EventKind::SessionBeforeCompact,
            vec![Arc::new(move |event, _| {
                let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                    panic!("preparation");
                };
                maho_ext_api::ExtensionActions::send_message(
                    &SessionExtensionActions(Arc::downgrade(&captured.inner)),
                    maho_ext_api::CustomMessage {
                        custom_type: "senpi.hook".to_owned(),
                        content: vec![maho_tools::definition::ToolContent::text("diagnostic")],
                        display: true,
                        details: Some(
                            serde_json::json!({"event":"PreCompact", "compactionRequestId":
                    if matching_request { event.request_id.as_str() } else { "stale-request" }}),
                        ),
                    },
                    maho_ext_api::SendMessageOptions {
                        trigger_turn: false,
                        deliver_as: None,
                    },
                )
                .expect("diagnostic");
                if replace_prefix {
                    let mut messages = captured.messages();
                    messages[0] = make_user_message("revision-neutral replacement", None, None);
                    captured.agent.set_messages(messages);
                }
                let result = maho_ext_api::CompactionResult {
                    summary: "digest".to_owned(),
                    first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                    tokens_before: event.preparation.tokens_before,
                    details: None,
                };
                Box::pin(async move {
                    Ok(maho_ext_api::EventResult::SessionBefore(
                        maho_ext_api::SessionBeforeEventResult {
                            compaction: Some(result),
                            ..Default::default()
                        },
                    ))
                })
            })],
        );
        session
            .set_extension_runner(maho_ext_host::ExtensionRunner::new(
                vec![extension],
                Default::default(),
                Default::default(),
                test_extension_context(&session),
            ))
            .await;
        let result = session.compact(None).await;
        assert_eq!(result.is_ok(), matching_request && !replace_prefix);
        assert_eq!(
            session
                .messages()
                .iter()
                .filter(|message| message.role() == "custom")
                .count(),
            1
        );
        let entries = session.with_session_manager(|manager| manager.entries());
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry["customType"] == "senpi.hook")
                .count(),
            1
        );
        assert_eq!(
            entries.iter().any(|entry| entry["type"] == "compaction"),
            matching_request && !replace_prefix
        );
    }
}

#[tokio::test]
async fn custom_trigger_during_compaction_is_queued_then_delivered_once() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "resumed",
            Default::default(),
        )],
        0,
    );
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"keepRecentTokens":1}),
        )]))
    });
    for text in ["old task", "recent task"] {
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({"role":"user","content":text,"timestamp":0}))
        });
    }
    session.rebuild_session_context().expect("context");
    let captured = session.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:compaction-trigger>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(move |event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            let revision = captured.message_revision();
            maho_ext_api::ExtensionActions::send_message(
                &SessionExtensionActions(Arc::downgrade(&captured.inner)),
                maho_ext_api::CustomMessage {
                    custom_type: "after-compaction".to_owned(),
                    content: vec![maho_tools::definition::ToolContent::text("continue")],
                    display: true,
                    details: None,
                },
                maho_ext_api::SendMessageOptions {
                    trigger_turn: true,
                    deliver_as: None,
                },
            )
            .expect("queue trigger");
            assert_eq!(captured.message_revision(), revision);
            assert!(captured.agent.has_queued_messages());
            let result = maho_ext_api::CompactionResult {
                summary: "digest".to_owned(),
                first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                tokens_before: event.preparation.tokens_before,
                details: None,
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(result),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let (finished, received) = tokio::sync::oneshot::channel();
    let finished = Arc::new(Mutex::new(Some(finished)));
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::AgentIdle)
            && let Some(finished) = lock(&finished).take()
        {
            finished.send(()).expect("observer");
        }
    }));
    session.compact(None).await.expect("compact");
    tokio::time::timeout(std::time::Duration::from_secs(5), received)
        .await
        .expect("bounded continuation")
        .expect("settled");
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["customType"] == "after-compaction")
            .count(),
        1
    );
    assert_eq!(
        session
            .messages()
            .iter()
            .filter(|message| message.role() == "assistant")
            .count(),
        1
    );
    assert!(!session.agent.has_queued_messages());
}

#[test]
fn idle_custom_message_persists_before_paired_message_events() {
    let session = test_session();
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = session.clone();
    let observed = events.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::Agent(event) = event {
            match event {
                maho_agent::types::AgentEvent::MessageStart { message, .. }
                | maho_agent::types::AgentEvent::MessageEnd { message } => {
                    assert_eq!(message.role(), "custom");
                    assert_eq!(
                        captured.messages().as_slice(),
                        std::slice::from_ref(message)
                    );
                    assert_eq!(
                        captured.with_session_manager(|manager| manager.entries())[0]["customType"],
                        "idle-notice"
                    );
                    lock(&observed).push(matches!(
                        event,
                        maho_agent::types::AgentEvent::MessageEnd { .. }
                    ));
                }
                _ => {}
            }
        }
    }));
    maho_ext_api::ExtensionActions::send_message(
        &SessionExtensionActions(Arc::downgrade(&session.inner)),
        maho_ext_api::CustomMessage {
            custom_type: "idle-notice".to_owned(),
            content: vec![maho_tools::definition::ToolContent::text("notice")],
            display: true,
            details: None,
        },
        maho_ext_api::SendMessageOptions {
            trigger_turn: false,
            deliver_as: None,
        },
    )
    .expect("append");
    assert_eq!(*lock(&events), [false, true]);
    assert_eq!(
        session
            .with_session_manager(|manager| manager.entries())
            .len(),
        1
    );
}

#[tokio::test]
async fn compaction_success_event_precedes_completed_extension_hook() {
    let session = test_session();
    session.agent.set_model(test_model());
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"keepRecentTokens":1}),
        )]))
    });
    for text in ["old task", "recent task"] {
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({"role":"user","content":text,"timestamp":0}))
        });
    }
    session.rebuild_session_context().expect("context");
    let order = Arc::new(Mutex::new(Vec::new()));
    let events = order.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(
            event,
            AgentSessionEvent::CompactionEnd {
                accepted: Some(true),
                ..
            }
        ) {
            lock(&events).push("end");
        }
    }));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:compaction-result>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            let result = maho_ext_api::CompactionResult {
                summary: "digest".to_owned(),
                first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                tokens_before: event.preparation.tokens_before,
                details: None,
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(result),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    let hooks = order.clone();
    let captured = session.clone();
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionCompact,
        vec![Arc::new(move |event, _| {
            assert!(matches!(
                event,
                maho_ext_api::ExtensionEvent::SessionCompact(
                    maho_ext_api::SessionCompactEvent::Accepted {
                        from_extension: true,
                        ..
                    }
                )
            ));
            assert_eq!(captured.compaction_state().status(), "completed");
            assert!(!captured.is_compacting());
            lock(&hooks).push("hook");
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "retry".to_owned(),
            serde_json::json!({"revertPolicy":"never"}),
        )]))
    });
    session
        .retry_fallback
        .lock()
        .await
        .as_mut()
        .expect("controller")
        .state = Some(crate::retry_fallback::controller::ActiveFallbackState {
        chain_key: "fixture".to_owned(),
        original_selector: "faux/primary".to_owned(),
        original_thinking_level: None,
        last_applied_thinking_level: None,
        pinned_by_billing: true,
        pinned: true,
    });
    session.compact(None).await.expect("compaction");
    assert_eq!(*lock(&order), ["end", "hook"]);
    assert_eq!(
        session.with_session_manager(|manager| {
            manager.entries().last().expect("compaction")["fromHook"].clone()
        }),
        true
    );
    let guard = session.retry_fallback.lock().await;
    let fallback = guard
        .as_ref()
        .expect("controller")
        .state
        .as_ref()
        .expect("fallback remains for never policy");
    // senpi#7989: compaction releases no pin any more; a billing pin holds the fallback whatever it rewrites.
    assert!(fallback.pinned_by_billing);
    assert!(fallback.pinned);
}

#[tokio::test]
async fn auto_retry_creates_fresh_invoke_recovery_wrapper() {
    use maho_ai::types::{AssistantMessageEvent as Event, DoneReason, ErrorReason};
    let session = retry_session(Vec::new(), 2);
    let executed = Arc::new(Mutex::new(Vec::new()));
    let captured = executed.clone();
    let mut tool = test_tool("Echo");
    tool.tool.parameters = serde_json::json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]});
    tool.execute = Arc::new(move |_, arguments, _, _| {
        lock(&captured).push(arguments["value"].as_str().expect("argument").to_owned());
        Box::pin(async { AgentToolResult::text("echoed") })
    });
    session.agent.set_tools(vec![tool.clone()]);
    let calls = Arc::new(AtomicU64::new(0));
    let stream_calls = calls.clone();
    session.agent.set_stream_function(Arc::new(move |_, _, _| {
        let call = stream_calls.fetch_add(1, Ordering::SeqCst);
        let text = match call {
            0 => "<invoke na", 1 => "<invoke name=\"Ec",
            2 => "<invoke name=\"Echo\"><parameter name=\"value\">second-attempt</parameter></invoke>",
            _ => "Final",
        };
        let failed = call < 2;
        let mut message = maho_ai::providers::faux::faux_assistant_message(text,
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(if failed { StopReason::Error } else { StopReason::Stop }),
                error_message: failed.then(|| "overloaded_error".to_owned()), ..Default::default()
            });
        let inner = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        let stream = maho_ai::tool_call_middleware::recovery_stream_wrapper::wrap_stream_with_invoke_recovery(
            inner.clone(), vec![tool.tool.clone()], Default::default());
        let mut partial = message.clone();
        partial.content.clear();
        inner.push(Event::Start { partial });
        inner.push(Event::TextStart { content_index: 0, partial: message.clone() });
        inner.push(Event::TextDelta { content_index: 0, delta: text.to_owned(), partial: message.clone() });
        if failed {
            inner.push(Event::Error { reason: ErrorReason::Error, error: message });
        } else {
            inner.push(Event::TextEnd { content_index: 0, content: text.to_owned(), partial: message.clone() });
            message.stop_reason = StopReason::Stop;
            inner.push(Event::Done { reason: DoneReason::Stop, message });
        }
        stream
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("Test", Default::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("prompt");
    assert_eq!(*lock(&executed), vec!["second-attempt"]);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn prompt_retries_transient_failure_and_preserves_durable_history() {
    let session = retry_session(
        vec![
            maho_ai::providers::faux::faux_assistant_message(
                "",
                maho_ai::providers::faux::FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::Error),
                    error_message: Some("overloaded_error".to_owned()),
                    ..Default::default()
                },
            ),
            maho_ai::providers::faux::faux_assistant_message("recovered", Default::default()),
        ],
        2,
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let _subscription =
        session.subscribe(Arc::new(move |event| lock(&captured).push(event.clone())));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("input", Default::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("prompt");
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("recovered")
    );
    assert!(!session.is_retrying());
    assert_eq!(session.messages().len(), 2);
    assert_eq!(
        session.with_session_manager(|manager| conversation_entries(manager.entries()).len()),
        3
    );
    assert!(lock(&events).iter().any(|event| matches!(
        event,
        AgentSessionEvent::AutoRetryEnd {
            success: true,
            attempt: 1,
            ..
        }
    )));
}

#[tokio::test]
async fn rate_limit_body_hint_drives_tier_delay_without_marker() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some("rate_limit_error: retry in 1 s".to_owned()),
                ..Default::default()
            },
        )],
        2,
    );
    let observed = Arc::new(Mutex::new(None));
    let captured = observed.clone();
    let cancelling = session.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::AutoRetryStart { delay_ms, .. } = event {
            *lock(&captured) = Some(*delay_ms);
            cancelling.abort_retry();
        }
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("input", Default::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("prompt");
    assert_eq!(*lock(&observed), Some(500));
}

#[tokio::test]
async fn settled_handler_followup_owns_work_until_second_turn_is_idle() {
    let session = retry_session(
        vec![
            maho_ai::providers::faux::faux_assistant_message("first", Default::default()),
            maho_ai::providers::faux::faux_assistant_message("second", Default::default()),
        ],
        0,
    );
    let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let followup = session.clone();
    let (idle_tx, idle_rx) = tokio::sync::oneshot::channel();
    let idle_tx = Arc::new(Mutex::new(Some(idle_tx)));
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::AgentSettled) && !once.swap(true, Ordering::SeqCst) {
            maho_ext_api::ExtensionActions::send_user_message(
                &SessionExtensionActions(Arc::downgrade(&followup.inner)),
                maho_ext_api::UserMessageContent::Text("followup".to_owned()),
                Default::default(),
            )
            .expect("deferred followup");
        }
        if matches!(event, AgentSessionEvent::AgentIdle)
            && let Some(sender) = lock(&idle_tx).take()
        {
            let _ = sender.send(());
        }
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("start", Default::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("prompt");
    tokio::time::timeout(std::time::Duration::from_secs(5), idle_rx)
        .await
        .expect("bounded idle")
        .expect("idle");
    assert_eq!(session.messages().len(), 4);
    assert_eq!(session.get_last_assistant_text().as_deref(), Some("second"));
}

#[tokio::test]
async fn model_switch_engages_server_side_fallback_abort_only_with_configured_chain() {
    let session = retry_session(Vec::new(), 1);
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(
        maho_ai::providers::faux::faux_provider(Default::default())
            .expect("valid faux provider")
            .provider
            .clone(),
    );
    runtime.register_native_provider(
        maho_ai::providers::faux::faux_provider(
            maho_ai::providers::faux::RegisterFauxProviderOptions {
                provider: Some("anthropic-subscription".to_owned()),
                ..Default::default()
            },
        )
        .expect("valid faux provider")
        .provider
        .clone(),
    );
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("fallback provider");
    let mut model = test_model();
    model.provider = "anthropic-subscription".to_owned();
    session
        .set_session_model(test_model())
        .await
        .expect("unchained switch");
    assert_eq!(session.agent.abort_server_side_fallback(), Some(false));
    session.with_settings_manager_mut(|manager| manager.apply_overrides(&Map::from_iter([
        ("retry".to_owned(), serde_json::json!({"enabled":true,"fallbackChains":{"anthropic-subscription/faux-1":["faux/faux-1"]}})),
    ])));
    session
        .set_session_model(model.clone())
        .await
        .expect("chained switch");
    assert_eq!(session.agent.abort_server_side_fallback(), Some(true));
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "retry".to_owned(),
            serde_json::json!({"enabled":true,"abortServerSideFallback":false,
            "fallbackChains":{"anthropic-subscription/faux-1":["faux/faux-1"]}}),
        )]))
    });
    session
        .set_session_model(model)
        .await
        .expect("disabled switch");
    assert_eq!(session.agent.abort_server_side_fallback(), Some(false));
}

#[tokio::test]
async fn subscription_auth_miss_does_not_admit_configured_provider_fallback() {
    let session = retry_session(Vec::new(), 1);
    let provider =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    let subscription = maho_ai::providers::faux::faux_provider(
        maho_ai::providers::faux::RegisterFauxProviderOptions {
            provider: Some("anthropic-subscription".to_owned()),
            ..Default::default()
        },
    )
    .expect("valid faux provider");
    runtime.register_native_provider(subscription.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("fallback provider");
    let mut model = test_model();
    model.provider = "anthropic-subscription".to_owned();
    session.agent.set_model(model);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "retry".to_owned(),
            serde_json::json!({"enabled":true,"modelFallback":true,"fallbackChains":{
                "anthropic-subscription/faux-1":["faux/faux-1"]
            }}),
        )]))
    });
    assert!(
        session
            .retry_fallback
            .lock()
            .await
            .as_mut()
            .expect("controller")
            .can_try_fallback()
    );
    let failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some(maho_ai::auth::resolve::provider_not_configured_message(
                "anthropic-subscription",
            )),
            ..Default::default()
        },
    );
    assert!(!session.will_retry(Some(&failed)).await);
}

#[tokio::test]
async fn quota_resource_exhaustion_admits_recovery_with_orphaned_tool_call() {
    let session = retry_session(Vec::new(), 1);
    session.agent.set_model(test_model());
    let mut failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("RESOURCE_EXHAUSTED".to_owned()),
            ..Default::default()
        },
    );
    failed.provider = "cursor".to_owned();
    failed.usage.input = 1000;
    failed.content.push(maho_ai::types::ContentBlock::ToolCall(
        maho_ai::types::ToolCall {
            id: "orphan".to_owned(),
            name: "read".to_owned(),
            arguments: Map::new(),
            thought_signature: None,
            incomplete: None,
            error_message: None,
            namespace: None,
        },
    ));
    // senpi `_willRetryAfterAgentEnd`: quota exhaustion only announces a retry when a fallback exists.
    assert!(!session.will_retry(Some(&failed)).await);
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"task"}],"timestamp":0}));
        manager.append_message(serde_json::to_value(&failed).expect("quota failure"));
    });
    session.rebuild_session_context().expect("context");
    session
        .follow_up("retained quota input", None, Default::default())
        .await
        .expect("queue");
    let retries = Arc::new(Mutex::new(0));
    let captured = retries.clone();
    let final_errors = Arc::new(Mutex::new(Vec::new()));
    let captured_errors = final_errors.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::AutoRetryStart { .. }) {
            *lock(&captured) += 1;
        }
        if let AgentSessionEvent::AutoRetryEnd {
            final_error: Some(error),
            ..
        } = event
        {
            lock(&captured_errors).push(error.clone());
        }
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.finish_provider_turn(),
    )
    .await
    .expect("bounded quota recovery")
    .expect("quota recovery");
    assert_eq!(*lock(&retries), 0);
    assert_eq!(
        *lock(&final_errors),
        vec![
            "RESOURCE_EXHAUSTED (likely provider usage/quota exhaustion: conversation is well below the model context window)"
        ]
    );
    assert_eq!(
        session.get_follow_up_messages(),
        vec!["retained quota input"]
    );
    assert!(session.agent.has_queued_messages());
    assert_eq!(session.messages().len(), 1);
    assert_eq!(
        session
            .with_session_manager(|manager| manager.entries())
            .iter()
            .filter(|entry| entry["type"] == "message")
            .count(),
        2
    );
}

#[tokio::test]
async fn subscription_remint_replays_and_exhausts_without_fallback() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    for recovered in [true, false] {
        let provider = faux_provider(RegisterFauxProviderOptions {
            provider: Some("anthropic-subscription".to_owned()),
            tokens_per_second: Some(0.0),
            ..Default::default()
        })
        .expect("valid faux provider");
        let failure = || {
            maho_ai::providers::faux::faux_assistant_message(
                "",
                maho_ai::providers::faux::FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::Error),
                    error_message: Some("invalid_request".to_owned()),
                    ..Default::default()
                },
            )
        };
        provider.set_responses(vec![
            failure().into(),
            if recovered {
                maho_ai::providers::faux::faux_assistant_message("recovered", Default::default())
                    .into()
            } else {
                failure().into()
            },
        ]);
        let streams = faux_streams(provider.core.clone());
        let session = retry_session(Vec::new(), 1);
        // senpi test/suite/harness.ts: the faux provider is registered, so `prompt()`'s auth gate admits it.
        let mut runtime = session.model_runtime().clone();
        runtime.register_native_provider(provider.provider.clone());
        session
            .agent
            .set_model(provider.get_model(Some("faux-1")).expect("model"));
        session
            .agent
            .set_stream_function(Arc::new(move |model, context, options| {
                streams.stream_simple(model, context, options.map(|options| options.simple))
            }));
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.prompt("task", Default::default()),
        )
        .await
        .expect("bounded prompt")
        .expect("prompt");
        let calls = provider.get_call_log();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call.model_id == "faux-1"));
        assert_eq!(session.model().provider, "anthropic-subscription");
        assert!(!session.is_retrying());
        if recovered {
            assert_eq!(
                session.get_last_assistant_text().as_deref(),
                Some("recovered")
            );
        } else {
            assert_eq!(
                session
                    .messages()
                    .last()
                    .and_then(AgentMessage::as_assistant)
                    .and_then(|message| message.error_message.as_deref()),
                Some("invalid_request")
            );
        }
    }
}

#[tokio::test]
async fn subscription_session_errors_admit_same_model_recovery_only_on_subscription() {
    let session = retry_session(Vec::new(), 1);
    for error in ["Lock file is already being held", "invalid_request"] {
        let failed = maho_ai::providers::faux::faux_assistant_message(
            "",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some(error.to_owned()),
                ..Default::default()
            },
        );
        let mut model = test_model();
        model.provider = "anthropic-subscription".to_owned();
        session.agent.set_model(model);
        assert!(
            session.will_retry(Some(&failed)).await,
            "subscription recovery: {error}"
        );
        assert!(session.is_subscription_same_model_remint_error(&failed));
        session.agent.set_model(test_model());
        assert!(
            !session.is_subscription_same_model_remint_error(&failed),
            "provider-scoped recovery: {error}"
        );
        assert_eq!(
            session.will_retry(Some(&failed)).await,
            maho_ai::utils::retry::is_retryable_assistant_error(&failed)
        );
    }
}

#[tokio::test]
async fn zero_token_resource_exhaustion_recovers_on_same_model() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "reminted",
            Default::default(),
        )],
        1,
    );
    let mut failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("RESOURCE_EXHAUSTED".to_owned()),
            ..Default::default()
        },
    );
    failed.provider = "cursor".to_owned();
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"task"}],"timestamp":0}));
        manager.append_message(serde_json::to_value(maho_ai::providers::faux::faux_assistant_message("prior", Default::default())).expect("prior"));
        manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"next task"}],"timestamp":1}));
        manager.append_message(serde_json::to_value(failed).expect("failed"));
    });
    session.rebuild_session_context().expect("context");
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"keepRecentTokens":1}),
        )]))
    });
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:payload-overflow>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            assert_eq!(event.reason, maho_ext_api::CompactionReason::Overflow);
            let result = maho_ext_api::CompactionResult {
                summary: "digest".to_owned(),
                first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                tokens_before: event.preparation.tokens_before,
                details: None,
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(result),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let model = session.model();
    let overflow_starts = Arc::new(Mutex::new(0));
    let captured = overflow_starts.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(
            event,
            AgentSessionEvent::CompactionStart {
                reason: maho_ext_api::CompactionReason::Overflow,
                ..
            }
        ) {
            *lock(&captured) += 1;
        }
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.finish_provider_turn(),
    )
    .await
    .expect("bounded recovery")
    .expect("recovery");
    assert_eq!(
        *lock(&overflow_starts),
        1,
        "a zero-token payload resource_exhausted is overflow"
    );
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("reminted")
    );
    assert_eq!(session.model().id, model.id);
    assert_eq!(session.model().provider, model.provider);
}

#[tokio::test]
async fn repeated_recoverable_length_stops_after_two_compact_and_retries() {
    let truncated = |text: &str| {
        maho_ai::providers::faux::faux_assistant_message(
            text,
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Length),
                ..Default::default()
            },
        )
    };
    let session = retry_session(
        vec![
            truncated(&"x".repeat(64)),
            truncated(&"y".repeat(64)),
            truncated(&"z".repeat(64)),
        ],
        0,
    );
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"keepRecentTokens":1,"reserveTokens":0}),
        )]))
    });
    session.with_session_manager_mut(|manager| {
        manager.append_message(
            serde_json::json!({"role":"user","content":"previous task","timestamp":0}),
        )
    });
    session.rebuild_session_context().expect("context");
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:length-recovery>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            let result = maho_ext_api::CompactionResult {
                summary: "digest".to_owned(),
                first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                tokens_before: event.preparation.tokens_before,
                details: None,
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(result),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let ends = Arc::new(Mutex::new(Vec::new()));
    let captured = ends.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::CompactionEnd {
            reason: maho_ext_api::CompactionReason::Overflow,
            error_message,
            ..
        } = event
        {
            lock(&captured).push(error_message.clone());
        }
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt(&"x".repeat(5000), Default::default()),
    )
    .await
    .expect("bounded recovery")
    .expect("prompt");
    let ends = lock(&ends).clone();
    assert_eq!(ends.len(), 3);
    assert_eq!(ends[0], None);
    assert_eq!(ends[1], None);
    assert_eq!(ends[2].as_deref(), Some(OVERFLOW_RECOVERY_FAILED_MESSAGE));
}

/// A Claude classifier refusal with no text or tool call, mapped as `anthropic_messages` maps a
/// `refusal` stop: the verdict on the whole context.
fn pre_output_refusal() -> maho_ai::types::AssistantMessage {
    maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("The model refused to complete the request".to_owned()),
            stop_details: Some(maho_ai::types::AssistantStopDetails::Refusal { explanation: None }),
            ..Default::default()
        },
    )
}

/// A faux session on `faux/faux-1` (with `faux/faux-2` in its chain when `fallback`) whose
/// compactions summarize through an inline extension, so every faux response answers a turn and none
/// is spent on a summary.
async fn refusal_recovery_session(
    responses: Vec<maho_ai::types::AssistantMessage>,
    fallback: bool,
) -> AgentSession {
    refusal_recovery_session_with_history(responses, fallback, true).await
}

/// `history` seeds one earlier user turn, the boundary a compaction needs: a branch holding only the
/// prompt has nothing to cut at.
async fn refusal_recovery_session_with_history(
    responses: Vec<maho_ai::types::AssistantMessage>,
    fallback: bool,
    history: bool,
) -> AgentSession {
    use maho_ai::providers::faux::{
        FauxModelDefinition, RegisterFauxProviderOptions, faux_provider, faux_streams,
    };
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        models: Some(
            ["faux-1", "faux-2"]
                .map(|id| FauxModelDefinition {
                    id: id.into(),
                    ..Default::default()
                })
                .into(),
        ),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(responses.into_iter().map(Into::into).collect());
    let streams = faux_streams(provider.core.clone());
    let session = test_session_with_stream_function(false);
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .credentials
        .set("faux", Some(json!({"type":"api_key","key":"faux-test"})))
        .expect("stored auth");
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));
    let retry = if fallback {
        json!({"enabled":true,"maxRetries":1,"baseDelayMs":0,"modelFallback":true,
            "fallbackChains":{"faux/faux-1":["faux/faux-2"]}})
    } else {
        json!({"enabled":true,"maxRetries":1,"baseDelayMs":0,"modelFallback":false})
    };
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([
            ("retry".to_owned(), retry),
            (
                "compaction".to_owned(),
                json!({"keepRecentTokens":1,"reserveTokens":0}),
            ),
        ]))
    });
    if history {
        session.with_session_manager_mut(|manager| {
            manager.append_message(json!({"role":"user","content":"previous task","timestamp":0}))
        });
    }
    session.rebuild_session_context().expect("context");
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:refusal-recovery>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            let result = maho_ext_api::CompactionResult {
                summary: "digest".to_owned(),
                first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                tokens_before: event.preparation.tokens_before,
                details: None,
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(result),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session
}

/// The overflow `CompactionEnd` error of each compact-and-retry and the `AutoRetryStart` count.
type RefusalRecoveryLog = Arc<Mutex<(Vec<Option<String>>, usize, usize)>>;

fn record_refusal_recovery(
    session: &AgentSession,
) -> (RefusalRecoveryLog, AgentSessionSubscription) {
    let log: RefusalRecoveryLog = Arc::default();
    let captured = log.clone();
    let subscription = session.subscribe(Arc::new(move |event| match event {
        AgentSessionEvent::CompactionEnd {
            reason: maho_ext_api::CompactionReason::Overflow,
            error_message,
            ..
        } => lock(&captured).0.push(error_message.clone()),
        AgentSessionEvent::AutoRetryStart { .. } => lock(&captured).1 += 1,
        AgentSessionEvent::RetryFallbackApplied { .. } => lock(&captured).2 += 1,
        _ => {}
    }));
    (log, subscription)
}

/// senpi 7989-policy-refusal-turn-scoped-fallback.test.ts: a policy refusal ends its turn. Nothing is
/// compacted, nothing retried, no fallback takes the turn, and the next message is answered on the same
/// model because the refused exchange left the context.
#[tokio::test]
async fn a_policy_refusal_ends_the_turn_without_compacting_retrying_or_falling_back() {
    let session = refusal_recovery_session(
        vec![
            pre_output_refusal(),
            maho_ai::providers::faux::faux_assistant_message("answered", Default::default()),
        ],
        true,
    )
    .await;
    let (log, _subscription) = record_refusal_recovery(&session);
    // Each prompt spends one faux response, and the title request would take one of them.
    let no_title = || PromptOptions {
        session_title_prompt: Some(SessionTitlePrompt::Disabled),
        ..Default::default()
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt(&"x".repeat(5000), no_title()),
    )
    .await
    .expect("bounded turn")
    .expect("prompt");
    // No compaction ended, no retry started, no fallback applied on the refusal's own turn.
    assert_eq!(*lock(&log), (vec![], 0, 0));
    assert_eq!(session.model().id, "faux-1");
    // senpi `_refreshFinalizedContext` (senpi#7989): the live agent context is rebuilt from the projection,
    // which leaves the refused turn out, while the session file keeps it.
    let live = session.messages();
    assert!(
        live.iter().all(|message| {
            message.role() != "user" || user_message_text(message) != "x".repeat(5000)
        }),
        "the refused input must not stay in the live context: {live:?}"
    );
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .iter()
            .any(|entry| entry["message"]["role"] == "user"),
        "the transcript keeps the refused turn"
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("a second task", no_title()),
    )
    .await
    .expect("bounded turn")
    .expect("prompt");
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("answered")
    );
    // The refused turn's input is gone from the live context; the earlier, unrelated turn stays.
    let second = session.messages();
    let user_texts = second
        .iter()
        .filter(|message| message.role() == "user")
        .map(user_message_text)
        .collect::<Vec<_>>();
    assert!(
        !user_texts.iter().any(|text| text.starts_with("xxxx")),
        "the refused input is replayed: {user_texts:?}"
    );
    assert_eq!(user_texts.last().map(String::as_str), Some("a second task"));
    // One guard: `Mutex` is not reentrant, and two `lock` calls in one statement would deadlock.
    let log = lock(&log);
    assert_eq!((log.1, log.2), (0, 0));
}

/// senpi#7989: a policy-refused turn never reaches the model again, and `will_retry` never announces a
/// retry for one.
#[tokio::test]
async fn a_policy_refusal_is_never_retried_and_its_exchange_leaves_the_context() {
    let session = refusal_recovery_session(
        vec![
            pre_output_refusal(),
            maho_ai::providers::faux::faux_assistant_message("answered", Default::default()),
        ],
        true,
    )
    .await;
    assert!(!session.will_retry(Some(&pre_output_refusal())).await);
    session.with_session_manager_mut(|manager| {
        manager.append_message(json!({"role":"user","content":"flagged request","timestamp":1}));
        manager
            .append_message(serde_json::to_value(pre_output_refusal()).expect("refusal message"));
    });
    let context = session.with_session_manager(|manager| {
        crate::session_manager::build_session_context(&manager.entries(), None)
    });
    // The transcript keeps both messages; the model context carries neither.
    let texts = context
        .messages
        .iter()
        .filter_map(|message| message.get("content").and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>();
    assert!(!texts.contains(&"flagged request"), "{texts:?}");
    assert!(
        context
            .messages
            .iter()
            .all(|message| message.get("stopReason").is_none())
    );
}

#[tokio::test]
async fn truncate_agent_messages_keeps_only_the_last_user_turn() {
    let session = test_session();
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"first","timestamp":0}));
        manager.append_message(
            serde_json::to_value(maho_ai::providers::faux::faux_assistant_message(
                "one",
                Default::default(),
            ))
            .expect("assistant"),
        );
        manager.append_message(serde_json::json!({"role":"user","content":"second","timestamp":1}));
    });
    session.rebuild_session_context().expect("context");
    assert!(session.truncate_agent_messages_to_last_user_turn());
    assert_eq!(session.messages().len(), 1);
    assert_eq!(user_message_text(&session.messages()[0]), "second");
    assert!(
        !session.truncate_agent_messages_to_last_user_turn(),
        "a lone user turn is already minimal"
    );
}

#[tokio::test]
async fn required_threshold_compaction_precedes_retry_start() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "recovered",
            Default::default(),
        )],
        1,
    );
    session.agent.set_model(test_model());
    let mut prior = maho_ai::providers::faux::faux_assistant_message("prior", Default::default());
    prior.usage.input = 120_000;
    let failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("overloaded_error".to_owned()),
            ..Default::default()
        },
    );
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"task"}],"timestamp":0}));
        manager.append_message(serde_json::to_value(prior).expect("prior"));
        manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"next task"}],"timestamp":1}));
        manager.append_message(serde_json::to_value(failed).expect("failed"));
    });
    session.rebuild_session_context().expect("context");
    session.with_settings_manager_mut(|manager| manager.apply_overrides(&Map::from_iter([
        ("compaction".to_owned(), serde_json::json!({"keepRecentTokens":1,"reserveTokens":20000,"reserveScalingEnabled":false})),
    ])));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:retry-order>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            let result = maho_ext_api::CompactionResult {
                summary: "digest".to_owned(),
                first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                tokens_before: event.preparation.tokens_before,
                details: None,
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(result),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let order = Arc::new(Mutex::new(Vec::new()));
    let captured = order.clone();
    let _subscription = session.subscribe(Arc::new(move |event| match event {
        AgentSessionEvent::CompactionEnd {
            accepted: Some(true),
            ..
        } => lock(&captured).push("compacted"),
        AgentSessionEvent::AutoRetryStart { .. } => lock(&captured).push("retry"),
        _ => {}
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.finish_provider_turn(),
    )
    .await
    .expect("bounded recovery")
    .expect("recovery");
    assert_eq!(*lock(&order), vec!["compacted", "retry"]);
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("recovered")
    );
}

#[tokio::test]
async fn will_retry_reports_false_once_the_budget_or_delay_ceiling_is_spent_without_fallback() {
    let failed = |error: &str| {
        maho_ai::providers::faux::faux_assistant_message(
            "",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some(error.to_owned()),
                ..Default::default()
            },
        )
    };
    assert!(
        !retry_session(Vec::new(), 0)
            .will_retry(Some(&failed("overloaded_error")))
            .await
    );
    let session = retry_session(Vec::new(), 1);
    assert!(session.will_retry(Some(&failed("overloaded_error"))).await);
    assert!(
        !session
            .will_retry(Some(&failed("overloaded_error (retry-after-ms: 120000)")))
            .await
    );
}

async fn terminal_retry_error(session: &AgentSession, error: &str) -> (u32, Option<String>) {
    let failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some(error.to_owned()),
            ..Default::default()
        },
    );
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"task"}],"timestamp":0}));
        manager.append_message(serde_json::to_value(failed).expect("failed"));
    });
    session.rebuild_session_context().expect("context");
    let ends = Arc::new(Mutex::new(Vec::new()));
    let captured = ends.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::AutoRetryEnd {
            success: false,
            attempt,
            final_error,
        } = event
        {
            lock(&captured).push((*attempt, final_error.clone()));
        }
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.finish_provider_turn(),
    )
    .await
    .expect("bounded retry")
    .expect("retry");
    let ends = lock(&ends);
    assert_eq!(ends.len(), 1);
    ends[0].clone()
}

#[tokio::test]
async fn exhausted_transport_drop_ends_with_user_facing_failure_text() {
    let (attempt, final_error) = terminal_retry_error(
        &retry_session(Vec::new(), 0),
        "WebSocket closed 1006 Connection ended",
    )
    .await;
    assert_eq!(attempt, 0);
    let final_error = final_error.expect("final error");
    assert!(
        final_error.contains("dropped before the reply finished"),
        "{final_error}"
    );
    assert!(
        final_error.contains("No fallback model is configured"),
        "{final_error}"
    );
}

#[tokio::test]
async fn provider_delay_above_max_retry_delay_fails_with_the_configured_maximum() {
    let (attempt, final_error) = terminal_retry_error(
        &retry_session(Vec::new(), 2),
        "overloaded_error (retry-after-ms: 120000)",
    )
    .await;
    assert_eq!(
        (attempt, final_error.as_deref()),
        (
            1,
            Some("Provider requested retry delay 120000ms, exceeding configured maximum 60000ms")
        )
    );
}

#[tokio::test]
async fn rejected_native_tool_search_retries_the_same_model_once() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "recovered",
            Default::default(),
        )],
        1,
    );
    let provider =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    let subscription = maho_ai::providers::faux::faux_provider(
        maho_ai::providers::faux::RegisterFauxProviderOptions {
            provider: Some("anthropic-subscription".to_owned()),
            ..Default::default()
        },
    )
    .expect("valid faux provider");
    runtime.register_native_provider(subscription.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("fallback provider");
    let mut model = test_model();
    model.provider = "anthropic-subscription".to_owned();
    session.agent.set_model(model);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "retry".to_owned(),
            serde_json::json!({"enabled":true,"maxRetries":1,"baseDelayMs":0,"modelFallback":true,
            "fallbackChains":{"anthropic-subscription/faux-1":["faux/faux-1"]}}),
        )]))
    });
    let pending = Arc::new(Mutex::new(Some("native tool search rejected".to_owned())));
    let source = pending.clone();
    session.state().native_tool_search_injection_failure_source =
        Some(Arc::new(move || lock(&source).take()));
    let (attempt, delay_ms) = {
        let starts = Arc::new(Mutex::new(Vec::new()));
        let captured = starts.clone();
        let _subscription = session.subscribe(Arc::new(move |event| {
            if let AgentSessionEvent::AutoRetryStart {
                attempt, delay_ms, ..
            } = event
            {
                lock(&captured).push((*attempt, *delay_ms));
            }
        }));
        let failed = maho_ai::providers::faux::faux_assistant_message(
            "",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some("400 bad request".to_owned()),
                ..Default::default()
            },
        );
        // senpi `buildSessionContext` restores the model of the last assistant entry, so the
        // rejected request must be recorded against the subscription model that produced it.
        let mut failed = failed;
        failed.provider = "anthropic-subscription".to_owned();
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"task"}],"timestamp":0}));
            manager.append_message(serde_json::to_value(failed).expect("failed"));
        });
        session.rebuild_session_context().expect("context");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.finish_provider_turn(),
        )
        .await
        .expect("bounded recovery")
        .expect("recovery");
        let starts = lock(&starts);
        assert_eq!(starts.len(), 1);
        starts[0]
    };
    assert_eq!((attempt, delay_ms), (1, 0));
    assert!(lock(&pending).is_none());
    assert_eq!(session.model().provider, "anthropic-subscription");
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("recovered")
    );
}

#[tokio::test]
async fn rejected_required_retry_compaction_retains_follow_up_queue() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "unexpected retry",
            Default::default(),
        )],
        1,
    );
    session.agent.set_model(test_model());
    let mut prior = maho_ai::providers::faux::faux_assistant_message("prior", Default::default());
    prior.usage.input = 120_000;
    let failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("overloaded_error".to_owned()),
            ..Default::default()
        },
    );
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"task"}],"timestamp":0}));
        manager.append_message(serde_json::to_value(prior).expect("prior"));
        manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"next task"}],"timestamp":1}));
        manager.append_message(serde_json::to_value(failed).expect("failed"));
    });
    session.rebuild_session_context().expect("context");
    session.with_settings_manager_mut(|manager| manager.apply_overrides(&Map::from_iter([
        ("compaction".to_owned(), serde_json::json!({"keepRecentTokens":1,"reserveTokens":20000,"reserveScalingEnabled":false})),
    ])));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:retry-rejection>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|_, _| {
            Box::pin(async {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        cancel: Some(true),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session
        .follow_up("retained input", None, Default::default())
        .await
        .expect("queue");
    let retries = Arc::new(Mutex::new(0));
    let captured = retries.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::AutoRetryStart { .. }) {
            *lock(&captured) += 1;
        }
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.finish_provider_turn(),
    )
    .await
    .expect("bounded recovery")
    .expect("recovery");
    assert_eq!(*lock(&retries), 0);
    assert_eq!(session.get_follow_up_messages(), vec!["retained input"]);
    assert!(session.agent.has_queued_messages());
    assert_eq!(session.get_last_assistant_text().as_deref(), Some("prior"));
    assert_eq!(session.compaction_state().status(), "failed");
}

/// senpi test/suite/regressions/4272-epoch-producer.test.ts and 4272-terminal-inprocess.test.ts: under compact
/// updates each message's events carry one recovery carrier to session listeners, its transcript append records
/// that owner, and a new host epoch re-mints while a same-epoch rebind keeps the open message.
#[tokio::test]
async fn emitted_messages_carry_their_recovery_owner_into_the_transcript() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "reply",
            Default::default(),
        )],
        0,
    );
    *lock(&session.recovery_identity) =
        Some(crate::session_recovery_identity::SessionRecoveryIdentity::new("epoch-1".into()));
    session.set_session_recovery_epoch("epoch-1");
    session.with_session_manager_mut(|manager| manager.begin_transcript_journal());
    let carriers = Arc::new(Mutex::new(Vec::new()));
    let seen = carriers.clone();
    let weak = session.weak_accessor();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::Agent(event) = event
            && let Some(kind) = match event {
                maho_agent::types::AgentEvent::MessageStart { message, .. } => {
                    Some(("start", message.role()))
                }
                maho_agent::types::AgentEvent::MessageEnd { message } => {
                    Some(("end", message.role()))
                }
                _ => None,
            }
            && let Some(session) = weak()
        {
            lock(&seen).push((kind, session.recovery_carrier(&Value::Null)));
        }
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("hello", Default::default()),
    )
    .await
    .expect("bounded turn")
    .expect("prompt");
    let carriers = lock(&carriers).clone();
    let of = |kind, role| {
        carriers
            .iter()
            .find(|(seen, _)| *seen == (kind, role))
            .and_then(|(_, carrier)| carrier.clone())
            .unwrap_or_else(|| panic!("{kind} {role} carries its recovery identity"))
    };
    let (user, assistant) = (of("start", "user"), of("start", "assistant"));
    assert_eq!(of("end", "user"), user);
    assert_eq!(of("end", "assistant"), assistant);
    assert_ne!(user.message_id, assistant.message_id);
    assert_eq!(user.epoch, "epoch-1");
    let owners: Vec<_> = session
        .with_session_manager_mut(|manager| manager.drain_transcript())
        .into_iter()
        .filter_map(|transition| match transition {
            crate::session_transcript_journal::TranscriptTransition::Append {
                owning_message_id: Some(id),
                recovery_epoch,
                ..
            } => Some((id, recovery_epoch)),
            _ => None,
        })
        .collect();
    for owner in [&user, &assistant] {
        assert!(
            owners.contains(&(owner.message_id.clone(), Some("epoch-1".to_owned()))),
            "{owner:?} owns its transcript append"
        );
    }
    assert!(
        owners
            .iter()
            .all(|(_, epoch)| epoch.as_deref() == Some("epoch-1"))
    );
    assert!(
        session.recovery_carrier(&Value::Null).is_none(),
        "a carrier is readable only while its record is emitted"
    );
}

#[test]
fn a_session_without_compact_updates_mints_no_recovery_carrier() {
    let session = test_session();
    *lock(&session.recovery_identity) = None;
    let message = AgentMessage::Llm(maho_ai::types::Message::User(maho_ai::types::UserMessage {
        client_message_id: None,
        content: maho_ai::types::UserContent::Text("hi".into()),
        timestamp: 1,
    }));
    assert!(
        session
            .observe_recovery(&maho_agent::types::AgentEvent::MessageEnd { message })
            .is_none()
    );
}

/// senpi test/suite/regressions/4272-structured-lane-bridge.test.ts: the structured lane delivers the session's
/// events with their provider capture and each block control between the events around it (`subscribe` has no
/// control variant to see), and a session built without an internal channel refuses a structured listener.
#[tokio::test]
async fn the_structured_lane_orders_block_controls_among_session_events() {
    use crate::structured_session_lane::AgentSessionStructuredRecord as Record;
    use maho_ai::utils::assistant_capture::{
        AssistantProgress, BlockPhase, get_assistant_capture, push_assistant_progress,
    };
    assert!(
        test_session()
            .subscribe_structured(Arc::new(|_: &Record| {}))
            .is_err()
    );
    let channel = maho_agent::create_internal_agent_channel();
    let stream_fn: maho_agent::types::StreamFn = Arc::new(|_, _, _| {
        let stream =
            maho_ai::utils::event_stream::AssistantMessageEventStream::with_capture_blocks(true);
        let mut partial = maho_ai::providers::faux::faux_assistant_message("", Default::default());
        partial.content.clear();
        stream.push(maho_ai::types::AssistantMessageEvent::Start {
            partial: partial.clone(),
        });
        let native =
            maho_ai::types::ContentBlock::ProviderNative(maho_ai::types::ProviderNativeContent {
                subtype: "fixture".into(),
                raw: json!({"value": 1}),
            });
        partial.content.push(native.clone());
        push_assistant_progress(
            &stream,
            AssistantProgress::block_state(0, BlockPhase::Insert, &native),
        );
        stream.push(maho_ai::types::AssistantMessageEvent::Done {
            reason: maho_ai::types::DoneReason::Stop,
            message: partial.clone(),
        });
        stream.end(Some(partial));
        stream
    });
    let agent = Agent::new(maho_agent::AgentOptions {
        internal_channel: Some(channel.clone()),
        stream_fn: Some(stream_fn),
        ..Default::default()
    });
    let session = AgentSession::new_with_internal_channel(
        AgentSessionConfig {
            agent,
            session_manager: SessionManager::in_memory("/tmp", None, None),
            settings_manager: SettingsManager::from_storage(
                Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
                false,
            ),
            cwd: "/tmp".to_owned(),
            agent_dir: Some("/tmp/maho-agent".to_owned()),
            fallback_now: None,
            retry_random: None,
            scoped_models: Vec::new(),
            favorite_models: Vec::new(),
            flag_values: BTreeMap::new(),
            custom_tools: Vec::new(),
            model_runtime: Some(
                ModelRuntime::create_sync(crate::model_runtime::CreateModelRuntimeOptions {
                    providers: Some(Vec::new()),
                    ..Default::default()
                })
                .expect("valid model runtime"),
            ),
            model_registry: None,
            uses_default_stream_function: Some(false),
            initial_active_tool_names: None,
            default_tool_names: None,
            eval_only_tool_names: None,
            allowed_tool_names: None,
            excluded_tool_names: None,
            base_tools_override: None,
            session_start_event: None,
            auto_title_sessions: None,
        },
        None,
        Some(channel),
    )
    .expect("session");
    let structured = Arc::new(Mutex::new(Vec::new()));
    let seen = structured.clone();
    let subscription = session
        .subscribe_structured(Arc::new(move |record: &Record| {
            let label = match record {
                Record::Progress(_) => ("progress".to_owned(), false),
                Record::Event(event) => match &event.value {
                    AgentSessionEvent::Agent(agent) => (
                        serde_json::to_value(agent).expect("event json")["type"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                        get_assistant_capture(event).is_some(),
                    ),
                    _ => ("session".to_owned(), false),
                },
            };
            lock(&seen).push(label);
        }))
        .expect("the session layer owns the channel");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session
            .agent
            .prompt(maho_agent::AgentPromptInput::text("go")),
    )
    .await
    .expect("bounded turn");
    drop(subscription);
    let structured = lock(&structured).clone();
    let labels: Vec<_> = structured.iter().map(|(label, _)| label.as_str()).collect();
    let progress = labels
        .iter()
        .position(|label| *label == "progress")
        .expect("the block control reached the structured lane");
    let assistant_start = labels
        .iter()
        .rposition(|label| *label == "message_start")
        .expect("assistant message_start");
    let assistant_end = labels
        .iter()
        .rposition(|label| *label == "message_end")
        .expect("assistant message_end");
    assert!(
        assistant_start < progress && progress < assistant_end,
        "{labels:?}"
    );
    assert!(
        structured[assistant_start].1,
        "the assistant start carries its provider capture"
    );
}

struct FailingControlHost {
    disposed: Arc<AtomicU64>,
}
impl crate::session_control_actions::ControlEndpointHost for FailingControlHost {
    fn register(
        &self,
        _: crate::extensions::session_control_types::RegisterControlEndpointOptions,
    ) -> futures::future::BoxFuture<
        '_,
        crate::extensions::session_control_types::SessionControlRegistration,
    > {
        let disposed = self.disposed.clone();
        Box::pin(async move {
            crate::extensions::session_control_types::SessionControlRegistration::Registered {
                socket: "/tmp/control.sock".into(),
                dispose: Arc::new(
                    move || -> futures::future::BoxFuture<'static, Result<(), String>> {
                        disposed.fetch_add(1, Ordering::SeqCst);
                        Box::pin(async { Err("socket busy".to_owned()) })
                    },
                ),
            }
        })
    }
}

/// senpi test/suite/regressions/3246-control-endpoint-reload-generation.test.ts: a reload retires the control
/// endpoints the previous extension generation registered, reports a failed retirement as a `<session-control>`
/// reload error, and still installs the next generation.
#[tokio::test]
async fn reload_retires_the_previous_generations_control_endpoints() {
    use crate::extensions::session_control_types::SessionControlActions;
    let session = test_session();
    let disposed = Arc::new(AtomicU64::new(0));
    session.set_control_endpoint_host(Some(Arc::new(FailingControlHost {
        disposed: disposed.clone(),
    })));
    let extension = maho_ext_api::LoadedExtension::new(
        "<inline:control>",
        session.cwd().into(),
        Default::default(),
    );
    let retained = extension.clone();
    let mut runner = maho_ext_host::ExtensionRunner::new(
        vec![extension],
        Default::default(),
        Default::default(),
        test_extension_context(&session),
    );
    runner.set_runtime_factory(Arc::new(move |context| {
        let extension = retained.clone();
        Box::pin(async move {
            Ok(maho_ext_host::ExtensionRunner::new(
                vec![extension],
                Default::default(),
                Default::default(),
                context,
            ))
        })
    }));
    session.set_extension_runner(runner).await;
    let errors = Arc::new(Mutex::new(Vec::new()));
    let seen = errors.clone();
    session.state().extension_error_listener = Some(Arc::new(move |error: &ExtensionError| {
        lock(&seen).push((
            error.extension_path.clone(),
            error.event.clone(),
            error.error.clone(),
        ));
    }));
    let first = session.session_control().expect("first generation");
    let registration = first
        .register_control_endpoint(
            crate::extensions::session_control_types::RegisterControlEndpointOptions {
                inbox_dir: "/tmp/inbox".into(),
                drain: Arc::new(|_: Value| {
                    Box::pin(async { Ok(None) })
                        as futures::future::BoxFuture<'static, Result<Option<Value>, String>>
                }),
                is_session_referenced: None,
            },
        )
        .await;
    assert!(matches!(
        registration,
        crate::extensions::session_control_types::SessionControlRegistration::Registered { .. }
    ));
    tokio::time::timeout(std::time::Duration::from_secs(5), session.reload())
        .await
        .expect("bounded reload")
        .expect("reload");
    assert_eq!(disposed.load(Ordering::SeqCst), 1);
    assert_eq!(
        *lock(&errors),
        vec![(
            "<session-control>".to_owned(),
            "reload".to_owned(),
            "socket busy".to_owned()
        )]
    );
    let next = session.session_control().expect("next generation");
    assert!(!Arc::ptr_eq(&first, &next));
}

/// senpi test/suite/regressions/4295-session-recovered-notice.test.ts: a torn session tail found on open is
/// emitted once as `session_recovered`, replayed to later subscribers, and cleared by the next prompt.
#[tokio::test]
async fn a_torn_session_tail_is_replayed_until_the_next_prompt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("torn.jsonl");
    let header = serde_json::to_string(&json!({
        "type": "session", "version": crate::session_manager::CURRENT_SESSION_VERSION, "id": "s",
        "timestamp": "2026-01-01T00:00:00.000Z", "cwd": "/tmp",
    }))
    .expect("header");
    std::fs::write(&path, format!("{header}\n{{\"type\":\"mess")).expect("torn");
    let manager = SessionManager::open(&path.to_string_lossy(), None, None, None).expect("open");
    let session = test_session_with_manager(manager);
    let recovered = |events: &Arc<Mutex<Vec<AgentSessionEvent>>>| {
        lock(events)
            .iter()
            .filter_map(|event| match event {
                AgentSessionEvent::SessionRecovered {
                    cause,
                    backup_path,
                    dropped_bytes,
                    ..
                } => Some((cause.clone(), backup_path.clone(), *dropped_bytes)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let subscribe = || {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let subscription = session.subscribe(Arc::new(move |event| {
            lock(&sink).push(event.clone());
        }));
        (events, subscription)
    };
    let (first, _first) = subscribe();
    let seen = recovered(&first);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "unknown");
    assert_eq!(
        std::fs::read_to_string(&seen[0].1).expect("backup"),
        "{\"type\":\"mess"
    );
    assert_eq!(seen[0].2, "{\"type\":\"mess".len() as u64);
    let (second, _second) = subscribe();
    assert_eq!(recovered(&second), seen);
    // The next prompt clears it, even one that is refused for missing auth.
    let _ = session.prompt("next", Default::default()).await;
    let (third, _third) = subscribe();
    assert!(recovered(&third).is_empty());
}

/// senpi#4295 on the append path: the fragment of a failed append is set aside by the next append, inside the
/// session manager's lock. `session_recovered` is emitted after that lock is released, so a subscriber that
/// reads the session manager does not deadlock.
#[test]
fn a_recovery_found_by_an_append_is_emitted_after_the_session_manager_lock_is_released() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = SessionManager::create(
        &dir.path().to_string_lossy(),
        Some(&dir.path().to_string_lossy()),
        None,
    );
    let session = test_session_with_manager(manager);
    let path = PathBuf::from(
        session
            .with_session_manager(|manager| manager.session_file().map(str::to_owned))
            .expect("session file"),
    );
    session.with_session_manager_mut(|manager| {
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
    });
    // A real failed write: the session file is a directory while the append runs.
    let aside = dir.path().join("aside.jsonl");
    std::fs::rename(&path, &aside).expect("move file aside");
    std::fs::create_dir(&path).expect("directory in its place");
    let failure = session.with_session_manager_mut(|manager| {
        manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 3 }));
        manager.take_write_error()
    });
    assert!(failure.is_some(), "the append must fail");
    std::fs::remove_dir(&path).expect("remove directory");
    let mut torn = std::fs::read(&aside).expect("read file");
    torn.extend_from_slice(b"{\"type\":\"mess");
    std::fs::write(&path, torn).expect("file with a torn tail");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let weak = Arc::downgrade(&session.inner);
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::SessionRecovered { dropped_bytes, .. } = event
            && let Some(inner) = weak.upgrade()
        {
            let entries =
                AgentSession { inner }.with_session_manager(|manager| manager.entries().len());
            lock(&sink).push((*dropped_bytes, entries));
        }
    }));
    let (done, finished) = std::sync::mpsc::channel();
    let appender = session.clone();
    std::thread::spawn(move || {
        appender.with_session_manager_mut(|manager| {
            manager.append_message(json!({ "role": "user", "content": "c", "timestamp": 4 }));
        });
        let _ = done.send(());
    });
    finished
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the append completes without deadlocking");
    let seen = lock(&seen).clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "{\"type\":\"mess".len() as u64);
    assert!(lock(&session.pending_session_recoveries).is_empty());
}

/// senpi test/suite/regressions/4282-model-not-found-config-error.test.ts: a model configuration error is never
/// retried, and emits `model_config_error` once per session and model.
#[tokio::test]
async fn a_model_config_error_is_emitted_once_and_never_retried() {
    let mut failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("model_not_found: the model does not exist".to_owned()),
            ..Default::default()
        },
    );
    failed.error_cause = Some(maho_ai::types::AssistantErrorCause::ModelConfig {
        model: failed.model.clone(),
    });
    let session = retry_session(Vec::new(), 3);
    session.with_session_manager_mut(|manager| {
        manager.append_message(json!({"role":"user","content":"task","timestamp":0}));
        manager.append_message(serde_json::to_value(&failed).expect("failed"));
    });
    session.rebuild_session_context().expect("context");
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = events.clone();
    let _subscription = session.subscribe(Arc::new(move |event| match event {
        AgentSessionEvent::ModelConfigError {
            model,
            provider,
            error_excerpt,
        } => lock(&seen).push((model.clone(), provider.clone(), error_excerpt.clone())),
        AgentSessionEvent::AutoRetryStart { .. } => {
            lock(&seen).push(("retry".into(), String::new(), String::new()))
        }
        _ => {}
    }));
    for _ in 0..2 {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.finish_provider_turn(),
        )
        .await
        .expect("bounded turn")
        .expect("turn");
    }
    assert_eq!(
        *lock(&events),
        vec![(
            format!("{}/{}", failed.provider, failed.model),
            failed.provider.clone(),
            "model_not_found: the model does not exist".to_owned()
        )]
    );
}

// senpi#7495: when the whole session lies inside keepRecentTokens, an automatic compaction splits the newest turn
// (keepRecentTokens 0, as senpi#2925 does on the pre-prompt route) instead of stopping; a manual compaction still
// refuses.
#[tokio::test]
async fn an_automatic_compaction_with_everything_in_the_recent_window_splits_the_newest_turn() {
    let session = retry_session(Vec::new(), 0);
    session.with_session_manager_mut(|manager| {
        for (question, answer) in [
            ("first task", "first answer"),
            ("second task", "second answer"),
        ] {
            manager.append_message(
                serde_json::json!({"role":"user","content":question,"timestamp":0}),
            );
            manager.append_message(
                serde_json::to_value(maho_ai::providers::faux::faux_assistant_message(
                    answer,
                    Default::default(),
                ))
                .expect("assistant"),
            );
        }
    });
    session.rebuild_session_context().expect("context");
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"keepRecentTokens":100_000,"reserveTokens":0}),
        )]))
    });
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:split-turn>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            let result = maho_ext_api::CompactionResult {
                summary: "digest".to_owned(),
                first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                tokens_before: event.preparation.tokens_before,
                details: None,
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(result),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let model = session.model();
    let manual = session
        .compact_for_model_with_retry(None, &model, "manual", false, false, None)
        .await
        .expect_err("a manual compaction keeps the configured window");
    assert_eq!(manual, "Nothing to compact (session too small)");
    let newest_answer = session.with_session_manager(|manager| {
        manager
            .current_branch()
            .last()
            .and_then(|entry| entry["id"].as_str().map(str::to_owned))
            .expect("newest entry")
    });
    let automatic = session
        .compact_for_model_with_retry(None, &model, "threshold", false, false, None)
        .await
        .expect("an automatic compaction splits the newest turn");
    assert_eq!(automatic.first_kept_entry_id, newest_answer);
    assert_eq!(automatic.summary, "digest");
}

#[tokio::test]
async fn successful_overflow_compacts_without_retrying_completed_assistant() {
    let mut completed =
        maho_ai::providers::faux::faux_assistant_message("completed answer", Default::default());
    completed.usage.input = 200_000;
    let session = retry_session(Vec::new(), 0);
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"task","timestamp":0}));
        manager.append_message(serde_json::to_value(completed).expect("completed assistant"));
    });
    session.rebuild_session_context().expect("context");
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"keepRecentTokens":1,"reserveTokens":0}),
        )]))
    });
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:completed-overflow>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            let result = maho_ext_api::CompactionResult {
                summary: "digest".to_owned(),
                first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                tokens_before: event.preparation.tokens_before,
                details: None,
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(result),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let retries = Arc::new(Mutex::new(Vec::new()));
    let captured = retries.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::CompactionEnd { will_retry, .. } = event {
            lock(&captured).push(*will_retry);
        }
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.finish_provider_turn(),
    )
    .await
    .expect("bounded completion")
    .expect("completion");
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("completed answer")
    );
    assert_eq!(*lock(&retries), vec![false]);
    assert_eq!(session.compaction_state().status(), "completed");
    session
        .finish_provider_turn()
        .await
        .expect("old assistant resampled");
    assert_eq!(
        *lock(&retries),
        vec![false],
        "pre-compaction usage cannot retrigger compaction"
    );
    let prior_messages = session.messages();
    let original_model = session.model();
    let mut small_model = original_model.clone();
    small_model.context_window = 128;
    session.agent.set_model(small_model);
    let mut oversized_messages = prior_messages.clone();
    oversized_messages.push(
        session_message_from_value(serde_json::json!({
            "role":"custom", "customType":"fresh-content", "content":"large input ".repeat(1000),
            "display":true, "timestamp":0,
        }))
        .expect("custom content"),
    );
    session.agent.set_messages(oversized_messages);
    session
        .finish_provider_turn()
        .await
        .expect_err("fresh oversized content still requires compaction");
    session.agent.set_model(original_model);
    session.agent.set_messages(prior_messages.clone());
    let mut pending_assistant =
        maho_ai::providers::faux::faux_assistant_message("pending new answer", Default::default());
    pending_assistant.usage.input = 200_000;
    pending_assistant.usage.total_tokens = 200_000;
    pending_assistant.stop_reason = StopReason::Error;
    pending_assistant.error_message = Some("prompt is too long".into());
    let pending_assistant = AgentMessage::from(maho_ai::types::Message::Assistant(
        std::sync::Arc::new(pending_assistant),
    ));
    session
        .process_agent_event(
            maho_agent::types::AgentEvent::MessageStart {
                message: pending_assistant.clone(),
                streaming: None,
            },
            maho_ai::utils::abort::AbortController::new().signal(),
        )
        .await;
    let mut pending_messages = prior_messages.clone();
    pending_messages.push(pending_assistant);
    session.agent.set_messages(pending_messages);
    let pending_result = session.finish_provider_turn().await;
    assert!(
        pending_result.is_err() || lock(&retries).len() > 1,
        "unpersisted assistant is not the old branch assistant"
    );
}

#[tokio::test]
async fn overflow_from_previous_model_does_not_compact_small_current_context() {
    let session = test_session();
    session.agent.set_model(test_model());
    let mut failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("prompt is too long".to_owned()),
            ..Default::default()
        },
    );
    failed.model = "previous-model".to_owned();
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"task","timestamp":0}))
    });
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::to_value(failed).expect("failure"))
    });
    session.rebuild_session_context().expect("context");
    session
        .finish_provider_turn()
        .await
        .expect("stale overflow ignored");
    assert_eq!(session.compaction_state().generation(), 0);
    assert_eq!(
        session
            .with_session_manager(|manager| manager.entries())
            .len(),
        2
    );
}

#[tokio::test]
async fn compaction_preserves_assistant_waiting_for_message_end_persistence() {
    let mut assistant = maho_ai::providers::faux::faux_assistant_message(
        "delayed assistant payload",
        Default::default(),
    );
    assistant.timestamp = 7;
    let session = retry_session(vec![assistant], 0);
    let first = session.with_session_manager_mut(|manager| {
        manager.append_message(
            serde_json::json!({"role":"user","content":"seed history","timestamp":0}),
        )
    });
    session.rebuild_session_context().expect("seed history");
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let entered = Arc::new(Mutex::new(Some(entered_tx)));
    let release = Arc::new(Mutex::new(Some(release_rx)));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:delay-persistence>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(maho_ext_api::EventKind::MessageEnd, vec![Arc::new(move |event, _| {
        let is_assistant = matches!(event, maho_ext_api::ExtensionEvent::MessageEnd { message } if message.as_assistant().is_some());
        let signals = if is_assistant { lock(&entered).take().zip(lock(&release).take()) } else { None };
        Box::pin(async move {
            if let Some((entered, release)) = signals {
                entered.send(()).expect("hook observer");
                release.await.expect("release hook");
            }
            Ok(maho_ext_api::EventResult::None)
        })
    })]);
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let (prompted, (applied, reapplied, retained)) =
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                session.prompt("produce delayed assistant", Default::default()),
                async {
                    entered_rx.await.expect("message end entered");
                    let applied = session.apply_compaction(
                        &crate::compaction::compaction::CompactionResult {
                            summary: "digest".into(),
                            first_kept_entry_id: first["id"].as_str().expect("entry").into(),
                            tokens_before: 42,
                            estimated_tokens_after: None,
                            usage: None,
                            details: None,
                        },
                    );
                    let reapplied = session.apply_compaction(
                        &crate::compaction::compaction::CompactionResult {
                            summary: "second digest".into(),
                            first_kept_entry_id: first["id"].as_str().expect("entry").into(),
                            tokens_before: 42,
                            estimated_tokens_after: None,
                            usage: None,
                            details: None,
                        },
                    );
                    let retained = session
                        .messages()
                        .iter()
                        .filter(|message| message.as_assistant().is_some())
                        .count();
                    release_tx.send(()).expect("release pending persistence");
                    (applied, reapplied, retained)
                }
            )
        })
        .await
        .expect("bounded persistence");
    applied.expect("compaction");
    reapplied.expect("repeated compaction");
    prompted.expect("prompt completion");
    assert_eq!(retained, 1, "pending assistant remains in runtime context");
    let branch = session.with_session_manager(|manager| manager.current_branch());
    let compacted = branch
        .iter()
        .rposition(|entry| entry["type"] == "compaction")
        .expect("compaction entry");
    let assistants: Vec<_> = branch
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry["message"]["role"] == "assistant")
        .collect();
    assert_eq!(assistants.len(), 1);
    assert!(assistants[0].0 > compacted);
    assert_eq!(assistants[0].1["message"]["timestamp"], 7);
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("delayed assistant payload")
    );
    assert!(session.state().messages_awaiting_persistence.is_empty());
}

#[tokio::test]
async fn refused_message_end_is_reported_once_and_removed_on_next_prompt() {
    use maho_ai::providers::faux::faux_assistant_message;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    let session = retry_session(
        ["durable reply", "refused reply", "next reply"]
            .map(|text| faux_assistant_message(text, Default::default()))
            .into(),
        0,
    );
    session.with_session_manager_mut(|manager| {
        *manager = SessionManager::create(root, Some(root), None);
    });
    let bounded = |text| {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            session.prompt(text, Default::default()),
        )
    };
    bounded("durable input").await.unwrap().unwrap();
    let committed = session.messages();
    let revision = session.message_revision();
    let path = PathBuf::from(session.session_file().unwrap());
    let saved = dir.path().join("saved.jsonl");
    std::fs::rename(&path, &saved).unwrap();
    std::fs::create_dir(&path).unwrap();
    let failure = bounded("refused input").await.unwrap().unwrap_err();
    let before_next = session.messages();
    assert_eq!(before_next.len(), committed.len() + 2);
    assert_eq!(session.message_revision(), revision + 2);
    let refused = &before_next[committed.len()..];
    {
        let mut failures = lock(&session.transcript_write_failures);
        assert_eq!(failures.refusal(&refused[0]).unwrap().error, failure);
        assert!(failures.refusal(&refused[1]).is_some());
        assert!(failures.take_report().is_none());
    }
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&saved, &path).unwrap();
    bounded("next input").await.unwrap().unwrap();
    let next = session.messages();
    assert!(next.starts_with(&committed));
    assert!(refused.iter().all(|message| !next.contains(message)));
}

#[tokio::test]
async fn dropped_message_end_releases_pending_persistence_owner() {
    use std::{future::Future, task::Poll};
    let session = retry_session(Vec::new(), 0);
    let first = session.with_session_manager_mut(|manager| {
        manager.append_message(
            serde_json::json!({"role":"user","content":"seed history","timestamp":0}),
        )
    });
    session.rebuild_session_context().expect("history");
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:cancel-persistence>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::MessageEnd,
        vec![Arc::new(|_, _| Box::pin(std::future::pending()))],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let assistant =
        maho_ai::providers::faux::faux_assistant_message("abandoned payload", Default::default());
    let mut event = Box::pin(session.process_agent_event(
        maho_agent::types::AgentEvent::MessageEnd {
            message: AgentMessage::from(maho_ai::types::Message::Assistant(std::sync::Arc::new(
                assistant,
            ))),
        },
        maho_ai::utils::abort::AbortController::new().signal(),
    ));
    std::future::poll_fn(|cx| {
        assert!(event.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert_eq!(session.state().messages_awaiting_persistence.len(), 1);
    drop(event);
    assert!(session.state().messages_awaiting_persistence.is_empty());
    session
        .apply_compaction(&crate::compaction::compaction::CompactionResult {
            summary: "digest".into(),
            first_kept_entry_id: first["id"].as_str().expect("entry").into(),
            tokens_before: 42,
            estimated_tokens_after: None,
            usage: None,
            details: None,
        })
        .expect("later compaction");
    assert!(
        session
            .messages()
            .iter()
            .all(|message| message.as_assistant().is_none())
    );
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .iter()
            .all(|entry| entry["message"]["role"] != "assistant")
    );
}

/// senpi#8708: an extension that holds a turn past the quit budget keeps a finished message end queued behind it.
/// The quit persists that end before shutdown, once, and the queued processing that resumes later delivers it
/// without a second entry.
#[tokio::test]
async fn quit_persists_a_held_message_end_once_and_its_resume_writes_no_second_entry() {
    use std::task::Poll;
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_str().expect("root");
    let session = retry_session(Vec::new(), 0);
    session.with_session_manager_mut(|manager| {
        *manager = SessionManager::create(root, Some(root), None);
    });
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered = Arc::new(Mutex::new(Some(entered_tx)));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:quit-held-message-end>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::MessageEnd,
        vec![Arc::new(move |_, _| {
            let holds = lock(&entered).take();
            Box::pin(async move {
                match holds {
                    // Holds the end the way an extension holding the turn past the quit budget does.
                    Some(entered) => {
                        let _ = entered.send(());
                        std::future::pending::<()>().await;
                        unreachable!("the held end never settles")
                    }
                    None => Ok(maho_ext_api::EventResult::None),
                }
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let assistant =
        maho_ai::providers::faux::faux_assistant_message("finished payload", Default::default());
    let ended = AgentMessage::from(maho_ai::types::Message::Assistant(Arc::new(assistant)));
    let mut event = Box::pin(session.process_agent_event(
        maho_agent::types::AgentEvent::MessageEnd {
            message: ended.clone(),
        },
        maho_ai::utils::abort::AbortController::new().signal(),
    ));
    // The handler holds the end: it is queued, and nothing is persisted yet.
    std::future::poll_fn(|cx| {
        assert!(event.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    entered_rx.await.expect("handler entered");
    assert_eq!(session.state().messages_awaiting_persistence.len(), 1);
    let persisted_assistants = || {
        session
            .with_session_manager(|manager| manager.entries())
            .iter()
            .filter(|entry| entry["message"]["role"] == "assistant")
            .count()
    };
    assert_eq!(persisted_assistants(), 0);
    // The quit persists it once before shutdown.
    session.persist_pending_message_ends();
    assert_eq!(persisted_assistants(), 1);
    // The held processing is abandoned with the exit; the same end delivered again is marked persisted, so its
    // processing delivers it without writing a second entry.
    drop(event);
    session
        .process_agent_event(
            maho_agent::types::AgentEvent::MessageEnd { message: ended },
            maho_ai::utils::abort::AbortController::new().signal(),
        )
        .await;
    assert_eq!(persisted_assistants(), 1);
}

#[tokio::test]
async fn first_successful_assistant_after_compaction_is_usage_exempt() {
    let mut completed = maho_ai::providers::faux::faux_assistant_message(
        "completed after digest",
        Default::default(),
    );
    completed.usage.input = 200_000;
    completed.usage.total_tokens = 200_000;
    let session = retry_session(Vec::new(), 0);
    session.agent.set_stream_function(Arc::new(move |_, _, _| {
        let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        stream.push(maho_ai::types::AssistantMessageEvent::Start {
            partial: completed.clone(),
        });
        stream.push(maho_ai::types::AssistantMessageEvent::Done {
            reason: maho_ai::types::DoneReason::Stop,
            message: completed.clone(),
        });
        stream
    }));
    session.with_settings_manager_mut(|manager| manager.apply_overrides(&Map::from_iter([
        ("compaction".into(), serde_json::json!({"keepRecentTokens":1,"reserveTokens":0,"reserveScalingEnabled":false})),
    ])));
    for text in ["old task".repeat(200), "recent task".repeat(200)] {
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({"role":"user","content":text,"timestamp":0}))
        });
    }
    session.rebuild_session_context().expect("history");
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let captured = calls.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:usage-exemption>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(move |event, _| {
            captured.fetch_add(1, Ordering::SeqCst);
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(maho_ext_api::CompactionResult {
                            summary: "digest".into(),
                            first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                            tokens_before: event.preparation.tokens_before,
                            details: None,
                        }),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session.compact(None).await.expect("manual compaction");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("next task", Default::default()),
    )
    .await
    .expect("bounded provider turn")
    .expect("successful turn");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "first new successful assistant is exempt"
    );
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("completed after digest")
    );
    assert_eq!(
        session
            .messages()
            .iter()
            .rev()
            .find_map(AgentMessage::as_assistant)
            .expect("delivered assistant")
            .usage
            .input,
        200_000
    );
    assert!(!session.agent.has_queued_messages());
    session
        .finish_provider_turn()
        .await
        .expect("same assistant resampled");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    session
        .revalidate_scheduled_continuation_admission()
        .await
        .expect("exempt continuation admission");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "admission preserves the consumed exemption"
    );
    let identical = session
        .messages()
        .iter()
        .rev()
        .find_map(AgentMessage::as_assistant)
        .cloned()
        .expect("assistant");
    session.agent.set_stream_function(Arc::new(|_, _, _| {
        let response = maho_ai::providers::faux::faux_assistant_message(
            "zero usage followup",
            Default::default(),
        );
        let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        stream.push(maho_ai::types::AssistantMessageEvent::Start {
            partial: response.clone(),
        });
        stream.push(maho_ai::types::AssistantMessageEvent::Done {
            reason: maho_ai::types::DoneReason::Stop,
            message: response,
        });
        stream
    }));
    session
        .follow_up("zero usage task", None, Default::default())
        .await
        .expect("followup");
    session
        .agent
        .continue_with_queued_messages(Default::default())
        .await
        .expect("continuation admitted");
    session
        .finish_provider_turn()
        .await
        .expect("zero usage continuation");
    assert_eq!(
        session.get_last_assistant_text().as_deref(),
        Some("zero usage followup")
    );
    assert_eq!(
        session
            .messages()
            .iter()
            .rev()
            .find_map(AgentMessage::as_assistant)
            .expect("zero usage assistant")
            .usage
            .total_tokens,
        0
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "actual pinned stream recompacts after zero usage"
    );
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::to_value(identical).expect("identical contents"))
    });
    session
        .rebuild_session_context()
        .expect("distinct persisted assistant");
    session
        .finish_provider_turn()
        .await
        .expect("distinct assistant checked");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "equal contents do not share the exemption"
    );
}

#[tokio::test]
async fn pending_post_compaction_prompt_defers_agent_queue_ownership() {
    use std::{future::Future, task::Poll};
    let session = retry_session(Vec::new(), 0);
    let first = session.with_session_manager_mut(|manager| {
        manager
            .append_message(serde_json::json!({"role":"user","content":"old task","timestamp":0}))
    });
    session.with_session_manager_mut(|manager| {
        manager.append_message(
            serde_json::json!({"role":"user","content":"recent task","timestamp":0}),
        )
    });
    session.rebuild_session_context().expect("history");
    session
        .apply_compaction(&crate::compaction::compaction::CompactionResult {
            summary: "digest".into(),
            first_kept_entry_id: first["id"].as_str().expect("entry").into(),
            tokens_before: 10,
            estimated_tokens_after: None,
            usage: None,
            details: None,
        })
        .expect("compaction");
    let admission = session.prompt_admission.lock().await;
    let mut prompt = Box::pin(session.prompt("pending turn", Default::default()));
    std::future::poll_fn(|cx| {
        assert!(prompt.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    session
        .steer("later steering", None, Default::default())
        .await
        .expect("steering");
    session
        .follow_up("later followup", None, Default::default())
        .await
        .expect("followup");
    assert_eq!(session.get_steering_messages(), ["later steering"]);
    assert_eq!(session.get_follow_up_messages(), ["later followup"]);
    let mut queued_prompt = Box::pin(session.prompt(
        "explicit followup",
        PromptOptions {
            streaming_behavior: Some(StreamingBehavior::FollowUp),
            ..Default::default()
        },
    ));
    let queued = std::future::poll_fn(|cx| Poll::Ready(queued_prompt.as_mut().poll(cx))).await;
    drop(queued_prompt);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:reject-pending-input>",
        session.cwd().into(),
        Default::default(),
    );
    let input_calls = Arc::new(AtomicU64::new(0));
    let observed_calls = input_calls.clone();
    extension.handlers.insert(
        maho_ext_api::EventKind::Input,
        vec![Arc::new(move |event, _| {
            observed_calls.fetch_add(1, Ordering::SeqCst);
            *event = maho_ext_api::ExtensionEvent::AgentStart;
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let (sent, received) = tokio::sync::oneshot::channel();
    let sent = Arc::new(Mutex::new(Some(sent)));
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::ContinuationError { .. })
            && let Some(sent) = lock(&sent).take()
        {
            sent.send(()).expect("error observer");
        }
    }));
    maho_ext_api::ExtensionActions::send_user_message(
        &SessionExtensionActions(Arc::downgrade(&session.inner)),
        maho_ext_api::UserMessageContent::Text("raw rejected input".into()),
        maho_ext_api::SendUserMessageOptions {
            deliver_as: Some(StreamingBehavior::FollowUp),
            ..Default::default()
        },
    )
    .expect("extension input");
    tokio::time::timeout(std::time::Duration::from_secs(5), received)
        .await
        .expect("bounded rejection")
        .expect("rejection event");
    assert_eq!(
        session.get_follow_up_messages(),
        ["later followup", "explicit followup", "raw rejected input"]
    );
    assert_eq!(
        input_calls.load(Ordering::SeqCst),
        1,
        "fallback retains raw input without re-running hooks"
    );
    let agent_owned = session.agent.has_queued_messages();
    drop(prompt);
    drop(admission);
    session.clear_queue(false);
    assert!(
        matches!(queued, Poll::Ready(Ok(PromptDisposition::Queued))),
        "explicit queue mode must not wait for pending prompt"
    );
    assert!(
        !agent_owned,
        "pending post-compaction inputs belong to the session until checked"
    );
    assert!(!session.state().prompt_start_pending);
    assert!(!session.work_barrier.has_active_work());
    assert!(!session.agent.has_queued_messages());
}

#[tokio::test]
async fn deferred_post_compaction_inputs_deliver_once_after_first_response() {
    use std::{future::Future, task::Poll};
    for (clear_before_release, failed_first) in [(false, false), (true, false), (false, true)] {
        let mut responses: Vec<_> = ["initial response", "steering response", "followup response"]
            .into_iter()
            .map(|text| maho_ai::providers::faux::faux_assistant_message(text, Default::default()))
            .collect();
        if failed_first {
            responses[0].stop_reason = StopReason::Error;
            responses[0].error_message = Some("invalid fixture request".into());
        }
        let session = retry_session(responses, 0);
        let first = session.with_session_manager_mut(|manager| {
            manager.append_message(
                serde_json::json!({"role":"user","content":"old task","timestamp":0}),
            )
        });
        session.with_session_manager_mut(|manager| {
            manager.append_message(
                serde_json::json!({"role":"user","content":"recent task","timestamp":0}),
            )
        });
        session.rebuild_session_context().expect("history");
        session
            .apply_compaction(&crate::compaction::compaction::CompactionResult {
                summary: "digest".into(),
                first_kept_entry_id: first["id"].as_str().expect("entry").into(),
                tokens_before: 10,
                estimated_tokens_after: None,
                usage: None,
                details: None,
            })
            .expect("compaction");
        let admission = session.prompt_admission.lock().await;
        let mut prompt = Box::pin(session.prompt("pending turn", Default::default()));
        std::future::poll_fn(|cx| {
            assert!(prompt.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        session
            .steer("later steering", None, Default::default())
            .await
            .expect("steering");
        session
            .follow_up("later followup", None, Default::default())
            .await
            .expect("followup");
        assert!(!session.agent.has_queued_messages());
        if clear_before_release {
            let cleared = session.clear_queue(false);
            assert_eq!(cleared.steering, ["later steering"]);
            assert_eq!(cleared.follow_up, ["later followup"]);
        }
        drop(admission);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), prompt)
                .await
                .expect("bounded delivery")
                .expect("prompt"),
            PromptDisposition::Started
        );
        assert_eq!(
            session.get_last_assistant_text().as_deref(),
            Some(if clear_before_release {
                "initial response"
            } else {
                "followup response"
            })
        );
        let persisted = session.with_session_manager(|manager| manager.entries());
        for text in ["pending turn", "later steering", "later followup"] {
            assert_eq!(
                persisted
                    .iter()
                    .filter(|entry| entry["message"]["role"] == "user"
                        && entry["message"]["content"][0]["text"] == text)
                    .count(),
                usize::from(!clear_before_release || text == "pending turn"),
                "{text}"
            );
        }
        assert_eq!(session.pending_message_count(), 0);
        assert!(!session.agent.has_queued_messages());
        assert!(!session.state().prompt_start_pending);
        assert!(!session.work_barrier.has_active_work());
    }
}

#[tokio::test]
async fn provider_overflow_recovers_when_proactive_compaction_is_disabled() {
    let failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("prompt is too long".to_owned()),
            ..Default::default()
        },
    );
    let session = retry_session(
        vec![
            failed,
            maho_ai::providers::faux::faux_assistant_message("recovered", Default::default()),
        ],
        0,
    );
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"enabled":false,"keepRecentTokens":1}),
        )]))
    });
    session.with_session_manager_mut(|manager| {
        manager.append_message(
            serde_json::json!({"role":"user","content":"previous task","timestamp":0}),
        )
    });
    session.rebuild_session_context().expect("context");
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:overflow-recovery>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            assert_eq!(event.reason, maho_ext_api::CompactionReason::Overflow);
            let result = maho_ext_api::CompactionResult {
                summary: "digest".to_owned(),
                first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                tokens_before: event.preparation.tokens_before,
                details: None,
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(result),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("current task", Default::default()),
    )
    .await
    .expect("bounded recovery")
    .expect("prompt");
    assert_eq!(
        session
            .messages()
            .last()
            .and_then(AgentMessage::as_assistant)
            .expect("assistant")
            .stop_reason,
        StopReason::Stop
    );
    assert_eq!(session.compaction_state().status(), "completed");
}

/// senpi#8308: a first overflow rung whose summary would itself overflow climbs to the rung that keeps
/// nothing, within the same rung bound, instead of failing the turn.
#[tokio::test]
async fn an_overflow_rung_that_would_overflow_again_climbs_to_the_keep_nothing_rung() {
    let failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("prompt is too long".to_owned()),
            ..Default::default()
        },
    );
    let session = retry_session(
        vec![
            failed,
            maho_ai::providers::faux::faux_assistant_message("recovered", Default::default()),
        ],
        0,
    );
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"enabled":false,"keepRecentTokens":1}),
        )]))
    });
    session.with_session_manager_mut(|manager| {
        manager.append_message(
            serde_json::json!({"role":"user","content":"previous task","timestamp":0}),
        )
    });
    session.rebuild_session_context().expect("context");
    let window = session.model().context_window as usize;
    let kept_budgets = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let recorded = Arc::clone(&kept_budgets);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:overflow-climb>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(move |event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            let keep = event.preparation.settings.keep_recent_tokens;
            recorded.lock().expect("budgets").push(keep);
            let summary = if keep == 0 {
                "digest".to_owned()
            } else {
                "x".repeat(window * 5)
            };
            let result = maho_ext_api::CompactionResult {
                summary,
                first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                tokens_before: event.preparation.tokens_before,
                details: None,
            };
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(result),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("current task", Default::default()),
    )
    .await
    .expect("bounded recovery")
    .expect("prompt");
    let budgets = kept_budgets.lock().expect("budgets").clone();
    assert_eq!(
        budgets.len(),
        2,
        "the first rung was rejected and the second ran: {budgets:?}"
    );
    assert!(budgets[0] > 0, "the first rung keeps the configured tail");
    assert_eq!(budgets[1], 0, "the second rung keeps nothing");
    assert_eq!(
        session
            .messages()
            .last()
            .and_then(AgentMessage::as_assistant)
            .expect("assistant")
            .stop_reason,
        StopReason::Stop
    );
}

/// senpi#8071 "performs zero automatic compaction and zero retry attempts on a FixedOverheadOverflowError":
/// the fixed overhead cannot be compacted away, so the turn ends instead of looping. The refusal also
/// carries the provider's context-window phrase, so only the fixed-overhead classifier keeps it out
/// of the compact-and-retry loop.
#[tokio::test]
async fn fixed_overhead_overflow_neither_compacts_nor_retries() {
    let failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("senpi:no-turn-retry:Fixed request overhead (system prompt ~40000 tokens + tool schemas ~200000 tokens = about 240000 tokens) exceeds the model's context window (200000 tokens); compaction cannot reduce it. Disable unused tools or connectors, reduce the system prompt, or switch to a model with a larger context window.".to_owned()),
            ..Default::default()
        },
    );
    let session = retry_session(vec![failed], 2);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"enabled":true,"keepRecentTokens":1,"reserveTokens":0}),
        )]))
    });
    let counts = Arc::new(Mutex::new((0usize, 0usize)));
    let captured = counts.clone();
    let _subscription = session.subscribe(Arc::new(move |event| match event {
        AgentSessionEvent::CompactionStart { .. } => lock(&captured).0 += 1,
        AgentSessionEvent::AutoRetryStart { .. } => lock(&captured).1 += 1,
        _ => {}
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("hello", Default::default()),
    )
    .await
    .expect("bounded turn")
    .expect("prompt");
    assert_eq!(*lock(&counts), (0, 0));
    let messages = session.messages();
    let final_error = messages
        .iter()
        .find_map(|message| {
            message.as_assistant().filter(|assistant| {
                assistant
                    .error_message
                    .as_deref()
                    .is_some_and(|error| error.contains("Fixed request overhead"))
            })
        })
        .expect("the turn ends with the stated cause");
    assert_eq!(final_error.stop_reason, StopReason::Error);
}

#[tokio::test]
async fn rejected_overflow_recovery_retains_deferred_followup_in_agent_queue() {
    use std::{future::Future, task::Poll};
    let failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("prompt is too long".into()),
            ..Default::default()
        },
    );
    let session = retry_session(vec![failed], 0);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".into(),
            serde_json::json!({"keepRecentTokens":1,"reserveTokens":0}),
        )]))
    });
    let first = session.with_session_manager_mut(|manager| {
        manager
            .append_message(serde_json::json!({"role":"user","content":"old task","timestamp":0}))
    });
    session.with_session_manager_mut(|manager| {
        manager.append_message(
            serde_json::json!({"role":"user","content":"recent task","timestamp":0}),
        )
    });
    session.rebuild_session_context().expect("history");
    session
        .apply_compaction(&crate::compaction::compaction::CompactionResult {
            summary: "digest".into(),
            first_kept_entry_id: first["id"].as_str().expect("entry").into(),
            tokens_before: 10,
            estimated_tokens_after: None,
            usage: None,
            details: None,
        })
        .expect("compaction");
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let weak = Arc::downgrade(&session.inner);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:reject-deferred-overflow>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(move |_, _| {
            let session = AgentSession {
                inner: weak.upgrade().expect("session"),
            };
            lock(&captured).push(session.agent.has_queued_messages());
            Box::pin(async {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        cancel: Some(true),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let admission = session.prompt_admission.lock().await;
    let mut prompt = Box::pin(session.prompt("current task", Default::default()));
    std::future::poll_fn(|cx| {
        assert!(prompt.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    session
        .follow_up("retained input", None, Default::default())
        .await
        .expect("followup");
    assert!(!session.agent.has_queued_messages());
    drop(admission);
    tokio::time::timeout(std::time::Duration::from_secs(5), prompt)
        .await
        .expect("bounded rejection")
        .expect_err("rejected compaction");
    let queued = session.get_follow_up_messages();
    let agent_owned = session.agent.has_queued_messages();
    session.clear_queue(false);
    assert_eq!(
        *lock(&observed),
        [true],
        "overflow transfers queue before recovery hook"
    );
    assert_eq!(queued, ["retained input"]);
    assert!(agent_owned);
    assert!(!session.state().prompt_start_pending);
}

#[tokio::test]
async fn transient_failures_exhaust_bounded_retry_budget() {
    let failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("overloaded_error".to_owned()),
            ..Default::default()
        },
    );
    let session = retry_session(vec![failed.clone(), failed.clone(), failed], 2);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("input", Default::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("prompt");
    assert!(!session.is_retrying());
    assert_eq!(
        session.with_session_manager(|manager| conversation_entries(manager.entries()).len()),
        4
    );
    let branch =
        session.with_session_manager(|manager| conversation_entries(manager.current_branch()));
    assert_eq!(branch.len(), 2);
    assert_eq!(branch[0]["message"]["role"], "user");
    assert_eq!(branch[1]["message"]["stopReason"], "error");
    assert_eq!(session.messages().len(), 2);
}

#[tokio::test]
async fn non_retryable_failure_after_retry_ends_the_retry() {
    let options = |error: &str| maho_ai::providers::faux::FauxAssistantMessageOptions {
        stop_reason: Some(StopReason::Error),
        error_message: Some(error.to_owned()),
        ..Default::default()
    };
    let session = retry_session(
        vec![
            maho_ai::providers::faux::faux_assistant_message("", options("overloaded_error")),
            maho_ai::providers::faux::faux_assistant_message("", options("Permission denied")),
        ],
        3,
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::AutoRetryEnd { .. }) {
            lock(&observed).push(event.clone());
        }
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("input", Default::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("prompt");
    assert!(matches!(
        lock(&events).as_slice(),
        [AgentSessionEvent::AutoRetryEnd { success: false, attempt: 1, final_error: Some(error) }]
            if error == "Permission denied"
    ));
    assert!(!session.is_retrying());
}

#[tokio::test]
async fn retry_admission_rejection_stops_before_second_provider_request() {
    let failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("overloaded_error".to_owned()),
            ..Default::default()
        },
    );
    let session = retry_session(vec![failed], 2);
    let captured = session.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::AutoRetryStart { .. }) {
            let mut model = captured.model();
            model.context_window = 128;
            captured.agent.set_model(model);
        }
        if matches!(event, AgentSessionEvent::AutoRetryEnd { .. }) {
            lock(&observed).push(event.clone());
        }
    }));
    session.with_settings_manager_mut(|manager| manager.apply_overrides(&Map::from_iter([
        ("compaction".to_owned(), serde_json::json!({"reserveTokens":0,"reserveScalingEnabled":false,"keepRecentTokens":1})),
    ])));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:retry-admission>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(|event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("preparation");
            };
            assert_eq!(event.reason, maho_ext_api::CompactionReason::Threshold);
            Box::pin(async {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        cancel: Some(true),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session.with_session_manager_mut(|manager| {
        manager.append_message(
            serde_json::json!({"role":"user","content":"old context ".repeat(100),"timestamp":0}),
        )
    });
    session.rebuild_session_context().expect("context");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("next", Default::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("blocked retry settles");
    assert_eq!(
        session
            .with_session_manager(|manager| manager.entries())
            .iter()
            .filter(|entry| entry["message"]["role"] == "assistant")
            .count(),
        1
    );
    assert!(
        matches!(&lock(&events)[0], AgentSessionEvent::AutoRetryEnd { success: false, attempt: 1, final_error: Some(error) }
        if error == "Context remains above the compaction threshold because compaction did not complete")
    );
    assert!(!session.is_retrying());
}

#[tokio::test]
async fn abort_retry_cancels_backoff_before_another_request() {
    let failed = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("overloaded_error".to_owned()),
            ..Default::default()
        },
    );
    let session = retry_session(vec![failed], 2);
    let cancelling = session.clone();
    let terminals = Arc::new(Mutex::new(Vec::new()));
    let captured = terminals.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::AutoRetryStart { .. }) {
            cancelling.abort_retry();
        }
        if matches!(
            event,
            AgentSessionEvent::AgentSettled | AgentSessionEvent::AutoRetryEnd { .. }
        ) {
            lock(&captured).push(event.clone());
        }
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("input", Default::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("prompt");
    assert!(!session.is_retrying());
    assert_eq!(
        session.with_session_manager(|manager| conversation_entries(manager.entries()).len()),
        2
    );
    let terminals = lock(&terminals);
    assert_eq!(terminals.len(), 2);
    assert!(matches!(terminals[0], AgentSessionEvent::AgentSettled));
    assert!(matches!(
        terminals[1],
        AgentSessionEvent::AutoRetryEnd { success: false, .. }
    ));
}

#[tokio::test]
async fn model_switch_persists_only_after_admission() {
    let session = keyed_test_session();
    let mut model = test_model();
    model.id = "second".to_owned();
    session.set_session_model(model).await.expect("switch");
    assert_eq!(session.model().id, "second");
    assert_eq!(
        session.with_session_manager(|manager| manager.entries()[0]["type"].clone()),
        "model_change"
    );
    assert!(
        session
            .with_settings_manager(|manager| manager.get_string("defaultModel"))
            .is_none()
    );
}

#[tokio::test]
async fn fallback_reduction_retains_selected_branch_not_abandoned_tail() {
    let session = test_session_with_stream_function(false);
    let mut primary = test_model();
    primary.context_window = 1_000_000;
    session.agent.set_model(primary);
    let selected = session.with_session_manager_mut(|manager| {
        let root = manager.append_message(serde_json::json!({"role":"user","content":"root","timestamp":0}));
        for _ in 0..20 {
            manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"selected".repeat(5000)}],"timestamp":0}));
        }
        let selected = manager.leaf_id().expect("selected leaf").to_owned();
        manager.set_leaf(root["id"].as_str()).expect("leaf");
        manager.append_message(serde_json::json!({"role":"user","content":"abandoned","timestamp":1}));
        selected
    });
    session
        .with_session_manager_mut(|manager| manager.set_leaf(Some(&selected)))
        .expect("leaf");
    session.rebuild_session_context().expect("selected context");
    session.with_session_manager_mut(|manager| {
        let root = manager
            .entries()
            .into_iter()
            .find(|entry| entry["type"] == "message")
            .expect("root");
        let selected = manager.leaf_id().expect("selected context leaf").to_owned();
        manager.set_leaf(root["id"].as_str()).expect("leaf");
        manager.append_custom("abandoned-metadata", None);
        manager.set_leaf(Some(&selected)).expect("leaf");
    });
    let mut target = test_model();
    target.id = "fallback-small".to_owned();
    let measured = session
        .with_session_manager(|manager| manager.current_context())
        .messages
        .iter()
        .map(crate::compaction::compaction::estimate_tokens)
        .sum();
    let reduced = session
        .reduce_for_switch_target(
            &target,
            crate::agent_session::SwitchFitCharge {
                downswitch: true,
                live_context_tokens: measured,
                token_scale: None,
            },
        )
        .expect("fallback reduction");
    session
        .assert_model_usable(&target, reduced.live_context_tokens)
        .expect("reduced budget");
    let actual: u64 = session
        .with_session_manager(|manager| manager.current_context())
        .messages
        .iter()
        .map(crate::compaction::compaction::estimate_tokens)
        .sum();
    assert_eq!(actual, reduced.live_context_tokens);
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .iter()
            .any(|entry| entry["details"]["schema"] == "senpi.compaction.resume-slice.v1")
    );
    assert!(
        !session
            .messages()
            .iter()
            .any(|message| user_message_text(message) == "abandoned")
    );
    assert!(
        session
            .messages()
            .iter()
            .any(|message| user_message_text(message).starts_with("selected"))
    );
    assert_eq!(
        session
            .with_session_manager(|manager| manager.entries())
            .iter()
            .filter(|entry| entry["type"] == "message")
            .count(),
        22
    );
}

#[tokio::test]
async fn fallback_switch_reduces_context_without_losing_recorded_transcript() {
    let session = keyed_test_session();
    let mut primary = test_model();
    primary.context_window = 1_000_000;
    session.agent.set_model(primary);
    for _ in 0..20 {
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({
                "role":"user","content":[{"type":"text","text":"x".repeat(40_000)}],"timestamp":0
            }))
        });
    }
    session.rebuild_session_context().unwrap();
    let mut target = test_model();
    target.id = "fallback-small".to_owned();
    target.context_window = 128_000;
    let mut deps = SessionFallbackDeps(
        Arc::downgrade(&session.inner),
        crate::retry_fallback::log::FallbackLogger::new(
            std::path::Path::new(&session.agent_dir()),
            None,
        ),
    );
    crate::retry_fallback::controller::RetryFallbackDeps::switch_model(
        &mut deps,
        target.clone(),
        ModelThinkingLevel::Off,
        false,
    )
    .await
    .unwrap();
    assert_eq!(session.model().id, target.id);
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["type"] == "message")
            .count(),
        20
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry["details"]["schema"] == "senpi.compaction.resume-slice.v1")
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry["type"] == "model_change" && entry["reason"] == "fallback")
    );
    let live = session
        .with_session_manager(|manager| manager.current_context())
        .messages
        .iter()
        .map(crate::compaction::compaction::estimate_tokens)
        .sum();
    session.assert_model_usable(&target, live).unwrap();
}

#[tokio::test]
async fn empty_manual_compaction_emits_matched_terminal_events() {
    let session = test_session_with_stream_function(false);
    session.agent.set_model(test_model());
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let _subscription =
        session.subscribe(Arc::new(move |event| lock(&captured).push(event.clone())));
    assert!(session.compact(None).await.is_err());
    let events = lock(&events);
    let start = events
        .iter()
        .find_map(|event| match event {
            AgentSessionEvent::CompactionStart {
                reason: maho_ext_api::CompactionReason::Manual,
                request_id,
            } => request_id.clone(),
            _ => None,
        })
        .expect("start");
    assert!(events.iter().any(|event| matches!(event,
        AgentSessionEvent::CompactionEnd { reason: maho_ext_api::CompactionReason::Manual, request_id: Some(id),
            aborted: false, result: None, will_retry: false, accepted: Some(false), .. } if id == &start)));
    assert!(!session.is_compacting());
    assert!(
        session
            .with_session_manager(|manager| conversation_entries(manager.entries()))
            .is_empty()
    );
}

#[tokio::test]
async fn user_abort_joins_settling_boundary_and_is_delivered_once() {
    let session = test_session_with_stream_function(false);
    let boundary = session
        .state()
        .abort_provenance
        .begin_agent_end(Vec::new(), false, false);
    session.state().abort_provenance.end_agent_end(&boundary);
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let _subscription =
        session.subscribe(Arc::new(move |event| lock(&captured).push(event.clone())));
    tokio::time::timeout(std::time::Duration::from_secs(2), session.abort())
        .await
        .unwrap();
    assert!(lock(&events).is_empty());
    session.emit_late_user_abort().await;
    session.emit_late_user_abort().await;
    assert_eq!(
        lock(&events)
            .iter()
            .filter(|event| matches!(event, AgentSessionEvent::SessionAbort))
            .count(),
        1
    );
    session.state().abort_provenance.close_agent_end_boundary();
    assert!(
        !session
            .state()
            .abort_provenance
            .has_open_agent_end_boundary()
    );
}

#[tokio::test]
async fn settled_precedes_late_user_join_abort_and_inactive_settle_is_noop() {
    let session = test_session_with_stream_function(false);
    let boundary = session
        .state()
        .abort_provenance
        .begin_agent_end(Vec::new(), false, false);
    session.state().abort_provenance.end_agent_end(&boundary);
    assert!(
        session
            .state()
            .abort_provenance
            .join(maho_ext_api::AbortSource::User, false)
            .user_owned
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(
            event,
            AgentSessionEvent::AgentSettled | AgentSessionEvent::SessionAbort
        ) {
            lock(&captured).push(event.clone());
        }
    }));
    session.agent_run_active.store(true, Ordering::SeqCst);
    session.emit_agent_settled().await;
    session.emit_agent_settled().await;
    let events = lock(&events);
    assert_eq!(events.len(), 2);
    assert!(matches!(events[0], AgentSessionEvent::AgentSettled));
    assert!(matches!(events[1], AgentSessionEvent::SessionAbort));
}

#[tokio::test]
async fn impossible_model_switch_leaves_active_model_and_history_unchanged() {
    let session = test_session_with_stream_function(false);
    session.agent.set_model(test_model());
    let mut model = test_model();
    model.id = "tiny".to_owned();
    model.context_window = 4_096;
    let revision = session.message_revision();
    assert!(session.set_model(model).await.is_err());
    assert_eq!(session.message_revision(), revision);
    assert_eq!(session.model().id, "faux-1");
    // senpi `appendModelChangeRejected`: the rejection is the only durable record; no message is added.
    let kinds: Vec<String> = session
        .with_session_manager(|manager| manager.entries())
        .iter()
        .map(|entry| entry["type"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(kinds, ["model_change_rejected"]);
}

#[tokio::test]
async fn oversized_transcript_holds_repairable_switch_without_durable_change() {
    let session = keyed_test_session();
    session.agent.set_model(test_model());
    // With the 32768 reserve default overhead alone uses 45056 of the 64000 window, so the default
    // 20000 keep would exceed it; keep this case repairable by pinning the keep budget it assumes.
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"keepRecentTokens": 8000}),
        )]))
    });
    session
        .agent
        .set_messages(vec![make_user_message(&"x".repeat(200_000), None, None)]);
    let mut model = test_model();
    model.id = "smaller".to_owned();
    model.context_window = 64_000;
    let revision = session.message_revision();
    session.set_model(model).await.expect("held switch");
    assert_eq!(session.message_revision(), revision);
    assert_eq!(session.model().id, "faux-1");
    assert_eq!(
        session.pending_model_switch().expect("pending").model.id,
        "smaller"
    );
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .is_empty()
    );
}

#[tokio::test]
async fn equal_window_switch_accounts_for_smaller_usable_context() {
    let session = keyed_test_session();
    session.agent.set_model(test_model());
    let (budget, _) = session
        .model_budget(&session.model(), 0, false)
        .expect("budget");
    let available = budget.context_window - budget.required_tokens;
    session.agent.set_messages(vec![make_user_message(
        &"x".repeat((available * 4 - 8_000) as usize),
        None,
        None,
    )]);
    let mut model = test_model();
    model.id = "same-window-larger-output".to_owned();
    model.max_tokens += 8_000;
    session.set_session_model(model).await.expect("held switch");
    assert_eq!(session.model().id, "faux-1");
    assert_eq!(
        session.pending_model_switch().expect("pending").model.id,
        "same-window-larger-output"
    );
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .is_empty()
    );
}

#[test]
fn compaction_application_rebuilds_only_summary_and_retained_suffix() {
    let session = test_session();
    session.agent.set_model(test_model());
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"old","timestamp":0}))
    });
    let retained = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"recent","timestamp":1}))
    });
    session
        .apply_compaction(&crate::compaction::compaction::CompactionResult {
            summary: "summary".to_owned(),
            first_kept_entry_id: retained["id"].as_str().expect("id").to_owned(),
            tokens_before: 100,
            estimated_tokens_after: None,
            usage: None,
            details: None,
        })
        .expect("apply");
    assert_eq!(session.messages().len(), 3);
    assert_eq!(user_message_text(&session.messages()[2]), "recent");
    assert_eq!(
        session.with_session_manager(|manager| {
            manager.entries().last().expect("entry")["type"].clone()
        }),
        "compaction"
    );
}

#[test]
fn compaction_retention_uses_selected_leaf_instead_of_last_appended_branch() {
    let session = test_session();
    session.agent.set_model(test_model());
    let selected = session.with_session_manager_mut(|manager| {
        manager
            .append_message(serde_json::json!({"role":"user","content":"selected","timestamp":0}))
    });
    let abandoned = session.with_session_manager_mut(|manager| {
        manager
            .append_message(serde_json::json!({"role":"user","content":"abandoned","timestamp":1}))
    });
    session
        .with_session_manager_mut(|manager| manager.set_leaf(selected["id"].as_str()))
        .expect("leaf");
    let result = crate::compaction::compaction::CompactionResult {
        summary: "summary".to_owned(),
        first_kept_entry_id: abandoned["id"].as_str().expect("abandoned").to_owned(),
        tokens_before: 100,
        estimated_tokens_after: None,
        usage: None,
        details: None,
    };
    assert_eq!(
        session.apply_compaction(&result).expect_err("off branch"),
        "Compaction first kept entry is not on the current branch"
    );
    assert_eq!(
        session
            .with_session_manager(|manager| manager.entries())
            .len(),
        2
    );
    let context = SessionContextManager::new(&session);
    assert_eq!(maho_ext_api::SessionManager::get_branch(&context).len(), 1);
    session
        .apply_compaction(&crate::compaction::compaction::CompactionResult {
            first_kept_entry_id: selected["id"].as_str().expect("selected").to_owned(),
            ..result
        })
        .expect("selected branch compaction");
    assert_eq!(user_message_text(&session.messages()[1]), "selected");
}

#[test]
fn oversized_compaction_is_rejected_without_mutating_history() {
    let session = test_session();
    session.agent.set_model(test_model());
    let retained = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"recent","timestamp":1}))
    });
    let revision = session.message_revision();
    let error = session
        .apply_compaction(&crate::compaction::compaction::CompactionResult {
            summary: "x".repeat(600_000),
            first_kept_entry_id: retained["id"].as_str().expect("id").to_owned(),
            tokens_before: 100,
            estimated_tokens_after: None,
            usage: None,
            details: None,
        })
        .expect_err("overflow rejected");
    assert_eq!(error, "Compaction rejected: summary-would-overflow");
    assert_eq!(session.message_revision(), revision);
    assert_eq!(
        session.with_session_manager(|manager| manager.entries().len()),
        1
    );
}

#[test]
fn invalid_compaction_retention_does_not_mutate_history() {
    let session = test_session();
    assert!(
        session
            .apply_compaction(&crate::compaction::compaction::CompactionResult {
                summary: "summary".to_owned(),
                first_kept_entry_id: "missing".to_owned(),
                tokens_before: 100,
                estimated_tokens_after: None,
                usage: None,
                details: None,
            })
            .is_err()
    );
    assert!(
        session
            .with_session_manager(|manager| manager.entries())
            .is_empty()
    );
}

#[tokio::test]
async fn editing_user_message_preserves_old_branch_and_rejects_stale_leaf() {
    let session = test_session();
    let entry = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"old","timestamp":0}))
    });
    let id = entry["id"].as_str().expect("id");
    assert!(
        session
            .edit_user_message(
                id,
                "changed",
                TreeNavigationOptions {
                    expected_leaf_id: Some("stale".to_owned()),
                    ..Default::default()
                }
            )
            .await
            .is_err()
    );
    let result = session
        .edit_user_message(id, "changed", Default::default())
        .await
        .expect("edit");
    assert!(result.entry_id.is_some());
    assert_eq!(
        session.with_session_manager(|manager| manager.entries().len()),
        2
    );
    assert_eq!(user_message_text(&session.messages()[0]), "changed");
    session
        .navigate_tree(
            id,
            TreeNavigationOptions {
                intent: Some(TreeNavigationIntent::Resume),
                ..Default::default()
            },
        )
        .await
        .expect("resume");
    assert_eq!(user_message_text(&session.messages()[0]), "old");
}

#[tokio::test]
async fn unchanged_message_edits_reject_stale_leaf_and_append_nothing() {
    let session = test_session();
    let user = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"same","timestamp":0}))
    });
    let assistant = maho_ai::providers::faux::faux_assistant_message("reply", Default::default());
    let reply = session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::to_value(&assistant).expect("message"))
    });
    let user_id = user["id"].as_str().expect("id");
    let reply_id = reply["id"].as_str().expect("id");
    let stale = TreeNavigationOptions {
        expected_leaf_id: Some("stale".to_owned()),
        ..Default::default()
    };
    assert!(
        session
            .edit_assistant_message(reply_id, "reply", stale.clone())
            .await
            .is_err()
    );
    assert!(
        session
            .edit_user_message(user_id, "same", stale)
            .await
            .is_err()
    );
    assert_eq!(
        session
            .edit_assistant_message(reply_id, "reply", Default::default())
            .await
            .expect("unchanged")
            .unchanged,
        Some(true)
    );
    assert_eq!(
        session
            .edit_user_message(user_id, "same", Default::default())
            .await
            .expect("unchanged")
            .unchanged,
        Some(true)
    );
    assert_eq!(
        session.with_session_manager(|manager| manager.entries().len()),
        2
    );
    assert_eq!(
        session.with_session_manager(|manager| manager.leaf_id().map(str::to_owned)),
        Some(reply_id.to_owned())
    );
}

/// senpi `onBeforeSessionReplace`: an in-place replacement runs the listener once, while the outgoing identity is
/// still current; a removed listener does not run.
#[tokio::test]
async fn before_session_replace_runs_once_per_replacement_on_the_outgoing_session() {
    let session = test_session();
    let id = session.session_id();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let weak = session.weak_accessor();
    let record = seen.clone();
    let listener = session.on_before_session_replace(Arc::new(move || {
        if let Some(session) = weak() {
            lock(&record).push(session.session_id());
        }
    }));
    assert!(session.new_session(None).await.expect("new"));
    assert_eq!(*lock(&seen), [id]);
    session.remove_before_session_replace(listener);
    assert!(session.new_session(None).await.expect("new"));
    assert_eq!(lock(&seen).len(), 1);
}

/// senpi `setAfterSessionSwap` (senpi#6484): an in-place replacement runs the hook once, with the next session already
/// current, and counts the replacement; a removed hook does not run.
#[tokio::test]
async fn after_session_swap_runs_once_per_replacement_on_the_incoming_session() {
    let session = test_session();
    let first = session.session_id();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let weak = session.weak_accessor();
    let record = seen.clone();
    session.set_after_session_swap(Some(Arc::new(move || {
        if let Some(session) = weak() {
            lock(&record).push(session.session_id());
        }
    })));
    assert_eq!(session.session_replacements(), 0);
    assert!(session.new_session(None).await.expect("new"));
    let second = session.session_id();
    assert_ne!(second, first);
    assert_eq!(*lock(&seen), [second]);
    assert_eq!(session.session_replacements(), 1);
    session.set_after_session_swap(None);
    assert!(session.new_session(None).await.expect("new"));
    assert_eq!(lock(&seen).len(), 1);
    assert_eq!(session.session_replacements(), 2);
}

#[tokio::test]
async fn new_session_clears_context_and_changes_identity() {
    let session = test_session();
    let id = session.session_id();
    session
        .agent
        .set_messages(vec![make_user_message("old", None, None)]);
    assert!(session.new_session(None).await.expect("new"));
    assert_ne!(session.session_id(), id);
    assert!(session.messages().is_empty());
}

/// `/new` starts a fresh branch, but the effort the user set must carry into it: senpi's
/// replacement runtime re-resolves the level for the new session, while an in-place replacement
/// here reuses the agent and would otherwise restore the empty branch's `off` default.
#[tokio::test]
async fn new_session_keeps_the_thinking_level_in_force() {
    let (session, models) = reasoning_faux_session(vec![("think-1", 128_000)]);
    session.set_session_thinking_level(ModelThinkingLevel::High);
    assert_eq!(session.thinking_level(), ModelThinkingLevel::High);

    assert!(session.new_session(None).await.expect("new"));

    assert_eq!(session.thinking_level(), ModelThinkingLevel::High);
    assert!(session.messages().is_empty());
    let entries = session.with_session_manager(|manager| {
        manager.current_branch_of_types(&["thinking_level_change"])
    });
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["thinkingLevel"], "high");
    assert_eq!(entries[0]["thinkingSelection"]["level"], "high");
    assert_eq!(entries[0]["provider"], models[0].provider.as_str());
    assert_eq!(entries[0]["modelId"], "think-1");
}

#[test]
fn enabled_hook_sources_preserve_scope_order_and_session_directory() {
    let session = test_session();
    let resource = |name: &str, scope, enabled| crate::package_manager::ResolvedResource {
        path: name.into(),
        enabled,
        metadata: crate::package_manager::PathMetadata {
            scope,
            base_dir: Some(session.cwd().to_owned()),
            ..Default::default()
        },
    };
    session.set_hook_source_paths(
        vec![
            resource("global.json", crate::source_info::SourceScope::User, true),
            resource(
                "project.json",
                crate::source_info::SourceScope::Project,
                true,
            ),
            resource("ignored.json", crate::source_info::SourceScope::User, false),
            resource("global.json", crate::source_info::SourceScope::User, true),
        ],
        vec!["extra.json".into(), "extra.json".into()],
    );
    let context = crate::sdk::extension_context::create(&session);
    let sources = context.get_loaded_hook_sources().expect("hook sources");
    assert_eq!(sources.global_hook_source_paths.len(), 1);
    assert_eq!(sources.project_hook_source_paths.len(), 1);
    assert_eq!(sources.pre_session_hook_source_paths.len(), 1);
    assert_eq!(
        context.session_manager.get_session_dir(),
        Some(session.with_session_manager(|manager| manager.session_dir().into()))
    );
}

#[test]
fn prompt_expansion_uses_template_arguments_and_can_be_disabled() {
    let session = test_session();
    session.set_prompt_resources(
        vec![crate::prompt_templates::PromptTemplate {
            name: "review".to_owned(),
            description: String::new(),
            argument_hint: None,
            requires_arguments: false,
            content: "review $1".to_owned(),
            source_info: crate::source_info::create_synthetic_source_info(
                "/tmp/review.md",
                crate::source_info::SyntheticSourceInfoOptions::default(),
            ),
            file_path: "/tmp/review.md".to_owned(),
        }],
        Vec::new(),
    );
    assert_eq!(
        session.expand_input("/review file", true).expect("expand"),
        "review file"
    );
    assert_eq!(
        session.expand_input("/review file", false).expect("raw"),
        "/review file"
    );
    session
        .state()
        .extension_commands
        .push(maho_ext_api::SlashCommandInfo {
            name: "extension".into(),
            description: Some("extension command".into()),
            argument_hint: Some("target".into()),
            source_info: None,
        });
    session.state().skills.push(crate::skills::Skill {
        name: "guide".into(),
        description: "guide skill".into(),
        file_path: "/tmp/guide/SKILL.md".into(),
        base_dir: "/tmp/guide".into(),
        source_info: crate::source_info::create_synthetic_source_info(
            "/tmp/guide/SKILL.md",
            crate::source_info::SyntheticSourceInfoOptions::default(),
        ),
        disable_model_invocation: true,
        provenance: None,
        allowed_set: None,
    });
    let commands = session.get_commands();
    assert_eq!(
        commands
            .iter()
            .map(|command| command.name.as_str())
            .collect::<Vec<_>>(),
        ["extension", "review", "skill:guide"]
    );
    assert_eq!(commands[0].argument_hint.as_deref(), Some("target"));
    assert_eq!(
        commands[1].source_info.as_ref().unwrap().path,
        "/tmp/review.md"
    );
    assert_eq!(
        commands[2].source_info.as_ref().unwrap().path,
        "/tmp/guide/SKILL.md"
    );
    let live = Arc::new(std::sync::Mutex::new(Vec::new()));
    let catalog = live.clone();
    session.state().extension_command_catalog =
        Some(Arc::new(move || catalog.lock().unwrap().clone()));
    live.lock().unwrap().push(maho_ext_api::SlashCommandInfo {
        name: "late".into(),
        description: None,
        argument_hint: None,
        source_info: None,
    });
    assert_eq!(
        session
            .get_commands()
            .iter()
            .map(|command| command.name.as_str())
            .collect::<Vec<_>>(),
        ["late", "review", "skill:guide"]
    );
}

#[test]
fn command_groups_keep_skill_names_raw_for_rpc_consumers() {
    let session = test_session();
    session.state().skills.push(crate::skills::Skill {
        name: "guide".into(),
        description: "guide skill".into(),
        file_path: "/tmp/guide/SKILL.md".into(),
        base_dir: "/tmp/guide".into(),
        source_info: crate::source_info::create_synthetic_source_info(
            "/tmp/guide/SKILL.md",
            Default::default(),
        ),
        disable_model_invocation: true,
        provenance: None,
        allowed_set: None,
    });
    let (_, _, skills) = session.command_groups();
    assert_eq!(
        skills
            .iter()
            .map(|command| command.name.as_str())
            .collect::<Vec<_>>(),
        ["guide"]
    );
    assert_eq!(
        session
            .get_commands()
            .iter()
            .map(|command| command.name.as_str())
            .collect::<Vec<_>>(),
        ["skill:guide"]
    );
}

#[tokio::test]
async fn loaded_skills_returns_the_session_snapshot_with_diagnostics() {
    let session = test_session();
    assert!(
        session.loaded_skills().is_none(),
        "no skill cache before a load"
    );
    session.set_prompt_resources_with_diagnostics(
        Vec::new(),
        vec![crate::skills::Skill {
            name: "demo".to_owned(),
            description: "demo skill".to_owned(),
            file_path: "/tmp/demo/SKILL.md".to_owned(),
            base_dir: "/tmp/demo".to_owned(),
            source_info: crate::source_info::create_synthetic_source_info(
                "/tmp/demo/SKILL.md",
                Default::default(),
            ),
            disable_model_invocation: false,
            provenance: None,
            allowed_set: None,
        }],
        vec![crate::diagnostics::ResourceDiagnostic {
            category: None,
            diagnostic_type: crate::diagnostics::ResourceDiagnosticType::Warning,
            kind: None,
            hint: None,
            message: "warn".to_owned(),
            path: Some("/tmp/demo/SKILL.md".to_owned()),
            collision: None,
        }],
    );
    let loaded = session.loaded_skills().expect("loaded skills snapshot");
    assert_eq!(loaded.skills.len(), 1);
    assert_eq!(loaded.skills[0].name, "demo");
    assert_eq!(loaded.diagnostics.len(), 1);
    assert_eq!(loaded.diagnostics[0].message, "warn");
    session.dispose().await;
}

fn session_grant_names(names: &[&str]) -> Option<Vec<String>> {
    Some(names.iter().map(|name| (*name).to_owned()).collect())
}

fn list_demo_skill_and_handoff_template(session: &AgentSession) {
    session.set_prompt_resources(
        vec![crate::prompt_templates::PromptTemplate {
            name: "handoff".to_owned(),
            description: String::new(),
            argument_hint: None,
            requires_arguments: false,
            content: "hand off".to_owned(),
            source_info: crate::source_info::create_synthetic_source_info(
                "/tmp/handoff.md",
                crate::source_info::SyntheticSourceInfoOptions::default(),
            ),
            file_path: "/tmp/handoff.md".to_owned(),
        }],
        vec![crate::skills::Skill {
            name: "demo".to_owned(),
            description: "demo skill".to_owned(),
            file_path: "/tmp/demo/SKILL.md".to_owned(),
            base_dir: "/tmp/demo".to_owned(),
            source_info: crate::source_info::create_synthetic_source_info(
                "/tmp/demo/SKILL.md",
                Default::default(),
            ),
            disable_model_invocation: false,
            provenance: None,
            allowed_set: None,
        }],
    );
}

/// senpi#7944 review HIGH 1 and 2: each resource is withheld by its own grant - from what an earlier load already
/// listed, from every later load whatever path supplies it, and from the host's own inputs - never only when
/// `context.files` is withheld as well.
#[test]
fn session_grants_withhold_each_resource_by_its_own_grant() {
    for (grants, context, skills, templates) in [
        (None, true, true, true),
        (session_grant_names(&[]), false, false, false),
        (session_grant_names(&["context.files"]), true, false, false),
        (session_grant_names(&["skills"]), false, true, false),
        (
            session_grant_names(&["prompt_templates"]),
            false,
            false,
            true,
        ),
        (
            session_grant_names(&["context.files", "skills", "prompt_templates"]),
            true,
            true,
            true,
        ),
    ] {
        let session = test_session();
        list_demo_skill_and_handoff_template(&session);
        session.set_session_grants(grants.clone());
        let listed = |session: &AgentSession| {
            (
                session
                    .loaded_skills()
                    .is_some_and(|loaded| !loaded.skills.is_empty()),
                !session.prompt_templates().is_empty(),
            )
        };
        assert_eq!(
            listed(&session),
            (skills, templates),
            "{grants:?}: already loaded"
        );
        list_demo_skill_and_handoff_template(&session);
        assert_eq!(
            listed(&session),
            (skills, templates),
            "{grants:?}: a later load"
        );
        session.set_resource_loader_inputs(Default::default());
        let inputs = session.resource_loader_inputs();
        assert_eq!(
            (
                !inputs.no_context_files,
                !inputs.no_skills,
                !inputs.no_prompt_templates
            ),
            (context, skills, templates),
            "{grants:?}: the host's own inputs"
        );
        if !context {
            assert!(
                session.project_context_files().is_empty(),
                "{grants:?}: context files"
            );
        }
        assert_eq!(session.session_grants().is_some(), grants.is_some());
    }
}

/// A policy that holds `context.files` leaves the host's own switch alone: it never turns context files back on.
#[test]
fn a_grant_policy_never_re_enables_context_files_the_host_switched_off() {
    let session = test_session();
    session.set_context_files_enabled(false);
    session.set_session_grants(session_grant_names(&["context.files"]));
    assert!(!session.state().context_files_enabled);
    assert!(session.project_context_files().is_empty());
}

/// senpi#7944 review MEDIUM 1: `None` means unrestricted, so a session that is gone must answer "no grant holds".
#[test]
fn a_session_that_is_gone_holds_no_grant() {
    use maho_ext_api::ExtensionContextActions;
    let gone = SessionExtensionActions(std::sync::Weak::new());
    assert_eq!(
        gone.get_session_grants(),
        Some(std::collections::BTreeSet::new())
    );
    let session = test_session();
    let live = SessionExtensionActions(Arc::downgrade(&session.inner));
    assert_eq!(live.get_session_grants(), None);
    session.set_session_grants(session_grant_names(&["skills"]));
    assert_eq!(
        live.get_session_grants(),
        Some(std::collections::BTreeSet::from(["skills".to_owned()]))
    );
}

fn text_handler(ran: Arc<std::sync::atomic::AtomicUsize>) -> maho_ext_api::ExtensionHandler {
    Arc::new(move |event, _| {
        let ran = ran.clone();
        Box::pin(async move {
            ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let maho_ext_api::ExtensionEvent::BeforeAgentStart(event) = event else {
                return Err("wrong event".into());
            };
            Ok(maho_ext_api::EventResult::BeforeAgentStart(
                maho_ext_api::BeforeAgentStartEventResult {
                    system_prompt: Some(format!("{}+text", event.system_prompt)),
                    message: Some(maho_ext_api::CustomMessage {
                        custom_type: "note".into(),
                        content: vec![maho_ext_api::ToolContent::text("note")],
                        display: false,
                        details: None,
                    }),
                    ..Default::default()
                },
            ))
        })
    })
}

/// What one `before_agent_start` handler's text becomes under `grants`: the system prompt it leaves, how many
/// messages it leaves, and how often it ran. `live` registers it through the runtime instead of at load.
async fn before_agent_start_text(
    grants: Option<Vec<String>>,
    policy_safe: bool,
    live: bool,
) -> (Option<String>, usize, usize) {
    let session = test_session();
    session.set_session_grants(grants);
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let options = maho_ext_api::ExtensionHandlerOptions {
        policy_safe,
        ..Default::default()
    };
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:text>",
        session.cwd().into(),
        Default::default(),
    );
    let runtime = maho_ext_api::ExtensionRuntime::default();
    if live {
        let mut api = maho_ext_api::ExtensionApi::new(
            extension.clone(),
            maho_ext_api::ExtensionSessionProfile::default(),
            maho_ext_api::EventBus::default(),
            runtime.clone(),
        );
        api.on_with_options(
            maho_ext_api::EventKind::BeforeAgentStart,
            text_handler(ran.clone()),
            options,
        );
    } else {
        extension
            .handler_options
            .insert(maho_ext_api::EventKind::BeforeAgentStart, vec![options]);
        extension.handlers.insert(
            maho_ext_api::EventKind::BeforeAgentStart,
            vec![text_handler(ran.clone())],
        );
    }
    let mut runner = maho_ext_host::ExtensionRunner::new(
        vec![extension],
        runtime,
        maho_ext_api::EventBus::default(),
        test_extension_context(&session),
    );
    runner
        .bind_context_actions(Arc::new(SessionExtensionActions(Arc::downgrade(
            &session.inner,
        ))))
        .expect("bound actions");
    let merged = runner
        .emit_before_agent_start(maho_ext_api::BeforeAgentStartEvent {
            prompt: "hello".into(),
            trigger: "prompt".into(),
            preview: false,
            images: None,
            system_prompt: "base".into(),
            system_prompt_options: Default::default(),
        })
        .await
        .expect("before_agent_start");
    session.dispose().await;
    let ran = ran.load(std::sync::atomic::Ordering::SeqCst);
    match merged {
        Some(merged) => (merged.system_prompt, merged.messages.len(), ran),
        None => (None, 0, ran),
    }
}

/// senpi#7944 review MEDIUM 2: without the `extensions.prompt` grant every handler still runs, but only a
/// policy-safe one (registered at load or live) keeps its system prompt and its message; a policy that holds the
/// grant, and a session with no policy, keep every handler's text.
#[tokio::test]
async fn extension_text_needs_the_extensions_prompt_grant_unless_the_handler_is_policy_safe() {
    let kept = (Some("base+text".to_owned()), 1, 1);
    let dropped = (None, 0, 1);
    let granted = session_grant_names(&["extensions.prompt"]);
    let nothing = session_grant_names(&[]);
    let others = session_grant_names(&["skills"]);
    assert_eq!(
        before_agent_start_text(None, false, false).await,
        kept,
        "no policy"
    );
    assert_eq!(
        before_agent_start_text(granted, false, false).await,
        kept,
        "grant held"
    );
    assert_eq!(
        before_agent_start_text(nothing.clone(), false, false).await,
        dropped,
        "nothing granted"
    );
    assert_eq!(
        before_agent_start_text(others, false, false).await,
        dropped,
        "other grants only"
    );
    assert_eq!(
        before_agent_start_text(nothing.clone(), true, false).await,
        kept,
        "policy-safe at load"
    );
    assert_eq!(
        before_agent_start_text(nothing.clone(), true, true).await,
        kept,
        "policy-safe live"
    );
    assert_eq!(
        before_agent_start_text(nothing, false, true).await,
        dropped,
        "live, not policy-safe"
    );
}

#[tokio::test]
async fn security_notices_follow_resource_replacement_runtime_removal_and_disposal() {
    let session = test_session();
    let diagnostic = crate::diagnostics::ResourceDiagnostic {
        category: Some("skill-link-blocked".into()),
        diagnostic_type: crate::diagnostics::ResourceDiagnosticType::Warning,
        kind: None,
        hint: None,
        message: "blocked".into(),
        path: Some("/project/skill".into()),
        collision: None,
    };
    session.set_prompt_resources_with_diagnostics(vec![], vec![], vec![diagnostic]);
    assert_eq!(session.security_notice_state().notices.len(), 1);
    let runner = ExtensionRunner::new(
        Vec::new(),
        Default::default(),
        maho_ext_api::EventBus::default(),
        test_extension_context(&session),
    );
    let events = runner.events.clone();
    session.set_extension_runner(runner).await;
    events.emit(
        "security_notice",
        &serde_json::json!({
            "category":"mcp-env-withheld", "path":"server", "message":"withheld",
        }),
    );
    assert_eq!(session.security_notice_state().notices.len(), 2);
    session.set_prompt_resources(vec![], vec![]);
    assert_eq!(session.security_notice_state().notices.len(), 1);
    session.accept_security_notice(&serde_json::json!({
        "category":"mcp-env-withheld", "path":"server", "message":"", "remove":true,
    }));
    assert!(session.security_notice_state().notices.is_empty());
    session.accept_security_notice(&serde_json::json!({
        "category":"skill-link-blocked", "message":"runtime blocked",
    }));
    session.dispose().await;
    assert!(session.security_notice_state().notices.is_empty());
}

#[tokio::test]
async fn blocked_project_skill_expansion_publishes_notice_without_reading_outside_body() {
    let session = test_session();
    let project = tempfile::tempdir().expect("project");
    let outside = tempfile::tempdir().expect("outside");
    let path = outside.path().join("SKILL.md");
    std::fs::write(&path, "---\nname: blocked\n---\nPrivate outside body").unwrap();
    session.state().skills.push(crate::skills::Skill {
        name: "blocked".into(),
        file_path: path.to_string_lossy().into_owned(),
        base_dir: outside.path().to_string_lossy().into_owned(),
        provenance: Some(crate::skill_access::SkillProvenance {
            kind: crate::skill_access::SkillProvenanceKind::ProjectAuto,
            selected_root: project.path().to_string_lossy().into_owned(),
            project_root: Some(project.path().to_string_lossy().into_owned()),
        }),
        ..Default::default()
    });
    assert_eq!(
        session.expand_input("$blocked task", false).unwrap(),
        "$blocked task"
    );
    let notices = session.security_notice_state().notices;
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].category,
        crate::security_notices::SecurityNoticeCategory::SkillLinkBlocked
    );
    assert_eq!(notices[0].path.as_deref(), path.to_str());
    session.dispose().await;
}

#[tokio::test]
async fn skill_expansion_caps_unique_skills_and_preserves_unexpanded_tokens() {
    let session = test_session();
    let dir = tempfile::tempdir().expect("directory");
    let skills = (0..6)
        .map(|index| {
            let name = format!("skill{index}");
            let path = dir.path().join(format!("{name}.md"));
            std::fs::write(
                &path,
                format!("---\nname: {name}\ndescription: test\n---\nbody {index}"),
            )
            .expect("skill");
            crate::skills::Skill {
                name,
                description: "test".to_owned(),
                file_path: path.to_string_lossy().into_owned(),
                base_dir: dir.path().to_string_lossy().into_owned(),
                disable_model_invocation: false,
                provenance: None,
                allowed_set: None,
                source_info: crate::source_info::create_synthetic_source_info(
                    &path.to_string_lossy(),
                    Default::default(),
                ),
            }
        })
        .collect();
    session.set_prompt_resources(Vec::new(), skills);
    let observed = Arc::new(Mutex::new(Vec::<ExtensionError>::new()));
    let sink = Arc::clone(&observed);
    session.state().extension_error_listener =
        Some(Arc::new(move |error| lock(&sink).push(error.clone())));
    let expanded = session
        .expand_input("$skill0 $skill1 $skill2 $skill3 $skill4 $skill5 task", true)
        .expect("expand");
    assert_eq!(expanded.matches("<skill-instruction name=").count(), 5);
    assert!(expanded.contains("$skill5"));
    assert_eq!(
        lock(&observed)
            .last()
            .map(|error| error.extension_path.clone()),
        Some("skill:expansion".to_owned())
    );
    let duplicate = session
        .expand_input("$skill0 $skill0 task", true)
        .expect("duplicate");
    assert_eq!(duplicate.matches("<skill-instruction name=").count(), 1);
    assert_eq!(
        lock(&observed).last().map(|error| error.error.clone()),
        Some("Skipped duplicate skill invocation: skill0".to_owned())
    );
    std::fs::write(
        dir.path().join("skill1.md"),
        "---\nname: [unterminated\n---\nbody",
    )
    .expect("bad skill");
    assert_eq!(
        session.expand_input("$skill1 task", true).expect("lenient"),
        "$skill1 task"
    );
    assert_eq!(
        lock(&observed).last().map(|error| error.event.clone()),
        Some("skill_expansion".to_owned())
    );
    let unknown = session
        .expand_input("/skill:missing /skill:skill0 task", true)
        .expect("unknown");
    assert!(!unknown.contains("<skill-instruction name="));
    assert!(unknown.contains("/skill:skill0"));
}

#[test]
fn discovered_resources_merge_once_and_keep_extension_metadata() {
    let session = test_session();
    let dir = tempfile::tempdir().expect("directory");
    let prompt = dir.path().join("discovered.md");
    let skill = dir.path().join("skill.md");
    std::fs::write(
        &prompt,
        "---\ndescription: discovered prompt\n---\nreview $1",
    )
    .expect("prompt fixture");
    std::fs::write(
        &skill,
        "---\nname: discovered-skill\ndescription: discovered skill\n---\nskill body",
    )
    .expect("skill fixture");
    let entry = |path: &std::path::Path| maho_ext_api::DiscoveredResourceEntry {
        path: path.to_string_lossy().into_owned(),
        extension_path: "<inline:resources>".to_owned(),
        scope: Some(maho_ext_api::SourceScope::System),
    };
    let resources = maho_ext_api::DiscoveredResources {
        prompt_paths: vec![entry(&prompt)],
        skill_paths: vec![entry(&skill)],
        hook_paths: vec![entry(&dir.path().join("hooks.json"))],
        ..Default::default()
    };
    session.extend_discovered_resources(resources.clone());
    session.extend_discovered_resources(resources);
    let templates = session.prompt_templates();
    assert_eq!(templates.len(), 1);
    assert_eq!(
        templates[0].source_info.scope,
        crate::source_info::SourceScope::System
    );
    assert_eq!(
        templates[0].source_info.source,
        "extension:inline:resources"
    );
    assert_eq!(
        session
            .expand_input("/discovered file", true)
            .expect("prompt expansion"),
        "review file"
    );
    let state = session.state();
    assert_eq!(state.skills.len(), 1);
    assert_eq!(
        state.skills[0].source_info.scope,
        crate::source_info::SourceScope::System
    );
    assert_eq!(state.discovered_resources.hook_paths.len(), 1);
    drop(state);
    let sources = maho_ext_api::ExtensionContextActions::get_loaded_hook_sources(
        &SessionExtensionActions(Arc::downgrade(&session.inner)),
    );
    assert_eq!(
        sources.runtime_hook_source_paths,
        vec![dir.path().join("hooks.json")]
    );
    session.set_hook_sources(Some(sources));
    session.extend_discovered_resources(maho_ext_api::DiscoveredResources {
        hook_paths: vec![entry(&dir.path().join("later-hooks.json"))],
        ..Default::default()
    });
    let combined = maho_ext_api::ExtensionContextActions::get_loaded_hook_sources(
        &SessionExtensionActions(Arc::downgrade(&session.inner)),
    );
    assert_eq!(
        combined.runtime_hook_source_paths,
        vec![
            dir.path().join("hooks.json"),
            dir.path().join("later-hooks.json")
        ]
    );
    std::fs::write(&prompt, "---\ndescription: updated prompt\n---\nupdated $1")
        .expect("updated fixture");
    session.extend_discovered_resources(maho_ext_api::DiscoveredResources {
        prompt_paths: vec![entry(&prompt)],
        ..Default::default()
    });
    assert_eq!(session.prompt_templates().len(), 1);
    assert_eq!(
        session
            .expand_input("/discovered file", true)
            .expect("updated expansion"),
        "updated file"
    );
    let mut updated = entry(&prompt);
    updated.scope = Some(maho_ext_api::SourceScope::Project);
    session.extend_discovered_resources(maho_ext_api::DiscoveredResources {
        prompt_paths: vec![updated],
        ..Default::default()
    });
    assert_eq!(
        session.prompt_templates()[0].source_info.scope,
        crate::source_info::SourceScope::Project
    );
    let revision = session.message_revision();
    session.state().system_prompt_override = Some("active turn prompt".to_owned());
    session
        .agent
        .set_system_prompt("active turn prompt".to_owned());
    session.extend_discovered_resources(Default::default());
    session.extend_discovered_resources(maho_ext_api::DiscoveredResources {
        hook_paths: vec![entry(&dir.path().join("other-hooks.json"))],
        ..Default::default()
    });
    assert_eq!(session.system_prompt(), "active turn prompt");
    assert_eq!(session.message_revision(), revision);
}

#[test]
fn a_skill_allow_list_hides_unlisted_skills_and_narrows_across_emissions() {
    // senpi#7777: the allow-list is the single gate for the listed skills whatever their source, several lists
    // narrow, and a reload starts from none.
    let session = test_session();
    let listed = |name: &str| crate::skills::Skill {
        name: name.into(),
        description: "fixture".into(),
        file_path: format!("/tmp/{name}/SKILL.md"),
        base_dir: format!("/tmp/{name}"),
        source_info: crate::source_info::create_synthetic_source_info(
            &format!("/tmp/{name}/SKILL.md"),
            crate::source_info::SyntheticSourceInfoOptions::default(),
        ),
        disable_model_invocation: false,
        provenance: None,
        allowed_set: None,
    };
    session.set_prompt_resources(
        Vec::new(),
        vec![
            listed("own-a"),
            listed("own-b"),
            listed("contributed-later"),
        ],
    );
    let names = |session: &AgentSession| {
        let mut names: Vec<String> = session
            .state()
            .skills
            .iter()
            .map(|skill| skill.name.clone())
            .collect();
        names.sort();
        names
    };
    assert_eq!(names(&session), vec!["contributed-later", "own-a", "own-b"]);

    session.extend_discovered_resources(maho_ext_api::DiscoveredResources {
        skill_allow_list: Some(vec!["own-a".into(), "own-b".into()]),
        ..Default::default()
    });
    assert_eq!(names(&session), vec!["own-a", "own-b"]);

    session.extend_discovered_resources(maho_ext_api::DiscoveredResources {
        skill_allow_list: Some(vec!["own-b".into(), "contributed-later".into()]),
        ..Default::default()
    });
    assert_eq!(names(&session), vec!["own-b"]);

    // A reload starts from no list, so every loaded skill is listed again.
    session.state().skill_allow_list = None;
    session.set_prompt_resources(
        Vec::new(),
        vec![
            listed("own-a"),
            listed("own-b"),
            listed("contributed-later"),
        ],
    );
    assert_eq!(names(&session), vec!["contributed-later", "own-a", "own-b"]);
}

#[tokio::test]
async fn native_user_bash_hook_result_is_recorded_without_host_command_execution() {
    let session = test_session();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:user-bash>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::UserBash,
        vec![Arc::new(|_, _| {
            Box::pin(async {
                Ok(maho_ext_api::EventResult::UserBash {
                    operations: None,
                    result: Some(maho_tools::bash_executor::BashResult {
                        output: "hook result".into(),
                        exit_code: Some(0),
                        cancelled: false,
                        truncated: false,
                        full_output_path: None,
                    }),
                })
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let result = session.execute_user_bash("exit 99", None, true, None).await;
    let messages = session.messages();
    session.dispose().await;
    let result = result.expect("hook result");
    assert_eq!(result.output, "hook result");
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role(), "bashExecution");
}

#[tokio::test]
async fn late_subscriber_receives_replays_once_before_live_events() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cwd = tmp.path().to_string_lossy().into_owned();
    let agent_dir = tmp.path().join("agent").to_string_lossy().into_owned();
    std::fs::create_dir_all(&agent_dir).expect("create agent dir");
    std::fs::write(tmp.path().join("agent").join("settings.json"), "{}").expect("write settings");
    let settings = SettingsManager::create(&cwd, &agent_dir, &cwd, false);
    let runtime = ModelRuntime::create_sync(crate::model_runtime::CreateModelRuntimeOptions {
        providers: Some(Vec::new()),
        ..Default::default()
    })
    .expect("valid model runtime");
    let session = AgentSession::new(AgentSessionConfig {
        agent: stub_agent(),
        session_manager: SessionManager::in_memory(&cwd, None, None),
        settings_manager: settings,
        cwd: cwd.clone(),
        agent_dir: Some(agent_dir),
        fallback_now: None,
        retry_random: None,
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: BTreeMap::new(),
        custom_tools: Vec::new(),
        model_runtime: Some(runtime),
        model_registry: None,
        uses_default_stream_function: Some(true),
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: None,
    })
    .expect("session");

    session.admit_resume_compaction_required(
        serde_json::json!({"usable": false, "admission": "resume"}),
        "compacting before first prompt".to_owned(),
    );
    session.apply_resume_slice(ResumeSliceState {
        tokens_before: 10000,
        tokens_after: 5000,
        dropped_entries: 10,
        notice: "reduced context".to_owned(),
    });

    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let reentrant_session = session.clone();
    let _sub = session.subscribe(Arc::new(move |event| {
        lock(&observed).push(event.clone());
        if matches!(event, AgentSessionEvent::ResumeCompactionRequired { .. }) {
            reentrant_session.emit(AgentSessionEvent::AgentIdle);
        }
    }));

    let captured = lock(&events).clone();
    assert!(
        captured
            .iter()
            .any(|e| matches!(e, AgentSessionEvent::ResumeCompactionRequired { .. }))
    );
    let resume_index = captured
        .iter()
        .position(|e| matches!(e, AgentSessionEvent::ResumeCompactionRequired { .. }))
        .expect("resume replay");
    assert!(matches!(
        captured.get(resume_index + 1),
        Some(AgentSessionEvent::AgentIdle)
    ));
    assert!(
        captured
            .iter()
            .any(|e| matches!(e, AgentSessionEvent::ResumeContextReduced { .. }))
    );
    assert!(
        captured
            .iter()
            .any(|e| matches!(e, AgentSessionEvent::SettingsSourceSelected { .. }))
    );

    // Emit a live event and verify it is received after replays
    session.emit(AgentSessionEvent::AgentIdle);
    let final_events = lock(&events).clone();
    assert!(matches!(
        final_events.last(),
        Some(AgentSessionEvent::AgentIdle)
    ));
}

#[tokio::test]
async fn registered_tool_context_disposer_runs_once_on_dispose() {
    use std::sync::atomic::AtomicUsize;
    let session = test_session();
    let ran = Arc::new(AtomicUsize::new(0));
    let ran_clone = ran.clone();
    session.register_tool_context_disposer(move || {
        ran_clone.fetch_add(1, Ordering::SeqCst);
    });

    assert_eq!(ran.load(Ordering::SeqCst), 0);
    session.dispose().await;
    assert_eq!(ran.load(Ordering::SeqCst), 1);

    // Second dispose must not run the disposer again
    session.dispose().await;
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dispose_is_idempotent_and_cleans_resources() {
    let session = test_session();
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let _sub = session.subscribe(Arc::new(move |event| {
        lock(&observed).push(event.clone());
    }));

    assert!(!session.state().disposed);
    session.dispose().await;
    assert!(session.state().disposed);
    assert_eq!(session.inner.event_listeners.lock().unwrap().len(), 0);

    // Second dispose should be a no-op, no panic
    session.dispose().await;
    assert!(session.state().disposed);

    // Subscribing after dispose works without panic
    let sub2 = session.subscribe(Arc::new(|_| {}));
    drop(sub2);
}

#[tokio::test]
async fn dispose_aborts_running_bash_and_removes_listeners() {
    let session = test_session();
    let root = tempfile::tempdir().expect("tempdir");
    let fifo = root.path().join("blocked-input");
    let (started, ready) = tokio::sync::oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let callback: maho_tools::bash_executor::BashChunkCallback = Arc::new(move |chunk| {
        if chunk.contains("BASH_READY")
            && let Some(sender) = lock(&started).take()
        {
            let _ = sender.send(());
        }
        Ok(())
    });
    let _subscription = session.subscribe(Arc::new(|_| {}));
    let command = format!(
        "mkfifo '{}' && printf BASH_READY && read -r value < '{}'",
        fifo.display(),
        fifo.display()
    );
    let execution = session.execute_bash(&command, Some(callback), true, None, None);
    let disposal = async {
        ready.await.expect("bash startup signal");
        assert!(session.is_bash_running());
        session.dispose().await;
        assert!(lock(&session.inner.event_listeners).is_empty());
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(execution, disposal)
    })
    .await
    .expect("running bash must settle after disposal");
    assert!(result.expect("cancelled bash result").cancelled);
    assert!(!session.is_bash_running());
}

mod compaction_log_attempts {
    use super::*;

    fn fixture() -> (tempfile::TempDir, AgentSession) {
        fixture_with_settings(SettingsManager::from_storage(
            Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
            false,
        ))
    }

    fn fixture_with_settings(
        settings_manager: SettingsManager,
    ) -> (tempfile::TempDir, AgentSession) {
        let root = tempfile::tempdir().expect("log fixture");
        let runtime = ModelRuntime::create_sync(crate::model_runtime::CreateModelRuntimeOptions {
            providers: Some(Vec::new()),
            ..Default::default()
        })
        .expect("valid model runtime");
        let session = AgentSession::new(AgentSessionConfig {
            agent: stub_agent(),
            session_manager: SessionManager::in_memory("/tmp", None, None),
            settings_manager,
            cwd: "/tmp".to_owned(),
            agent_dir: Some(root.path().to_string_lossy().into_owned()),
            fallback_now: None,
            retry_random: None,
            scoped_models: Vec::new(),
            favorite_models: Vec::new(),
            flag_values: BTreeMap::new(),
            custom_tools: Vec::new(),
            model_runtime: Some(runtime),
            model_registry: None,
            uses_default_stream_function: Some(false),
            initial_active_tool_names: None,
            default_tool_names: None,
            eval_only_tool_names: None,
            allowed_tool_names: None,
            excluded_tool_names: None,
            base_tools_override: None,
            session_start_event: None,
            auto_title_sessions: None,
        })
        .expect("session");
        (root, session)
    }

    #[test]
    fn malformed_raw_fallback_chain_logs_startup_validation_warning() {
        let mut settings = SettingsManager::from_storage(
            Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
            false,
        );
        settings.apply_overrides(&Map::from_iter([(
            "retry".to_owned(),
            serde_json::json!({
                "enabled":true, "fallbackChains":{"faux/faux-1":"not-an-array"}
            }),
        )]));
        let (root, session) = fixture_with_settings(settings);
        assert!(!session.fallback_validation_warnings().is_empty());
        let rows: Vec<Value> = std::fs::read_to_string(root.path().join("logs/fallback.log"))
            .expect("fallback log")
            .lines()
            .map(|line| serde_json::from_str(line).expect("log JSON"))
            .collect();
        assert!(rows.iter().any(|row| row["event"] == "validation_warning"));
    }

    fn decisions(root: &tempfile::TempDir) -> Vec<Value> {
        std::fs::read_to_string(root.path().join("logs/session.log"))
            .expect("session log")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("log JSON"))
            .filter(|entry| entry["event"] == "compaction_decision")
            .collect()
    }

    fn start(session: &AgentSession, id: &str, reason: maho_ext_api::CompactionReason) {
        session.emit(AgentSessionEvent::CompactionStart {
            reason,
            request_id: Some(id.to_owned()),
        });
    }

    fn end(session: &AgentSession, id: Option<&str>, accepted: bool) {
        session.emit(AgentSessionEvent::CompactionEnd {
            reason: maho_ext_api::CompactionReason::Threshold,
            result: None,
            aborted: false,
            will_retry: false,
            request_id: id.map(str::to_owned),
            accepted: Some(accepted),
            rejection_cause: None,
            error_message: (!accepted).then(|| "fixture failure".to_owned()),
        });
    }

    #[test]
    fn retry_exhaustion_does_not_invent_an_attempt() {
        let (root, session) = fixture();
        end(&session, None, false);
        let rows = decisions(&root);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["action"], "none");
        assert_eq!(rows[0]["disposition"], "skipped");
        assert!(rows[0].get("attemptId").is_none());
    }

    #[test]
    fn accepted_end_without_attempt_is_committed() {
        let (root, session) = fixture();
        end(&session, None, true);
        let rows = decisions(&root);
        assert_eq!(rows[0]["action"], "compact");
        assert_eq!(rows[0]["disposition"], "committed");
        assert_eq!(rows[0]["skipped"], false);
        assert!(rows[0].get("attemptId").is_none());
    }

    #[test]
    fn superseded_starts_keep_distinct_attempt_identifiers() {
        let (root, session) = fixture();
        start(&session, "first", maho_ext_api::CompactionReason::Threshold);
        start(&session, "second", maho_ext_api::CompactionReason::Overflow);
        end(&session, Some("second"), false);
        let rows = decisions(&root);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["attemptId"], "first");
        assert_eq!(rows[0]["disposition"], "superseded");
        assert_eq!(rows[1]["attemptId"], "second");
        assert_eq!(rows[1]["disposition"], "failed");
    }

    #[test]
    fn stale_same_reason_end_cannot_commit_newer_attempt() {
        let (root, session) = fixture();
        start(&session, "first", maho_ext_api::CompactionReason::Threshold);
        start(
            &session,
            "second",
            maho_ext_api::CompactionReason::Threshold,
        );
        end(&session, Some("first"), true);
        assert_eq!(
            session
                .state()
                .active_compaction_log_attempt
                .as_ref()
                .expect("active")
                .id,
            "second"
        );
        end(&session, Some("second"), true);
        let rows = decisions(&root);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["disposition"], "superseded");
        assert_eq!(rows[1]["attemptId"], "second");
        assert_eq!(rows[1]["disposition"], "committed");
    }

    #[test]
    fn stale_terminal_is_suppressed_after_more_than_64_supersessions() {
        let (root, session) = fixture();
        for id in 0..66 {
            start(
                &session,
                &id.to_string(),
                maho_ext_api::CompactionReason::Threshold,
            );
        }
        end(&session, Some("0"), true);
        end(&session, Some("65"), true);
        let rows = decisions(&root);
        assert_eq!(rows.len(), 66);
        assert_eq!(rows.iter().filter(|row| row["attemptId"] == "0").count(), 1);
        assert_eq!(rows[0]["disposition"], "superseded");
        assert_eq!(rows.last().expect("latest")["attemptId"], "65");
        assert_eq!(rows.last().expect("latest")["disposition"], "committed");
    }

    #[test]
    fn no_id_exhaustion_does_not_consume_active_attempt() {
        let (root, session) = fixture();
        start(
            &session,
            "active",
            maho_ext_api::CompactionReason::Threshold,
        );
        end(&session, None, false);
        assert_eq!(
            session
                .state()
                .active_compaction_log_attempt
                .as_ref()
                .expect("active")
                .id,
            "active"
        );
        end(&session, Some("active"), true);
        let rows = decisions(&root);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].get("attemptId").is_none());
        assert_eq!(rows[0]["disposition"], "skipped");
        assert_eq!(rows[1]["attemptId"], "active");
        assert_eq!(rows[1]["disposition"], "committed");
    }

    #[test]
    fn committed_attempt_records_active_token_reduction() {
        let (root, session) = fixture();
        session.with_session_manager_mut(|manager| manager.append_message(serde_json::json!({
            "role":"user", "content":[{"type":"text","text":"persisted payload ".repeat(40)}], "timestamp":0
        })));
        start(
            &session,
            "commit",
            maho_ext_api::CompactionReason::Threshold,
        );
        session.agent.set_messages(Vec::new());
        end(&session, Some("commit"), true);
        let rows = decisions(&root);
        assert_eq!(rows[0]["disposition"], "committed");
        assert!(
            rows[0]["tokensAfter"].as_u64().expect("after")
                < rows[0]["tokensBefore"].as_u64().expect("before")
        );
        assert!(session.state().active_compaction_log_attempt.is_none());
    }

    #[test]
    fn consecutive_threshold_attempts_remain_independently_observable() {
        let (root, session) = fixture();
        for id in ["first", "second"] {
            session.with_session_manager_mut(|manager| manager.append_message(serde_json::json!({
                "role":"user", "content":[{"type":"text","text":"persisted payload ".repeat(40)}], "timestamp":0
            })));
            start(&session, id, maho_ext_api::CompactionReason::Threshold);
            session.agent.set_messages(Vec::new());
            end(&session, Some(id), true);
        }
        let rows = decisions(&root);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["attemptId"], "first");
        assert_eq!(rows[1]["attemptId"], "second");
        for row in rows {
            assert_eq!(row["disposition"], "committed");
            assert!(
                row["tokensAfter"].as_u64().expect("after")
                    < row["tokensBefore"].as_u64().expect("before")
            );
        }
        assert!(session.state().active_compaction_log_attempt.is_none());
    }

    #[test]
    fn overflow_rollback_uses_persisted_token_snapshot() {
        let (root, session) = fixture();
        session.with_session_manager_mut(|manager| manager.append_message(serde_json::json!({
            "role":"user", "content":[{"type":"text","text":"persisted payload ".repeat(40)}], "timestamp":0
        })));
        let persisted = session.with_session_manager(|manager| manager.current_context().messages);
        let expected = crate::compaction::estimate_context_tokens(
            &crate::messages::filter_context_excluded_messages(persisted),
        )
        .tokens;
        start(
            &session,
            "rollback",
            maho_ext_api::CompactionReason::Overflow,
        );
        session.emit(AgentSessionEvent::CompactionEnd {
            reason: maho_ext_api::CompactionReason::Overflow,
            request_id: Some("rollback".to_owned()),
            result: None,
            aborted: true,
            will_retry: false,
            accepted: Some(false),
            rejection_cause: Some(maho_ext_api::CompactionRejectionCause::CancelledByExtension),
            error_message: None,
        });
        let rows = decisions(&root);
        assert_eq!(rows[0]["disposition"], "rejected");
        assert_eq!(rows[0]["tokensBefore"], expected);
        assert_eq!(rows[0]["tokensAfter"], expected);
    }
}

#[tokio::test]
async fn auto_compaction_session_override_and_event() {
    let session = test_session();
    assert!(session.auto_compaction_enabled());

    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let _sub = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::SessionSettingsChanged {
            auto_compaction_enabled,
            ..
        } = event
        {
            lock(&observed).push(*auto_compaction_enabled);
        }
    }));

    session.set_auto_compaction_enabled(false);
    assert!(!session.auto_compaction_enabled());
    assert_eq!(*lock(&events), vec![false]);

    session.set_auto_compaction_enabled(true);
    assert!(session.auto_compaction_enabled());
    assert_eq!(*lock(&events), vec![false, true]);
}

#[tokio::test]
async fn auto_compaction_override_false_reflected_in_compaction_preparation() {
    let session = retry_session(Vec::new(), 0);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([
            ("compaction".into(), serde_json::json!({ "enabled": true, "reserveTokens": 0, "reserveScalingEnabled": false, "keepRecentTokens": 1 })),
        ]));
    });
    session.set_auto_compaction_enabled(false);
    assert!(!session.auto_compaction_enabled());

    for text in ["task-1".repeat(200), "task-2".repeat(200)] {
        session.with_session_manager_mut(|manager| {
            manager.append_message(
                serde_json::json!({ "role": "user", "content": text, "timestamp": 0 }),
            );
        });
    }
    session.rebuild_session_context().expect("context");

    let preparation_enabled = Arc::new(Mutex::new(None));
    let captured = preparation_enabled.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:test-compaction-override>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(move |event, _| {
            let maho_ext_api::ExtensionEvent::SessionBeforeCompact(event) = event else {
                panic!("expected session_before_compact");
            };
            *lock(&captured) = Some(event.preparation.settings.enabled);
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(maho_ext_api::CompactionResult {
                            summary: "digest".into(),
                            first_kept_entry_id: event.preparation.first_kept_entry_id.clone(),
                            tokens_before: event.preparation.tokens_before,
                            details: None,
                        }),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;

    session.compact(None).await.expect("compact");
    assert_eq!(*lock(&preparation_enabled), Some(false));
}

/// senpi 4106-barrier-on-refused-turn.test.ts `interruptedSession`: a restored session whose run was active and
/// never sealed, so it was interrupted.
fn interrupted_test_session() -> AgentSession {
    let mut manager = SessionManager::in_memory("/tmp", None, None);
    let session_id = manager.session_id().to_owned();
    manager.append_custom(
        "session-lifecycle",
        Some(json!({
            "sessionId": session_id, "state": "running", "seq": 2, "epoch": 1, "epochOrigin": "human",
            "humanInputRevision": 1, "selfSettleEligible": true, "runPaused": false,
            "since": "2026-10-23T00:00:00.000Z", "role": "root", "rootSessionId": session_id,
            "persisted": true, "runActive": true, "epochSealed": false, "runId": "run-1",
        })),
    );
    let session = test_session_with_manager(manager);
    let mut runtime = session.model_runtime().clone();
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("configured faux provider");
    session.agent.set_model(test_model());
    session
}

/// senpi test/suite/regressions/4204-interrupted-resume.test.ts: opening an interrupted session installs the
/// interrupted-run session hold before session_start producers run, and automatic work is refused until a
/// person continues.
#[tokio::test]
async fn opening_an_interrupted_session_holds_it_for_a_person_before_session_start() {
    let session = interrupted_test_session();
    assert!(session.requires_human_continuation());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observed = seen.clone();
    let weak = Arc::downgrade(&session.inner);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:interrupted-open>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionStart,
        vec![Arc::new(move |_, _| {
            let session = AgentSession {
                inner: weak.upgrade().expect("session"),
            };
            lock(&observed).extend(
                session
                    .holds()
                    .into_iter()
                    .map(|hold| (hold.kind, hold.key)),
            );
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    session
        .bind_extensions(ExtensionBindings {
            mode: Some(ExtensionMode::Rpc),
            ..Default::default()
        })
        .await;
    assert!(lock(&seen).contains(&(
        crate::engine_turn_hold::HoldKind::SessionHold,
        crate::engine_turn_hold::INTERRUPTED_RUN_HOLD_KEY.to_owned()
    )));
    assert_eq!(
        session.resume_cause(),
        crate::stop_resume_directive::ResumeCause::Interrupted
    );
    // A person's input is the continuation: it admits the next run.
    session.human_input_admitted(HumanInputKind::Prompt);
    assert!(!session.requires_human_continuation());
}

/// senpi test/suite/regressions/5612-lifecycle-record-bounded-background.test.ts: the session's own waits builder names
/// at most 32 open background sources, always the first 32 in custody key order, and counts the rest, so the snapshot
/// (and the record written from it) does not grow with the run's queued deliveries.
#[tokio::test]
async fn the_lifecycle_waits_builder_names_at_most_32_background_sources() {
    let session = test_session();
    let keys: Vec<String> = (0..40).map(|n| format!("wait:{n:02}")).collect();
    session.with_work_obligations(|registry| {
        for key in &keys {
            let _ = registry.open(
                key,
                crate::work_custody_record::ObligationKind::Background,
                None,
            );
        }
    });
    let waits = session.lifecycle_snapshot()["waitingOn"].clone();
    let named: Vec<String> = waits["background"]
        .as_array()
        .expect("background waits")
        .iter()
        .map(|source| source["source"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(named, keys[..32].to_vec());
    assert_eq!(waits["backgroundOmitted"], 8);
}

/// senpi test/suite/regressions/4204-interrupted-resume.test.ts (binding restore): consumed custody marks the
/// reopened session interrupted through the production lifecycle host.
#[tokio::test]
async fn binding_restore_marks_consumed_custody_interrupted() {
    let session = Arc::new(test_session());
    let ticket = session
        .with_work_obligations(|registry| {
            let token = registry.open(
                "delivery:fixture",
                crate::work_custody_record::ObligationKind::Background,
                None,
            );
            token.ticket(registry)
        })
        .expect("ticket");
    session
        .with_work_obligations(|registry| registry.consumed(&ticket, "run-1", "entry-1"))
        .expect("consumed");
    assert!(!session.requires_human_continuation());
    let mut binding = session.bind_session_lifecycle();
    binding.restore().await.expect("restore");
    assert!(session.requires_human_continuation());
    assert_eq!(
        session.opening_hold_key(),
        Some(crate::engine_turn_hold::INTERRUPTED_RUN_HOLD_KEY)
    );
}

/// senpi test/suite/regressions/4106-barrier-on-refused-turn.test.ts: a non-person prompt refused after an
/// interrupted run leaves no tool barrier armed.
#[tokio::test]
async fn a_refused_turn_releases_the_tool_barrier_it_armed() {
    let session = interrupted_test_session();
    let calls = Arc::new(AtomicU64::new(0));
    let counted = calls.clone();
    session.agent.set_stream_function(Arc::new(move |_, _, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        maho_ai::types::AssistantMessageEventStream::assistant()
    }));
    let refused = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt(
            "Automatic follow-up",
            PromptOptions {
                source: Some(InputSource::Extension),
                tool_barrier: Some(crate::session_work_barrier::ToolBarrierSpec {
                    id: "turn-1".into(),
                    deadline_ms: 60_000,
                }),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("bounded refusal")
    .expect_err("refused");
    assert!(
        refused.contains("Human input or Resume is required"),
        "{refused}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(session.tool_barrier.id().is_none());
    assert!(!session.release_tool_barrier("turn-1"));
}

/// senpi `_promptAgent` refuses an interrupted run before `onTurnAdmitted`: a refused custom-message turn never
/// claims the released wake it carries, so the wake stays in custody.
#[tokio::test]
async fn a_refused_custom_turn_does_not_claim_its_released_wake() {
    let session = interrupted_test_session();
    let claims = Arc::new(AtomicU64::new(0));
    let counted = claims.clone();
    let admit: ReleasedWakeAdmit = Box::new(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        true
    });
    let generation = session.user_abort_generation.load(Ordering::SeqCst);
    let refused = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.trigger_custom_message_turn_with(
            maho_agent::harness::messages::CustomMessage {
                role: "custom".to_owned(),
                custom_type: "wake".to_owned(),
                content: maho_agent::harness::messages::CustomMessageContent::Text(
                    "task done".to_owned(),
                ),
                display: false,
                details: None,
                timestamp: 0,
            },
            None,
            generation,
            Some(admit),
        ),
    )
    .await
    .expect("bounded refusal")
    .expect_err("refused");
    assert_eq!(refused, INTERRUPTED_RUN_REFUSAL);
    assert_eq!(claims.load(Ordering::SeqCst), 0);
}

fn lifecycle_record_count(session: &AgentSession) -> usize {
    session.with_session_manager(|manager| {
        manager
            .entries()
            .iter()
            .filter(|entry| entry["type"] == "custom" && entry["customType"] == "session-lifecycle")
            .count()
    })
}

#[test]
fn current_turn_id_is_available_only_during_the_active_run() {
    let session = test_session();
    assert_eq!(session.current_turn_id(), None);
    let run_id = {
        let mut lifecycle = lock(&session.lifecycle);
        lifecycle.start_run("human");
        lifecycle.run_id.clone().expect("started run has an id")
    };
    assert_eq!(session.current_turn_id().as_deref(), Some(run_id.as_str()));
    lock(&session.lifecycle).run_active = false;
    assert_eq!(session.current_turn_id(), None);
    assert_eq!(
        lock(&session.lifecycle).run_id.as_deref(),
        Some(run_id.as_str())
    );
}

/// Bash operations that report their start and run until the test releases them.
struct HeldBash {
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}
impl maho_tools::bash::BashOperations for HeldBash {
    fn exec<'a>(
        &'a self,
        _: &'a str,
        _: &'a std::path::Path,
        _: maho_tools::bash::BashExecOptions,
    ) -> maho_tools::definition::ToolFuture<'a, maho_tools::bash::BashExit> {
        Box::pin(async move {
            if let Some(started) = lock(&self.started).take() {
                let _ = started.send(());
            }
            if let Some(release) = self.release.lock().await.take() {
                let _ = release.await;
            }
            Ok(maho_tools::bash::BashExit { exit_code: Some(0) })
        })
    }
}

/// senpi test/suite/regressions/3980-lifecycle-read-only.test.ts: reading the lifecycle while a user shell
/// command runs sees it running and writes nothing; the command's start and end are the lifecycle edges.
#[tokio::test]
async fn reading_the_lifecycle_during_a_user_shell_command_writes_nothing() {
    let session = test_session();
    session.refresh_lifecycle();
    assert_eq!(session.lifecycle_snapshot()["state"], "done");
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let operations = Arc::new(HeldBash {
        started: Mutex::new(Some(started_tx)),
        release: tokio::sync::Mutex::new(Some(release_rx)),
    });
    let bash = session.execute_bash("long command", None, true, None, Some(operations));
    tokio::pin!(bash);
    tokio::select! {
        biased;
        _ = &mut bash => panic!("the held command finished early"),
        started = tokio::time::timeout(std::time::Duration::from_secs(5), started_rx) => {
            started.expect("bounded start").expect("started");
        }
    }
    let before = lifecycle_record_count(&session);
    let reads = [
        session.lifecycle_snapshot()["state"].clone(),
        session.lifecycle_snapshot()["state"].clone(),
        session.lifecycle_snapshot()["state"].clone(),
    ];
    assert_eq!(
        reads,
        [json!("running"), json!("running"), json!("running")]
    );
    assert_eq!(lifecycle_record_count(&session), before);
    release_tx.send(()).expect("release");
    tokio::time::timeout(std::time::Duration::from_secs(5), bash)
        .await
        .expect("bounded bash")
        .expect("bash");
    assert_eq!(session.lifecycle_snapshot()["state"], "done");
    // A fact that changes without its edge stays unread: the getter never recomputes or writes.
    let settled = lifecycle_record_count(&session);
    session
        .state()
        .bash_abort_signals
        .insert("unannounced".into(), Default::default());
    assert_eq!(session.lifecycle_snapshot()["state"], "done");
    assert_eq!(lifecycle_record_count(&session), settled);
}

/// senpi test/suite/regressions/3980-lifecycle-compaction-edges.test.ts: compaction start and end are lifecycle
/// edges, so the state a client reads follows them with nothing else happening, and a read never recomputes.
#[tokio::test]
async fn compaction_start_and_end_are_lifecycle_edges() {
    let session = retry_session(Vec::new(), 0);
    session.refresh_lifecycle();
    assert_eq!(session.lifecycle_snapshot()["state"], "done");
    let actions = session.extension_context_actions();
    actions
        .begin_compaction(maho_ext_api::BeginCompactionOptions {
            reason: maho_ext_api::CompactionReason::Manual,
        })
        .expect("feedback signal");
    assert_eq!(session.lifecycle_snapshot()["state"], "running");
    actions.end_compaction(maho_ext_api::EndCompactionOptions {
        reason: maho_ext_api::CompactionReason::Manual,
        signal: None,
        aborted: Some(true),
        error_message: None,
    });
    assert!(!session.is_compacting());
    assert_eq!(session.lifecycle_snapshot()["state"], "done");
}

/// senpi test/suite/regressions/3864-activity-delivery.test.ts and 3864-activity-ordering.test.ts: a run's tool
/// edges project live `activity` on the lifecycle and emit `session_lifecycle` with a new activity revision, but
/// write no durable record, and durable records never carry the activity.
#[tokio::test]
async fn run_activity_is_projected_live_and_never_written() {
    use maho_agent::types::AgentEvent;
    let session = test_session();
    let emitted = Arc::new(Mutex::new(Vec::new()));
    let seen = emitted.clone();
    let _subscription = session.on_extension_event(
        "session_lifecycle",
        Arc::new(move |data| lock(&seen).push(data["lifecycle"].clone())),
    );
    let signal = || maho_ai::utils::abort::AbortController::new().signal();
    session
        .process_agent_event(AgentEvent::AgentStart, signal())
        .await;
    session.refresh_lifecycle();
    assert_eq!(session.lifecycle_snapshot()["state"], "running");
    assert!(session.lifecycle_snapshot().get("activity").is_none());
    let records = lifecycle_record_count(&session);
    let emits = lock(&emitted).len();
    session
        .process_agent_event(
            AgentEvent::ToolExecutionStart {
                tool_call_id: "call-a".into(),
                tool_name: "bash".into(),
                args: Value::Null,
                parent_tool_call_id: None,
            },
            signal(),
        )
        .await;
    let activity = session.lifecycle_snapshot()["activity"].clone();
    assert_eq!(activity["kind"], "tool");
    assert_eq!(activity["toolCallId"], "call-a");
    assert_eq!(activity["outstanding"], 1);
    assert_eq!(lifecycle_record_count(&session), records);
    assert!(lock(&emitted).len() > emits);
    let last = lock(&emitted).last().cloned().expect("activity emit");
    assert_eq!(last["activity"]["toolCallId"], "call-a");
    assert!(last["activityRevision"]["revision"].as_u64() > Some(0));
    session
        .process_agent_event(
            AgentEvent::ToolExecutionEnd {
                tool_call_id: "call-a".into(),
                tool_name: "bash".into(),
                result: Default::default(),
                is_error: false,
                parent_tool_call_id: None,
            },
            signal(),
        )
        .await;
    assert!(session.lifecycle_snapshot().get("activity").is_none());
    assert_eq!(lifecycle_record_count(&session), records);
    assert!(session.with_session_manager(|manager| {
        manager
            .entries()
            .iter()
            .filter(|entry| entry["customType"] == "session-lifecycle")
            .all(|entry| entry["data"].get("activity").is_none())
    }));
}

/// senpi test/suite/regressions/3980-lifecycle-compaction-edges.test.ts: releasing the session-work barrier,
/// and setting or clearing a compaction abort controller, are lifecycle edges; the getter never recomputes, so
/// without them the state a client reads would stay stale.
#[tokio::test]
async fn work_barrier_release_and_compaction_controllers_raise_lifecycle_edges() {
    let session = test_session();
    session.refresh_lifecycle();
    assert_eq!(session.lifecycle_snapshot()["state"], "done");
    let guard = session.work_barrier.begin();
    session.refresh_lifecycle();
    assert_eq!(session.lifecycle_snapshot()["state"], "running");
    drop(guard);
    assert_eq!(session.lifecycle_snapshot()["state"], "done");

    let controller = crate::compaction::lifecycle::CompactionAbortController::new();
    session.set_compaction_abort_controller(Some(controller.clone()));
    assert_eq!(session.lifecycle_snapshot()["state"], "running");
    session.set_compaction_abort_controller(None);
    assert_eq!(session.lifecycle_snapshot()["state"], "done");

    // Only the end of a branch summary is an edge: setting it writes nothing, clearing it settles.
    let records = lifecycle_record_count(&session);
    session
        .set_branch_summary_abort_controller(Some(maho_ai::utils::abort::AbortController::new()));
    assert_eq!(session.lifecycle_snapshot()["state"], "done");
    assert_eq!(lifecycle_record_count(&session), records);
    session.refresh_lifecycle();
    assert_eq!(session.lifecycle_snapshot()["state"], "running");
    session.set_branch_summary_abort_controller(None);
    assert_eq!(session.lifecycle_snapshot()["state"], "done");
}

/// senpi test/suite/regressions/4154-prompt-waits-for-branch-summary.test.ts and
/// 3980-lifecycle-compaction-edges.test.ts: a tree navigation holds the session-work barrier for its whole
/// duration, writes no lifecycle record while it runs, and reads settled once it ends.
#[tokio::test]
async fn tree_navigation_holds_the_work_barrier_and_writes_no_lifecycle_record() {
    let session = test_session();
    let root = session.with_session_manager_mut(|manager| {
        manager.append_message(json!({"role":"user","content":"root","timestamp":0}))
    });
    session.with_session_manager_mut(|manager| {
        manager.append_message(json!({"role":"user","content":"branch","timestamp":1}))
    });
    session.rebuild_session_context().expect("context");
    session.refresh_lifecycle();
    assert_eq!(session.lifecycle_snapshot()["state"], "done");
    let observed = Arc::new(Mutex::new(Vec::new()));
    let weak = Arc::downgrade(&session.inner);
    let seen = observed.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:tree-barrier>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeTree,
        vec![Arc::new(move |_, _| {
            let session = AgentSession {
                inner: weak.upgrade().expect("session"),
            };
            lock(&seen).push((
                session.work_barrier.has_active_work(),
                session.is_compacting(),
                lifecycle_record_count(&session),
            ));
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let before = lifecycle_record_count(&session);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.navigate_tree(root["id"].as_str().expect("root"), Default::default()),
    )
    .await
    .expect("bounded navigation")
    .expect("navigation");
    assert!(!result.cancelled);
    assert_eq!(*lock(&observed), vec![(true, true, before)]);
    assert!(!session.work_barrier.has_active_work());
    assert!(!session.is_compacting());
    assert_eq!(session.lifecycle_snapshot()["state"], "done");
}

/// senpi test/suite/regressions/2848-sdk-side-cwd.test.ts: the 1-token fallback probe-back request carries the
/// session cwd in its stream options, like every other model request.
#[tokio::test]
async fn the_probe_back_request_carries_the_session_cwd() {
    use maho_ai::providers::faux::{
        FauxModelDefinition, RegisterFauxProviderOptions, faux_assistant_message, faux_provider,
    };
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        models: Some(vec![
            FauxModelDefinition {
                id: "faux-1".into(),
                ..Default::default()
            },
            FauxModelDefinition {
                id: "faux-2".into(),
                ..Default::default()
            },
        ]),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        faux_assistant_message("OK", Default::default()).into(),
    ]);
    let session = test_session_with_stream_function(false);
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .credentials
        .set("faux", Some(json!({"type":"api_key","key":"faux-test"})))
        .expect("stored auth");
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Mutex::new(Some(tx));
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::RetryProbeResult { ok, .. } = event
            && let Some(tx) = lock(&tx).take()
        {
            let _ = tx.send(*ok);
        }
    }));
    session.arm_probe_back("faux/faux-2", 0.0);
    let ok = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
        .await
        .expect("bounded probe")
        .expect("probe result");
    assert!(ok);
    let log = provider.get_call_log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].model_id, "faux-2");
    assert_eq!(
        log[0]
            .options
            .as_ref()
            .expect("options")
            .request
            .cwd
            .as_deref(),
        Some(session.cwd().as_str())
    );
}

#[tokio::test]
async fn local_bash_records_native_custom_context_and_history() {
    let session = test_session();
    let result = session
        .execute_bash("printf native", None, true, None, None)
        .await
        .expect("bash");
    assert_eq!(result.output, "native");
    assert_eq!(result.exit_code, Some(0));
    assert!(!session.is_bash_running());
    assert!(!session.has_pending_bash_messages());
    assert_eq!(session.messages()[0].role(), "bashExecution");
    let entry =
        session.with_session_manager(|manager| conversation_entries(manager.entries())[0].clone());
    assert_eq!(entry["message"]["command"], "printf native");
    assert_eq!(entry["message"]["excludeFromContext"], true);
}

/// senpi#3354: with nothing to summarize natively, a registered compaction owner's result serves manual /compact.
#[tokio::test]
async fn manual_compact_asks_a_compaction_owner_when_native_preparation_is_empty() {
    let session = test_session();
    // Upstream prompts once before compacting: the branch the owner is handed is not empty.
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"hi","timestamp":0}))
    });
    // Upstream's harness model has a real context window; the stub agent's has none, so any applied summary would
    // overflow it. Give the compacted context room the way the other compaction tests here do.
    let mut model = session.model();
    model.context_window = 128_000;
    session.agent.set_model(model);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"reserveTokens":0,"reserveScalingEnabled":false}),
        )]))
    });
    let served = Arc::new(Mutex::new(false));
    let flag = served.clone();
    let before_called = Arc::new(Mutex::new(false));
    let before_flag = before_called.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:owner-compact>",
        session.cwd().into(),
        Default::default(),
    );
    // An owner-served compaction is precomputed: session_before_compact never runs for it (upstream asserts 0 calls).
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeCompact,
        vec![Arc::new(move |_, _| {
            *lock(&before_flag) = true;
            Box::pin(async move { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionCompactRequested,
        vec![Arc::new(move |event, _| {
            let maho_ext_api::ExtensionEvent::SessionCompactRequested(request) = event else {
                panic!("compact requested");
            };
            assert_eq!(request.reason, "manual");
            assert_eq!(request.native_outcome, "too-small");
            // As upstream does: the owner keeps from the branch's first entry, so the id is on the current branch.
            let first_kept = request
                .branch_entries
                .first()
                .expect("branch entries")
                .id
                .clone();
            *lock(&flag) = true;
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(maho_ext_api::CompactionResult {
                            summary: "owner summary".into(),
                            first_kept_entry_id: first_kept,
                            tokens_before: 0,
                            details: None,
                        }),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let result = session.compact(None).await;
    assert!(*lock(&served), "the owner must be asked");
    assert!(
        !*lock(&before_called),
        "session_before_compact does not run for an owner-served compaction"
    );
    assert_eq!(result.expect("served").summary, "owner summary");
}

fn owner_compaction_session() -> AgentSession {
    let session = test_session();
    session.with_session_manager_mut(|manager| {
        manager.append_message(serde_json::json!({"role":"user","content":"hi","timestamp":0}))
    });
    let mut model = session.model();
    model.context_window = 128_000;
    session.agent.set_model(model);
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            serde_json::json!({"reserveTokens":0,"reserveScalingEnabled":false}),
        )]))
    });
    session
}

/// senpi#3354 (review of #5560): the owner is asked inside the compaction lifecycle, after `compaction_start` and
/// under its request id, and a branch whose last entry other than bookkeeping is a compaction is already compacted.
#[tokio::test]
async fn the_compaction_owner_is_asked_inside_the_lifecycle_and_sees_an_already_compacted_branch() {
    let session = owner_compaction_session();
    session.with_session_manager_mut(|manager| {
        let first = manager.current_branch()[0]["id"]
            .as_str()
            .expect("first id")
            .to_owned();
        manager.append_compaction("earlier summary", &first, 10, None, None, None);
        manager.append_custom(
            "session-lifecycle",
            Some(serde_json::json!({"bookkeeping":true})),
        );
    });
    let started = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let starts = started.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::CompactionStart { request_id, .. } = event {
            lock(&starts).push(request_id.clone());
        }
    }));
    let asked = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let seen = asked.clone();
    let seen_starts = started.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:owner-in-lifecycle>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionCompactRequested,
        vec![Arc::new(move |event, _| {
            let maho_ext_api::ExtensionEvent::SessionCompactRequested(request) = event else {
                panic!("compact requested");
            };
            let started_first = lock(&seen_starts).contains(&Some(request.request_id.clone()));
            lock(&seen).push((request.native_outcome.to_owned(), started_first));
            let first_kept = request
                .branch_entries
                .first()
                .expect("branch entries")
                .id
                .clone();
            Box::pin(async move {
                Ok(maho_ext_api::EventResult::SessionBefore(
                    maho_ext_api::SessionBeforeEventResult {
                        compaction: Some(maho_ext_api::CompactionResult {
                            summary: "owner summary".into(),
                            first_kept_entry_id: first_kept,
                            tokens_before: 42,
                            details: None,
                        }),
                        ..Default::default()
                    },
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let result = session.compact(None).await;
    assert_eq!(*lock(&asked), vec![("already-compacted".to_owned(), true)]);
    assert_eq!(result.expect("served").summary, "owner summary");
}

/// senpi#3354 (review of #5560): an abort while the owner is pending aborts the compaction and the owner's signal;
/// it is reported as an abort, never as the native refusal, and records no compaction.
#[tokio::test]
async fn an_abort_while_the_compaction_owner_is_pending_is_an_abort_not_a_native_refusal() {
    let session = owner_compaction_session();
    let ends = Arc::new(Mutex::new(Vec::<bool>::new()));
    let captured = ends.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::CompactionEnd { aborted, .. } = event {
            lock(&captured).push(*aborted);
        }
    }));
    let entered = Arc::new(tokio::sync::Notify::new());
    let entering = entered.clone();
    let owner_saw_abort = Arc::new(AtomicBool::new(false));
    let saw = owner_saw_abort.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:owner-aborted>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionCompactRequested,
        vec![Arc::new(move |event, _| {
            let maho_ext_api::ExtensionEvent::SessionCompactRequested(request) = event else {
                panic!("compact requested");
            };
            let (entering, saw) = (entering.clone(), saw.clone());
            Box::pin(async move {
                entering.notify_one();
                request.signal.cancelled().await;
                saw.store(request.signal.is_aborted(), Ordering::SeqCst);
                Ok(maho_ext_api::EventResult::None)
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.compact(None), async {
            entered.notified().await;
            session.abort_compaction();
        })
    })
    .await
    .expect("bounded compaction");
    let error = result.expect_err("aborted");
    assert!(
        !error.contains("Nothing to compact") && !error.contains("Already compacted"),
        "{error}"
    );
    assert!(owner_saw_abort.load(Ordering::SeqCst));
    assert_eq!(lock(&ends).last(), Some(&true));
    assert!(
        session
            .with_session_manager(|manager| manager.current_branch())
            .iter()
            .all(|entry| entry["type"] != "compaction")
    );
}
/// senpi#3890: a local failure's OS text can read like a provider's resource-exhausted wording, but the typed
/// mark gates every model-side classifier: no retry prediction, no overflow compaction.
#[tokio::test]
async fn a_local_failure_is_never_a_retry_or_an_overflow() {
    let session = test_session();
    let mut local: maho_ai::types::AssistantMessage = serde_json::from_value(serde_json::json!({
        "role": "assistant",
        "content": [],
        "api": "openai-completions",
        "provider": "cursor",
        "model": "cursor-auto",
        "usage": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
        "stopReason": "error",
        "errorMessage": "resource_exhausted: 0 tokens available in this conversation",
        "failureSource": "local",
        "timestamp": 0
    }))
    .expect("local failure fixture");
    assert!(
        !session.will_retry(Some(&local)).await,
        "a local failure never retries"
    );
    assert!(
        !session.retry_can_admit_provider(&local).await,
        "the retry handler is not admitted"
    );
    assert!(
        !session.is_overflow_for_compaction(&local, true, true),
        "a local failure is never an overflow"
    );
    local.failure_source = None;
    assert!(
        session.is_overflow_for_compaction(&local, true, true)
            || session.retry_can_admit_provider(&local).await,
        "without the mark the same wording is a provider failure"
    );
}
#[tokio::test]
async fn a_queued_prompt_keeps_its_client_message_id() {
    // The hub attributes a lane's events from the clientMessageId echoed on the user message_start, so the id has to
    // survive queueing: the queue record keeps it and the message built from it carries it (2026-11-12).
    let session = test_session();
    session.queue_expanded_input(
        "hello".to_string(),
        None,
        StreamingBehavior::FollowUp,
        None,
        Some(InputSource::Interactive),
        Some("sl:C1:1.2".to_string()),
        false,
    );
    let queued = session.state().queued_messages.clone();
    assert_eq!(queued.len(), 1, "the prompt is queued");
    match queued[0].1.try_as_llm() {
        Some(maho_ai::types::Message::User(user)) => {
            assert_eq!(user.client_message_id.as_deref(), Some("sl:C1:1.2"))
        }
        other => panic!("expected a user message, got {other:?}"),
    }
    assert_eq!(
        queued_input_client_message_id(&session.state(), "hello").as_deref(),
        Some("sl:C1:1.2")
    );
}

/// senpi#4064 (ledger row 110): when queued image-only inputs arrive out of order, the delivered one leaves by
/// identity, not by the first empty text. The state-level twin of
/// test/suite/regressions/issue-3588-multi-block-queued-input-leaves-queue.test.ts.
#[test]
fn an_out_of_order_image_only_input_removes_its_own_queue_record() {
    let session = test_session();
    let image = |data: &str| maho_ai::types::ImageContent {
        data: data.to_owned(),
        mime_type: "image/png".to_owned(),
    };
    for data in ["YQ==", "Yg=="] {
        session.queue_expanded_input(
            String::new(),
            Some(vec![image(data)]),
            StreamingBehavior::Steer,
            None,
            Some(InputSource::Interactive),
            None,
            false,
        );
    }
    let queued = session.get_queued_inputs();
    assert_eq!(queued.len(), 2, "both image-only inputs are queued");
    assert!(queued.iter().all(|input| input.text.is_empty()));
    let (first_id, second_id) = (queued[0].queued_id.clone(), queued[1].queued_id.clone());
    let delivered = session
        .state()
        .queued_messages
        .iter()
        .find(|(id, _)| *id == second_id)
        .map(|(_, message)| message.clone())
        .expect("the second image is queued");

    let mode = session.remove_delivered_queued_input(&delivered, "");

    assert_eq!(mode, Some(StreamingBehavior::Steer));
    let remaining: Vec<String> = session
        .get_queued_inputs()
        .iter()
        .map(|input| input.queued_id.clone())
        .collect();
    assert_eq!(remaining, vec![first_id]);
    let state = session.state();
    assert_eq!(
        state.delivered_queued_ids.back().map(String::as_str),
        Some(second_id.as_str())
    );
}

/// senpi#4064: a text input still leaves by text when it has no client id, the first matching one in its mode.
#[test]
fn a_text_input_still_leaves_by_text_without_a_client_id() {
    let session = test_session();
    for text in ["same", "same"] {
        session.queue_expanded_input(
            text.to_string(),
            None,
            StreamingBehavior::FollowUp,
            None,
            Some(InputSource::Interactive),
            None,
            false,
        );
    }
    let queued = session.get_queued_inputs();
    let first_id = queued[0].queued_id.clone();
    let delivered = session
        .state()
        .queued_messages
        .iter()
        .find(|(id, _)| *id == first_id)
        .map(|(_, message)| message.clone())
        .expect("the first text is queued");

    let mode = session.remove_delivered_queued_input(&delivered, "same");

    assert_eq!(mode, Some(StreamingBehavior::FollowUp));
    let remaining: Vec<String> = session
        .get_queued_inputs()
        .iter()
        .map(|input| input.queued_id.clone())
        .collect();
    assert_eq!(remaining.len(), 1);
    assert_ne!(remaining[0], first_id);
}

/// senpi#4064: a message a `message_start` reports need not be the object the queue stored (a rebuild gives a fresh
/// timestamp), so an image-only input leaves through the `clientMessageId` it carries.
#[tokio::test]
async fn an_image_only_input_leaves_by_client_message_id_when_the_message_was_rebuilt() {
    let session = test_session();
    let image = maho_ai::types::ImageContent {
        data: "YQ==".to_owned(),
        mime_type: "image/png".to_owned(),
    };
    session.queue_expanded_input(
        String::new(),
        Some(vec![image.clone()]),
        StreamingBehavior::Steer,
        None,
        Some(InputSource::Interactive),
        Some("img-1".to_string()),
        false,
    );
    let queued_id = session.get_queued_inputs()[0].queued_id.clone();
    // The same input the queue stored, rebuilt as a `message_start` would carry it (a fresh timestamp).
    let stored = session
        .state()
        .queued_messages
        .iter()
        .find(|(id, _)| *id == queued_id)
        .map(|(_, message)| message.clone())
        .expect("the image is queued");
    let rebuilt = match stored.try_as_llm() {
        Some(maho_ai::types::Message::User(user)) => {
            let mut user = user.clone();
            user.timestamp += 1;
            AgentMessage::Llm(maho_ai::types::Message::User(user))
        }
        other => panic!("expected a user message, got {other:?}"),
    };
    assert_ne!(rebuilt, stored, "the rebuilt message is a different object");

    deliver_message_start(&session, rebuilt).await;

    assert!(session.get_queued_inputs().is_empty());
    assert_eq!(
        session
            .state()
            .delivered_queued_ids
            .back()
            .map(String::as_str),
        Some(queued_id.as_str())
    );
}

/// A steer the session queued nothing under delivers no queued input: its `clientMessageId` names no record, so the
/// text fallback must not guess one (senpi#4064).
#[test]
fn a_client_message_id_the_session_never_queued_removes_nothing() {
    let session = test_session();
    session.queue_expanded_input(
        "queued".to_string(),
        None,
        StreamingBehavior::Steer,
        None,
        Some(InputSource::Interactive),
        None,
        false,
    );
    let before = session.get_queued_inputs();
    let stray = make_user_message("queued", None, Some("never-queued".to_string()));

    let mode = session.remove_delivered_queued_input(&stray, "queued");

    assert_eq!(mode, None);
    assert_eq!(session.get_queued_inputs(), before);
}

/// The text mirror and the queued records stay one list: after an image-only removal the steering texts match the
/// records still queued, and each removal settles exactly one text (senpi#4064).
#[tokio::test]
async fn an_image_only_removal_keeps_the_text_mirror_consistent() {
    let session = test_session();
    for data in ["YQ==", "Yg=="] {
        session.queue_expanded_input(
            String::new(),
            Some(vec![maho_ai::types::ImageContent {
                data: data.to_owned(),
                mime_type: "image/png".to_owned(),
            }]),
            StreamingBehavior::Steer,
            None,
            Some(InputSource::Interactive),
            None,
            false,
        );
    }
    let second_id = session.get_queued_inputs()[1].queued_id.clone();
    let delivered = session
        .state()
        .queued_messages
        .iter()
        .find(|(id, _)| *id == second_id)
        .map(|(_, message)| message.clone())
        .expect("the second image is queued");

    deliver_message_start(&session, delivered).await;

    assert_eq!(session.get_steering_messages(), [String::new()]);
    assert_eq!(
        session
            .get_queued_inputs()
            .iter()
            .map(|input| input.text.clone())
            .collect::<Vec<_>>(),
        session.get_steering_messages()
    );
}

/// senpi#4064: with two entries sharing a text, a steer naming the later one by `clientMessageId` removes that one,
/// leaving the earlier entry queued.
#[test]
fn a_client_message_id_removes_the_matching_record_not_the_first_same_text() {
    let session = test_session();
    for (text, client_message_id) in [("same", None), ("same", Some("late-1"))] {
        session.queue_expanded_input(
            text.to_string(),
            None,
            StreamingBehavior::FollowUp,
            None,
            Some(InputSource::Interactive),
            client_message_id.map(str::to_string),
            false,
        );
    }
    let ids: Vec<String> = session
        .get_queued_inputs()
        .iter()
        .map(|input| input.queued_id.clone())
        .collect();
    let delivered = make_user_message("same", None, Some("late-1".to_string()));

    let mode = session.remove_delivered_queued_input(&delivered, "same");

    assert_eq!(mode, Some(StreamingBehavior::FollowUp));
    assert_eq!(
        session
            .get_queued_inputs()
            .iter()
            .map(|input| input.queued_id.clone())
            .collect::<Vec<_>>(),
        vec![ids[0].clone()]
    );
}

/// Delivers one user message through the real `message_start` path a run reports.
async fn deliver_message_start(session: &AgentSession, message: AgentMessage) {
    session
        .process_agent_event(
            maho_agent::types::AgentEvent::MessageStart {
                message,
                streaming: None,
            },
            maho_ai::utils::abort::AbortController::new().signal(),
        )
        .await;
}

/// senpi#3785: an answer the agent asked for queues ahead of the input already waiting, in the text mirror, the
/// native queue and the enqueue order.
#[test]
fn an_input_queued_ahead_goes_before_the_input_already_waiting() {
    let session = test_session();
    for text in ["first", "second"] {
        session.queue_expanded_input(
            text.to_string(),
            None,
            StreamingBehavior::FollowUp,
            None,
            Some(InputSource::Extension),
            None,
            false,
        );
    }
    session.queue_expanded_input(
        "answer".to_string(),
        None,
        StreamingBehavior::FollowUp,
        None,
        Some(InputSource::Extension),
        None,
        true,
    );
    assert_eq!(
        session.get_follow_up_messages(),
        ["answer", "first", "second"]
    );
    let ordered = session.get_queued_input_order();
    assert_eq!(
        ordered
            .iter()
            .map(|input| input.text.as_str())
            .collect::<Vec<_>>(),
        ["answer", "first", "second"]
    );
    let native: Vec<String> = session
        .agent
        .peek_queued_messages(true)
        .iter()
        .map(user_message_text)
        .collect();
    assert_eq!(native, ["answer", "first", "second"]);
}

/// Several inputs that go ahead each get their own order, even once the lowest queued order is 0: an unsigned order
/// cannot go below it, so the queued orders move up and the relative order of everything queued is kept.
#[test]
fn consecutive_ahead_inputs_keep_distinct_sortable_orders() {
    let session = test_session();
    for (text, ahead) in [
        ("first", false),
        ("second", false),
        ("ahead-1", true),
        ("ahead-2", true),
        ("ahead-3", true),
    ] {
        session.queue_expanded_input(
            text.to_string(),
            None,
            StreamingBehavior::FollowUp,
            None,
            Some(InputSource::Extension),
            None,
            ahead,
        );
    }
    let ordered = session.get_queued_input_order();
    // Each later ahead input goes in front of the earlier ones, so the queue reads newest-ahead first.
    assert_eq!(
        ordered
            .iter()
            .map(|input| input.text.as_str())
            .collect::<Vec<_>>(),
        ["ahead-3", "ahead-2", "ahead-1", "first", "second"]
    );
    let mut orders: Vec<u64> = ordered.iter().map(|input| input.enqueue_order).collect();
    let sorted = orders.clone();
    orders.sort_unstable();
    orders.dedup();
    assert_eq!(orders, sorted, "no two queued inputs share an order");
    assert_eq!(orders.len(), 5);
}
#[test]
fn a_queued_text_two_inputs_share_keeps_no_client_message_id() {
    // The message knows only its text, so two queued inputs with the same text cannot be told apart: attributing
    // either would settle the wrong request, so the lookup refuses both (2026-11-12 review).
    let session = test_session();
    for id in ["sl:C1:1.2", "sl:C1:1.3"] {
        session.queue_expanded_input(
            "same".to_string(),
            None,
            StreamingBehavior::FollowUp,
            None,
            Some(InputSource::Interactive),
            Some(id.to_string()),
            false,
        );
    }
    assert_eq!(
        queued_input_client_message_id(&session.state(), "same"),
        None
    );
    // One input alone still resolves, and an unknown text has no id.
    session.queue_expanded_input(
        "only".to_string(),
        None,
        StreamingBehavior::FollowUp,
        None,
        Some(InputSource::Interactive),
        Some("sl:C1:1.4".to_string()),
        false,
    );
    assert_eq!(
        queued_input_client_message_id(&session.state(), "only").as_deref(),
        Some("sl:C1:1.4")
    );
    assert_eq!(
        queued_input_client_message_id(&session.state(), "absent"),
        None
    );
}

fn background_job(id: &str, stopped: &Arc<Mutex<Vec<String>>>) -> maho_ext_api::RunBackgroundJob {
    let (id, stopped) = (id.to_owned(), Arc::clone(stopped));
    maho_ext_api::RunBackgroundJob {
        kind: maho_ext_api::RunBackgroundJobKind::Bash,
        id: id.clone(),
        description: Some(format!("{id} job")),
        stop: Arc::new(
            move |turn_id: Option<String>| -> maho_ext_api::ExtensionFuture<'static, ()> {
                let (id, stopped) = (id.clone(), Arc::clone(&stopped));
                Box::pin(async move {
                    lock(&stopped).push(format!("{id}@{}", turn_id.unwrap_or_default()));
                    Ok::<(), maho_ext_api::ExtensionFailure>(())
                })
            },
        ),
    }
}

/// senpi #6675 `registerRunBackgroundJob` / `stopRunBackgroundJobs`: a job is recorded under the running turn only,
/// `interrupt { background: "stop" }` stops that turn's jobs in start order, and a released job is not stopped.
#[tokio::test]
async fn background_jobs_register_under_the_running_turn_and_stop_by_turn() {
    let session = test_session();
    let stopped = Arc::new(Mutex::new(Vec::new()));
    let turn_id = session.external_admission().turn_epoch().to_string();

    let idle = session.register_run_background_job(background_job("idle", &stopped));
    idle();
    assert_eq!(
        session.stop_run_background_jobs(&turn_id).await,
        maho_ext_api::RunBackgroundStopOutcome::default()
    );

    session.agent_run_active.store(true, Ordering::SeqCst);
    let _first = session.register_run_background_job(background_job("first", &stopped));
    let ended = session.register_run_background_job(background_job("ended", &stopped));
    let _second = session.register_run_background_job(background_job("second", &stopped));
    ended();
    let outcome = session.stop_run_background_jobs(&turn_id).await;

    assert_eq!(
        outcome
            .stopped
            .iter()
            .map(|job| job.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert!(outcome.failed.is_empty());
    assert_eq!(
        *lock(&stopped),
        [format!("first@{turn_id}"), format!("second@{turn_id}")]
    );
    assert_eq!(
        session.stop_run_background_jobs(&turn_id).await,
        maho_ext_api::RunBackgroundStopOutcome::default()
    );
}

#[tokio::test]
async fn the_extension_context_actions_register_background_jobs_through_the_session() {
    let session = test_session();
    session.agent_run_active.store(true, Ordering::SeqCst);
    let actions = SessionExtensionActions(Arc::downgrade(&session.inner));
    let stopped = Arc::new(Mutex::new(Vec::new()));

    let release = maho_ext_api::ExtensionContextActions::register_run_background_job(
        &actions,
        background_job("via-context", &stopped),
    );
    let turn_id = session.external_admission().turn_epoch().to_string();
    let outcome = session.stop_run_background_jobs(&turn_id).await;

    assert_eq!(outcome.stopped.len(), 1);
    assert_eq!(outcome.stopped[0].id, "via-context");
    assert_eq!(
        outcome.stopped[0].description.as_deref(),
        Some("via-context job")
    );
    release();
}

/// senpi#7610/#7444 on the real AgentSession path: the admitted event reaches an extension handler for two consecutive admissions, the resend verdict is on the receipt, and the engine-turn cap keeps a delivery's run from starting and is named in its receipt.
#[tokio::test]
async fn external_admission_wires_the_admitted_event_and_reports_resend_and_cap() {
    let session = test_session();
    let (entered, entered_rx) = tokio::sync::oneshot::channel();
    let entered = Arc::new(Mutex::new(Some(entered)));
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:admitted>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::ExternalMessageAdmitted,
        vec![Arc::new(move |event, _| {
            if let maho_ext_api::ExtensionEvent::ExternalMessageAdmitted { delivery_id, .. } = event
            {
                lock(&recorded).push(delivery_id.clone());
            }
            if let Some(entered) = lock(&entered).take() {
                entered.send(()).expect("setup observer");
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;

    // A start, then a second delivery behind it: with no provider the first start settles at once, so the second queues.
    let first = session
        .admit_external_message(
            &json!({"delivery_id":"d1","text":"one","deliverAs":"followUp"}),
            &json!({}),
        )
        .expect("first");
    assert_eq!(first["kind"], "started");
    assert_eq!(first["queue_position"], 1);
    let second = session
        .admit_external_message(
            &json!({"delivery_id":"d2","text":"two","deliverAs":"followUp"}),
            &json!({}),
        )
        .expect("second");
    assert_ne!(
        second["kind"], "already_admitted",
        "a new id is a new admission"
    );
    assert_eq!(second["queue_position"], 2, "behind the first delivery");
    // Both are announced before any turn takes them: the handler signals the first, the second is already there.
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
        .await
        .expect("admitted event reaches the handler")
        .expect("handler signalled");
    assert_eq!(*lock(&seen), vec!["d1".to_owned(), "d2".to_owned()]);
    // A resend of an id the runtime already holds is answered, never announced again.
    let resend = session
        .admit_external_message(
            &json!({"delivery_id":"d2","text":"two","deliverAs":"followUp"}),
            &json!({}),
        )
        .expect("resend");
    assert_eq!(resend["kind"], "already_admitted");
    assert_eq!(resend["queue_position"], 2);
    assert_eq!(resend["holds"], json!([]));
    assert_eq!(
        *lock(&seen),
        vec!["d1".to_owned(), "d2".to_owned()],
        "no second admission"
    );

    // senpi#7444: a bound of one engine turn per user input caps the next turn on an idle session, and
    // the receipt names that cap. Use a fresh session here so d1's open `start` lane above does not
    // keep the session busy and route cap-1 into the active-run queue instead of the cap gate.
    let capped_session = test_session();
    capped_session.with_session_manager_mut(|manager| {
        manager.append_custom(crate::engine_turn_limit::ENGINE_TURN_START_ENTRY_TYPE, None)
    });
    capped_session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "engineTurns".to_owned(),
            serde_json::json!({"maxPerUserInput": 1}),
        )]))
    });
    let cap = capped_session
        .peer_delivery_cap()
        .expect("one turn per input caps the next engine turn");
    let capped = capped_session
        .admit_external_message(
            &json!({"delivery_id":"cap-1","text":"hi","deliverAs":"followUp"}),
            &json!({}),
        )
        .expect("capped");
    assert_eq!(capped["kind"], "held");
    assert_eq!(capped["engine_turn_cap"], cap);
    assert_eq!(capped["holds"], json!([]), "a cap is not a hold");
    // The cap withholds the run, not the write: the delivery still entered the runtime.
    let pending = capped_session.external_admission().list()["pending"].clone();
    assert!(
        pending
            .as_array()
            .is_some_and(|rows| rows.iter().any(|id| id == "cap-1")),
        "the capped delivery is still recorded: {pending:?}"
    );
    capped_session.dispose().await;
    session.dispose().await;
}

/// senpi#7014 (`6490-peer-delivery-held-session.test.ts`): an unattended hold yields to a peer
/// delivery (carrying held wakes ahead of the delivery), whereas a person's Stop or an interrupted
/// run answers `held` with its hold kinds and keeps the delivery as a held notice until Resume.
#[tokio::test]
async fn peer_delivery_continues_unattended_session_and_answers_held_under_stop_or_interrupted() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    let make_unattended = |responses: Vec<maho_ai::types::AssistantMessage>, interrupted: bool| {
        let provider = faux_provider(RegisterFauxProviderOptions {
            tokens_per_second: Some(0.0),
            ..Default::default()
        })
        .expect("valid faux provider");
        provider.set_responses(responses.into_iter().map(Into::into).collect());
        let streams = faux_streams(provider.core.clone());
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        if interrupted {
            let sid = manager.session_id().to_owned();
            manager.append_custom(
                "session-lifecycle",
                Some(json!({
                    "sessionId": sid, "state": "running", "seq": 2, "epoch": 1, "epochOrigin": "human",
                    "humanInputRevision": 1, "selfSettleEligible": true, "runPaused": false,
                    "since": "2026-11-19T00:00:00.000Z", "role": "root", "rootSessionId": sid,
                    "persisted": true, "runActive": true, "epochSealed": false, "runId": "run-1",
                })),
            );
        }
        let runtime = ModelRuntime::create_sync(crate::model_runtime::CreateModelRuntimeOptions {
            providers: Some(Vec::new()),
            ..Default::default()
        })
        .expect("valid model runtime");
        let session = AgentSession::new(AgentSessionConfig {
            agent: stub_agent(),
            session_manager: manager,
            settings_manager: SettingsManager::from_storage(
                Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
                false,
            ),
            cwd: "/tmp".to_owned(),
            agent_dir: Some("/tmp/maho-agent".to_owned()),
            fallback_now: None,
            retry_random: None,
            scoped_models: Vec::new(),
            favorite_models: Vec::new(),
            flag_values: BTreeMap::new(),
            custom_tools: Vec::new(),
            model_runtime: Some(runtime),
            model_registry: None,
            uses_default_stream_function: Some(false),
            initial_active_tool_names: None,
            default_tool_names: None,
            eval_only_tool_names: None,
            allowed_tool_names: None,
            excluded_tool_names: None,
            base_tools_override: None,
            session_start_event: Some(maho_ext_api::SessionStartEvent {
                sizes_only: false,
                reason: maho_ext_api::SessionReason::Resume,
                initial_model_provenance: None,
                previous_session_file: None,
                attended: Some(false),
            }),
            auto_title_sessions: None,
        })
        .expect("session");
        let mut model_rt = session.model_runtime().clone();
        model_rt.register_native_provider(provider.provider.clone());
        session
            .agent
            .set_model(provider.get_model(Some("faux-1")).expect("model"));
        session
            .agent
            .set_stream_function(Arc::new(move |model, context, options| {
                streams.stream_simple(model, context, options.map(|options| options.simple))
            }));
        session
    };

    // 1. Unattended-only hold: a held monitor wake + peer delivery both run when the delivery admits.
    let unattended = make_unattended(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "done",
            Default::default(),
        )],
        false,
    );
    unattended
        .bind_extensions(ExtensionBindings {
            mode: Some(ExtensionMode::Rpc),
            ..Default::default()
        })
        .await;
    assert!(unattended.paused());
    let (idle_tx, mut idle_rx) = tokio::sync::mpsc::unbounded_channel();
    let _sub = unattended.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::AgentIdle) {
            let _ = idle_tx.send(());
        }
    }));
    unattended
        .send_custom_message(
            maho_ext_api::CustomMessage {
                custom_type: "senpi-monitor:bg".into(),
                content: vec![maho_ext_api::ToolContent::text("monitor fired")],
                display: true,
                details: None,
            },
            maho_ext_api::SendMessageOptions {
                trigger_turn: true,
                deliver_as: Some(maho_ext_api::DeliverAs::FollowUp),
            },
        )
        .await
        .expect("held monitor");
    assert_eq!(unattended.paused_notice_count(), 1);
    let started = unattended
        .admit_external_message(
            &json!({"delivery_id": "ny1", "text": "peer continue", "deliverAs": "followUp"}),
            &json!({}),
        )
        .expect("admit unattended");
    assert_eq!(started["kind"], "started");
    tokio::time::timeout(std::time::Duration::from_secs(5), idle_rx.recv())
        .await
        .expect("unattended peer turn settled")
        .expect("idle channel open");
    assert!(!unattended.paused());
    assert_eq!(
        unattended.external_admission().list()["emitted"],
        json!(["ny1"])
    );
    let types: Vec<String> = unattended
        .messages()
        .iter()
        .filter_map(|m| match m {
            AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(c)) => {
                Some(c.custom_type.clone())
            }
            _ => None,
        })
        .collect();
    let monitor_pos = types
        .iter()
        .position(|t| t == "senpi-monitor:bg")
        .expect("monitor");
    let delivery_pos = types
        .iter()
        .position(|t| t == crate::extensions::session_control_types::SESSION_CONTROL_DELIVERY_TYPE)
        .expect("delivery");
    assert!(monitor_pos < delivery_pos, "{types:?}");
    unattended.dispose().await;

    // 2. Stop hold: answered `held`, kept as a notice until Resume delivers it.
    let stopped = make_unattended(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "resumed",
            Default::default(),
        )],
        false,
    );
    stopped
        .bind_extensions(ExtensionBindings {
            mode: Some(ExtensionMode::Rpc),
            ..Default::default()
        })
        .await;
    lock(&stopped.engine_turn_hold).add_hold(
        crate::engine_turn_hold::HoldKind::SessionHold,
        Some("session_hold:1"),
        None,
    );
    let held = stopped
        .admit_external_message(
            &json!({"delivery_id": "ny2", "text": "are you there?", "deliverAs": "followUp"}),
            &json!({}),
        )
        .expect("admit stop held");
    assert_eq!(held["kind"], "held");
    let holds = held["holds"].as_array().expect("holds array");
    assert!(holds.iter().any(|h| h == "session_hold"), "{held}");
    assert_eq!(
        stopped.external_admission().list()["pending"],
        json!(["ny2"])
    );
    assert_eq!(stopped.external_admission().list()["emitted"], json!([]));
    stopped.resume_session().await.expect("resume");
    assert!(!stopped.paused());
    assert_eq!(
        stopped.external_admission().list()["emitted"],
        json!(["ny2"])
    );
    stopped.dispose().await;

    // 3. Interrupted run: answered `held`, never continues on peer delivery.
    let interrupted = make_unattended(vec![], true);
    interrupted
        .bind_extensions(ExtensionBindings {
            mode: Some(ExtensionMode::Rpc),
            ..Default::default()
        })
        .await;
    let held_int = interrupted
        .admit_external_message(
            &json!({"delivery_id": "ny3", "text": "peer after crash", "deliverAs": "followUp"}),
            &json!({}),
        )
        .expect("admit interrupted held");
    assert_eq!(held_int["kind"], "held");
    let holds_int = held_int["holds"].as_array().expect("holds array");
    assert!(holds_int.iter().any(|h| h == "session_hold"), "{held_int}");
    assert_eq!(
        interrupted.external_admission().list()["pending"],
        json!(["ny3"])
    );
    assert_eq!(
        interrupted.external_admission().list()["emitted"],
        json!([])
    );
    interrupted.dispose().await;
}

/// senpi#7104 (a9999c8678): a guarded notice-only resume reports `turnStarted` only after final
/// admission. A Stop landing while the wake waits at the admission hook keeps the notice held and
/// the answer names the refusal; no receipt is persisted for it (checked directly below, not via the
/// retry, whose fresh guard check would refuse again on its own), and no `session-resumed` message
/// is delivered. The positive path reports the admitted wake the same way.
#[tokio::test]
async fn guarded_notice_only_resume_reports_final_admission_refusal_not_a_started_turn() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("unexpected", Default::default()).into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let session = test_session_with_stream_function(false);
    let mut model_rt = session.model_runtime().clone();
    model_rt.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));
    session
        .bind_extensions(ExtensionBindings {
            mode: Some(ExtensionMode::Rpc),
            ..Default::default()
        })
        .await;
    session.hold_automatic_turns();
    // A monitor wake held as a notice under the unattended hold, as in the test above.
    session
        .send_custom_message(
            maho_ext_api::CustomMessage {
                custom_type: "senpi-monitor:bg".into(),
                content: vec![maho_ext_api::ToolContent::text("monitor fired")],
                display: true,
                details: None,
            },
            maho_ext_api::SendMessageOptions {
                trigger_turn: true,
                deliver_as: Some(maho_ext_api::DeliverAs::FollowUp),
            },
        )
        .await
        .expect("held monitor");
    assert_eq!(session.paused_notice_count(), 1);
    // Hold the released wake inside the admission hook so the Stop lands while the wake waits at
    // its final admission, not before the spawned resume even starts (senpi#7104).
    let entered = Arc::new(tokio::sync::Notify::new());
    let hold = Arc::new(tokio::sync::Notify::new());
    let entered_hook = entered.clone();
    let hold_hook = hold.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:guarded-resume-admission-gate>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![Arc::new(move |_event, _| {
            let entered = entered_hook.clone();
            let hold = hold_hook.clone();
            Box::pin(async move {
                entered.notify_one();
                hold.notified().await;
                Ok::<_, maho_ext_api::ExtensionFailure>(maho_ext_api::EventResult::None)
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let seq = session.pause_seq();
    let guarded = session.clone();
    let resume = tokio::spawn(async move {
        guarded
            .begin_resume(&json!({
                "unlessStopped": true,
                "expectedSeq": seq,
                "effectId": "notice-only",
            }))
            .await
    });
    // The Stop lands while the released wake is parked at the admission hook.
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("wake entered the admission hook");
    session.stop_for_run();
    hold.notify_one();
    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), resume)
        .await
        .expect("bounded resume")
        .expect("resume task")
        .expect("resume answer");
    assert_eq!(answer["resumed"], json!(false), "{answer}");
    assert_eq!(answer["turnStarted"], json!(false), "{answer}");
    assert_eq!(answer["deliveredNotices"], json!(0), "{answer}");
    assert_eq!(session.paused_notice_count(), 1);
    assert!(session.automatic_input_hold_live());
    assert!(
        !session.messages().iter().any(|m| {
            matches!(m, AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(c)) if c.custom_type == "session-resumed")
        }),
        "no session-resumed message"
    );
    // No receipt was persisted for the refused resume, so nothing can replay under this effectId.
    let receipt = session.with_session_manager(|manager| {
        manager.entries_of_types(&["custom"]).iter().any(|entry| {
            entry["customType"] == "session-resume-effect"
                && entry["data"]["effectId"] == "notice-only"
        })
    });
    assert!(
        !receipt,
        "refused resume left no session-resume-effect receipt"
    );
    // Only a resume that went ahead is persisted under its effectId: a retry is refused again, not a started turn.
    let retry = session
        .begin_resume(&json!({
            "unlessStopped": true,
            "expectedSeq": session.pause_seq(),
            "effectId": "notice-only",
        }))
        .await
        .expect("retry answer");
    assert_eq!(retry["resumed"], json!(false), "{retry}");
    assert_eq!(retry["turnStarted"], json!(false), "{retry}");
    session.dispose().await;
}

/// senpi#7104 (review of #347): the positive guarded notice path. The admission hook lets the wake through, so
/// the resume reports the turn it started and the notices it actually delivered, and waits for idle.
#[tokio::test]
async fn guarded_notice_resume_reports_the_admitted_turn() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("continued", Default::default()).into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let session = test_session_with_stream_function(false);
    let mut model_rt = session.model_runtime().clone();
    model_rt.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));
    session
        .bind_extensions(ExtensionBindings {
            mode: Some(ExtensionMode::Rpc),
            ..Default::default()
        })
        .await;
    session.hold_automatic_turns();
    session
        .send_custom_message(
            maho_ext_api::CustomMessage {
                custom_type: "senpi-monitor:bg".into(),
                content: vec![maho_ext_api::ToolContent::text("monitor fired")],
                display: true,
                details: None,
            },
            maho_ext_api::SendMessageOptions {
                trigger_turn: true,
                deliver_as: Some(maho_ext_api::DeliverAs::FollowUp),
            },
        )
        .await
        .expect("held monitor");
    assert_eq!(session.paused_notice_count(), 1);
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        session.begin_resume(&json!({
            "unlessStopped": true,
            "expectedSeq": session.pause_seq(),
            "effectId": "notice-admitted",
        })),
    )
    .await
    .expect("bounded resume")
    .expect("resume answer");
    assert_eq!(answer["resumed"], json!(true), "{answer}");
    assert_eq!(answer["turnStarted"], json!(true), "{answer}");
    assert_eq!(answer["deliveredNotices"], json!(1), "{answer}");
    assert_eq!(answer["deliveredHeldInputs"], json!(0), "{answer}");
    tokio::time::timeout(std::time::Duration::from_secs(10), session.wait_for_idle())
        .await
        .expect("bounded idle");
    assert_eq!(session.paused_notice_count(), 0);
    // The admitted resume's receipt is persisted under its effectId.
    let receipt = session.with_session_manager(|manager| {
        manager.entries_of_types(&["custom"]).iter().any(|entry| {
            entry["customType"] == "session-resume-effect"
                && entry["data"]["effectId"] == "notice-admitted"
                && entry["data"]["answer"]["turnStarted"] == true
        })
    });
    assert!(receipt, "admitted resume persisted its receipt");
    session.dispose().await;
}

/// senpi#7104 (review of #347): a guarded resume that only has held input starts that input's own turn, so the
/// answer reports `turnStarted` together with the inputs it handed over, never `deliveredHeldInputs` without a turn.
#[tokio::test]
async fn guarded_held_input_only_resume_reports_the_turn_it_started() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("continued", Default::default()).into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let session = test_session_with_stream_function(false);
    let mut model_rt = session.model_runtime().clone();
    model_rt.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));
    session
        .bind_extensions(ExtensionBindings {
            mode: Some(ExtensionMode::Rpc),
            ..Default::default()
        })
        .await;
    session.hold_automatic_turns();
    session
        .hold_input(json!({"inputId": "held-1", "revision": 0, "text": "continue the plan"}))
        .expect("held input");
    assert_eq!(session.paused_notice_count(), 0);
    assert_eq!(session.paused_held_input_count(), 1);
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        session.begin_resume(&json!({"unlessStopped": true, "expectedSeq": session.pause_seq()})),
    )
    .await
    .expect("bounded resume")
    .expect("resume answer");
    assert_eq!(answer["resumed"], json!(true), "{answer}");
    assert_eq!(answer["turnStarted"], json!(true), "{answer}");
    assert_eq!(answer["deliveredHeldInputs"], json!(1), "{answer}");
    assert_eq!(answer["deliveredNotices"], json!(0), "{answer}");
    tokio::time::timeout(std::time::Duration::from_secs(10), session.wait_for_idle())
        .await
        .expect("bounded idle");
    session.dispose().await;
}

#[tokio::test]
async fn abort_cancels_prompt_stuck_in_before_agent_start_and_emits_session_abort() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "should-never-run",
            Default::default(),
        )],
        0,
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_hook = entered.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:hung-before-agent-start>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![Arc::new(move |_event, _| {
            let entered = entered_hook.clone();
            Box::pin(async move {
                entered.notify_one();
                std::future::pending::<
                    Result<maho_ext_api::EventResult, maho_ext_api::ExtensionFailure>,
                >()
                .await
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;

    let session_abort_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = session_abort_seen.clone();
    let _sub = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::SessionAbort) {
            seen.store(true, Ordering::SeqCst);
        }
    }));

    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    let prompt_session = session.clone();
    let prompt_task = tokio::spawn(async move {
        prompt_session
            .prompt(
                "hello",
                PromptOptions {
                    streaming_behavior: Some(StreamingBehavior::Steer),
                    ..Default::default()
                },
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_wait)
        .await
        .expect("before_agent_start entered");

    tokio::time::timeout(std::time::Duration::from_secs(5), session.stop())
        .await
        .expect("stop must cancel hung before_agent_start without waiting forever");
    let disposition = tokio::time::timeout(std::time::Duration::from_secs(5), prompt_task)
        .await
        .expect("prompt task must settle after stop")
        .expect("join")
        .expect("clean cancellation");
    assert_eq!(disposition, PromptDisposition::Handled);
    assert!(
        session_abort_seen.load(Ordering::SeqCst),
        "aborting pre-agent prompt preparation must emit SessionAbort"
    );
    assert!(
        session.messages().is_empty(),
        "provider turn must never start after pre-agent abort"
    );
    session.dispose().await;
}

#[tokio::test]
async fn new_session_cancels_in_flight_prompt_preparation_without_racing() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "should-never-run",
            Default::default(),
        )],
        0,
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_hook = entered.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:hung-before-agent-start-new>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![Arc::new(move |_event, _| {
            let entered = entered_hook.clone();
            Box::pin(async move {
                entered.notify_one();
                std::future::pending::<
                    Result<maho_ext_api::EventResult, maho_ext_api::ExtensionFailure>,
                >()
                .await
            })
        })],
    );
    let mut runner = maho_ext_host::ExtensionRunner::new(
        vec![extension],
        Default::default(),
        Default::default(),
        test_extension_context(&session),
    );
    runner.set_runtime_factory(Arc::new(move |context| {
        Box::pin(async move {
            Ok(maho_ext_host::ExtensionRunner::new(
                Vec::new(),
                Default::default(),
                Default::default(),
                context,
            ))
        })
    }));
    session.set_extension_runner(runner).await;

    let before_id = session.session_id();
    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    let prompt_session = session.clone();
    let prompt_task = tokio::spawn(async move {
        prompt_session
            .prompt(
                "old prompt",
                PromptOptions {
                    streaming_behavior: Some(StreamingBehavior::Steer),
                    ..Default::default()
                },
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_wait)
        .await
        .expect("before_agent_start entered");

    let replaced =
        tokio::time::timeout(std::time::Duration::from_secs(5), session.new_session(None))
            .await
            .expect("new_session must not hang behind pre-agent prompt preparation")
            .expect("new_session");
    assert!(replaced);
    assert_ne!(session.session_id(), before_id);

    let disposition = tokio::time::timeout(std::time::Duration::from_secs(5), prompt_task)
        .await
        .expect("cancelled prompt must finish")
        .expect("join")
        .expect("clean cancellation");
    assert_eq!(disposition, PromptDisposition::Handled);
    assert!(
        session.messages().is_empty(),
        "new session must remain empty after cancelling the old prompt"
    );
    session.dispose().await;
}

#[tokio::test]
async fn second_interactive_steer_prompt_queues_while_first_prompt_prepares() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "ok",
            Default::default(),
        )],
        0,
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let entered_hook = entered.clone();
    let release_hook = release.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:slow-before-agent-start>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![Arc::new(move |_event, _| {
            let entered = entered_hook.clone();
            let release = release_hook.clone();
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                Ok(maho_ext_api::EventResult::None)
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;

    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    let first_session = session.clone();
    let first = tokio::spawn(async move {
        first_session
            .prompt(
                "first",
                PromptOptions {
                    streaming_behavior: Some(StreamingBehavior::Steer),
                    ..Default::default()
                },
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_wait)
        .await
        .expect("first prompt entered preparation");

    // Second interactive prompt (also passing Steer) must queue immediately instead of
    // blocking on `prompt_admission.lock().await` for the duration of the first turn.
    let second = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        session.prompt(
            "second",
            PromptOptions {
                streaming_behavior: Some(StreamingBehavior::Steer),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("second steer prompt must not block behind prompt_admission")
    .expect("queued");
    assert_eq!(second, PromptDisposition::Queued);

    session.stop().await;
    release.notify_waiters();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), first)
        .await
        .expect("first prompt settles");
    session.dispose().await;
}

#[tokio::test]
async fn prompt_size_prefix_request_does_not_hold_extension_runner_lock_across_await() {
    let session = test_session();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let entered_hook = entered.clone();
    let release_hook = release.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:preview-safe-slow>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handler_options.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![maho_ext_api::ExtensionHandlerOptions {
            preview_safe: true,
            policy_safe: false,
            mutates_messages: None,
            tools: None,
        }],
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![Arc::new(move |_event, _| {
            let entered = entered_hook.clone();
            let release = release_hook.clone();
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                Ok(maho_ext_api::EventResult::None)
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;

    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    let controller = maho_ai::utils::abort::AbortController::new();
    let prefix_session = session.clone();
    let signal = controller.signal();
    let prefix_task =
        tokio::spawn(async move { prefix_session.prompt_size_prefix_request(signal).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_wait)
        .await
        .expect("preview before_agent_start entered");

    // While the preview pass is suspended inside `emit_before_agent_start_observed`,
    // callers needing `extension_runner.lock()` must not block.
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        session.tool_renderers_snapshot(),
    )
    .await
    .expect("tool_renderers_snapshot must not block behind prompt_size_prefix_request");

    controller.abort(None);
    release.notify_waiters();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), prefix_task)
        .await
        .expect("prefix task completes");
    session.dispose().await;
}

#[tokio::test]
async fn abort_keep_queued_delivers_queued_follow_up_after_the_aborted_run() {
    // senpi#5239/#7861: an extension abort stops the turn, not input already submitted behind it.
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let session = keep_queued_session(Some(started));
    let interrupt = async {
        starts.recv().await.expect("the first request started");
        session
            .follow_up("queued while running", None, QueuedInputOptions::default())
            .await
            .expect("follow up");
        assert_eq!(session.get_follow_up_messages(), ["queued while running"]);
        session.abort_keep_queued().await;
    };
    let (_prompted, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.prompt("start", Default::default()), interrupt)
    })
    .await
    .expect("the abort ends the held run");
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("bounded idle");
    assert!(
        session.get_follow_up_messages().is_empty(),
        "queue delivered"
    );
    let texts: Vec<String> = session
        .messages()
        .into_iter()
        .filter_map(|message| match message {
            AgentMessage::Llm(maho_ai::types::Message::User(user)) => Some(match user.content {
                maho_ai::types::UserContent::Text(text) => text,
                maho_ai::types::UserContent::Blocks(blocks) => blocks
                    .iter()
                    .filter_map(|block| match block {
                        maho_ai::types::ContentBlock::Text(content) => Some(content.text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
            }),
            _ => None,
        })
        .collect();
    assert!(
        texts
            .iter()
            .any(|text| text.contains("queued while running"))
    );
}

#[tokio::test]
async fn abort_keep_queued_keeps_the_queue_waiting_under_a_stop_hold() {
    // Gate MEDIUM: hold a prompt in flight so delivery is gated by the hold,
    // not by had_run/has_queued alone.
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let session = keep_queued_session(Some(started));
    let interrupt = async {
        starts.recv().await.expect("first request started");
        assert!(
            session.agent_run_active.load(Ordering::SeqCst),
            "run must be active for this test to exercise the hold gate"
        );
        session
            .follow_up("held by stop", None, QueuedInputOptions::default())
            .await
            .expect("follow up");
        session.stop_for_run();
        assert!(session.automatic_input_hold_live());
        session.abort_keep_queued().await;
        // Still queued: the live Stop hold blocks delivery.
        assert_eq!(session.get_follow_up_messages(), ["held by stop"]);
    };
    let (_prompted, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.prompt("start", Default::default()), interrupt)
    })
    .await
    .expect("bounded held abort");
    // Release the stop hold; the queued follow-up must now deliver exactly once.
    session
        .with_run_holds(|holds| holds.release_direct_stops())
        .expect("release stop hold");
    assert!(!session.automatic_input_hold_live());
    session.abort_keep_queued().await;
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("bounded idle");
    assert!(
        session.get_follow_up_messages().is_empty(),
        "queue delivered after hold release"
    );
}

/// senpi#7861 merge-gate (MEDIUM 3): the hold a person's Stop-with-keepQueued leaves behind must be
/// released by an explicit `resume_session`, and the kept follow-up delivers exactly once — the count of
/// its user messages in the transcript is 1 after the kept run and still 1 after `resume_session`.
#[tokio::test]
async fn resume_session_releases_the_stop_hold_left_by_a_keep_queued_stop() {
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let session = keep_queued_session(Some(started));
    let stop = async {
        starts.recv().await.expect("first request started");
        // A person's follow-up (RPC input from a user-attributed connection), so the Stop keeps it.
        session
            .follow_up(
                "held by stop until resume",
                None,
                QueuedInputOptions {
                    source: Some(InputSource::Rpc),
                    person_started: true,
                    ..Default::default()
                },
            )
            .await
            .expect("follow up");
        // A person's Stop: stamp the run hold, then keep-queued abort the running turn.
        session.stop_for_run();
        assert!(session.automatic_input_hold_live());
        session.abort_keep_queued().await;
        assert_eq!(
            session.get_follow_up_messages(),
            ["held by stop until resume"]
        );
    };
    let (_prompted, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.prompt("start", Default::default()), stop)
    })
    .await
    .expect("bounded held stop");
    assert!(session.automatic_input_hold_live(), "the Stop hold is live");
    // The kept run: the RPC Stop arm releases `KeptPersonInput` after its own work, which continues the
    // person's kept queue through the Stop's hold (`automatic_input_hold_live_after_stop` excludes it).
    let parked = session.continue_kept_person_queue().await;
    assert!(parked.is_empty());
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("bounded idle");
    assert!(
        session.get_follow_up_messages().is_empty(),
        "the kept follow-up ran"
    );
    assert!(
        session.automatic_input_hold_live(),
        "the kept run leaves the Stop hold in place"
    );
    // Exactly once: the kept follow-up reached the conversation one time during the kept run. Zero would
    // mean it was silently dropped; two would mean it was replayed.
    let held_after_kept_run = session
        .messages()
        .iter()
        .filter(|message| user_message_text(message) == "held by stop until resume")
        .count();
    assert_eq!(
        held_after_kept_run, 1,
        "the kept follow-up delivered exactly once by the kept run"
    );
    session.resume_session().await.expect("resume");
    assert!(
        !session.automatic_input_hold_live(),
        "resume releases the Stop hold"
    );
    assert!(!session.paused(), "resume unpauses the session");
    // Exactly once after resume too: releasing the hold must not deliver the kept follow-up a second time.
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("bounded idle after resume");
    let held_after_resume = session
        .messages()
        .iter()
        .filter(|message| user_message_text(message) == "held by stop until resume")
        .count();
    assert_eq!(
        held_after_resume, 1,
        "resume must not deliver the kept follow-up again"
    );
    assert!(
        session.get_follow_up_messages().is_empty(),
        "nothing remains queued after resume"
    );
}

#[tokio::test]
async fn abort_keep_queued_without_a_queue_is_a_noop_abort() {
    let session = keep_queued_session(None);
    session.abort_keep_queued().await;
    assert!(session.get_follow_up_messages().is_empty());
    assert_eq!(session.pending_message_count(), 0);
}

/// With `hold_first`, the first provider request stays open (until an abort tears it down) and reports its start.
fn keep_queued_session(hold_first: Option<tokio::sync::mpsc::UnboundedSender<()>>) -> AgentSession {
    let responses = vec![
        maho_ai::providers::faux::faux_assistant_message(
            "first answer",
            maho_ai::providers::faux::FauxAssistantMessageOptions::default(),
        ),
        maho_ai::providers::faux::faux_assistant_message(
            "answered the queued message",
            maho_ai::providers::faux::FauxAssistantMessageOptions::default(),
        ),
    ];
    let provider = maho_ai::providers::faux::faux_provider(
        maho_ai::providers::faux::RegisterFauxProviderOptions {
            tokens_per_second: Some(0.0),
            ..Default::default()
        },
    )
    .expect("faux provider");
    provider.set_responses(responses.into_iter().map(Into::into).collect());
    let streams = maho_ai::providers::faux::faux_streams(provider.core.clone());
    let held = std::sync::atomic::AtomicBool::new(false);
    let session = test_session_with_stream_function(false);
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            if let Some(started) = &hold_first
                && !held.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let _ = started.send(());
                return maho_ai::types::AssistantMessageEventStream::assistant();
            }
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));
    session
}

#[tokio::test]
async fn extension_ctx_abort_user_delivers_queued_follow_up_exactly_once() {
    // Gate M8: ExtensionContext::abort(User) without a bound handler must keep-queued deliver.
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let session = keep_queued_session(Some(started));
    let context = test_extension_context(&session);
    let interrupt = async {
        starts.recv().await.expect("first request started");
        session
            .follow_up("ctx abort queued", None, QueuedInputOptions::default())
            .await
            .expect("follow up");
        context
            .abort(Some(maho_ext_api::AbortSource::User))
            .expect("ctx abort");
    };
    let (_prompted, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.prompt("start", Default::default()), interrupt)
    })
    .await
    .expect("bounded ctx abort delivery");
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("bounded idle");
    assert!(session.get_follow_up_messages().is_empty());
    let queued_starts = session
        .messages()
        .iter()
        .filter(|message| message.role() == "user")
        .filter(|message| format!("{:?}", message).contains("ctx abort queued"))
        .count();
    assert_eq!(queued_starts, 1, "queued follow-up delivered exactly once");
}

#[tokio::test]
async fn handler_keep_queued_abort_begins_inline_and_never_aborts_the_delivered_turn() {
    // Gate275 confirm MEDIUM: the TUI abort handler (sync) must begin the abort and sample the
    // live run before it returns, spawning only the finish+deliver tail. A late begin from a
    // spawned whole-abort could land on the turn the queue starts next.
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let session = keep_queued_session(Some(started));
    let interrupt = async {
        starts.recv().await.expect("first request started");
        session
            .follow_up(
                "queued behind handler abort",
                None,
                QueuedInputOptions::default(),
            )
            .await
            .expect("follow up");
        let before = session.user_abort_generation.load(Ordering::SeqCst);
        // No await between the handler call and the asserts: the spawned tail cannot have
        // begun anything, so these observe the handler's own synchronous effect.
        session.begin_and_spawn_keep_queued_abort(Some(tokio::runtime::Handle::current()));
        assert_eq!(
            session.user_abort_generation.load(Ordering::SeqCst),
            before + 1,
            "abort begun before the handler returned"
        );
        assert!(session.state().user_aborted);
        before
    };
    let (_prompted, before) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.prompt("start", Default::default()), interrupt)
    })
    .await
    .expect("bounded handler abort");
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("bounded idle");
    assert!(
        session.get_follow_up_messages().is_empty(),
        "queue delivered"
    );
    assert_eq!(
        session.user_abort_generation.load(Ordering::SeqCst),
        before + 1,
        "exactly one abort began; none landed on the delivered turn"
    );
    // The held first request never consumed a faux response, so the delivered turn's reply
    // text is fixture-order dependent; identify it structurally instead: the replies that
    // follow the (single) delivered queued user message.
    let messages = session.messages();
    let queued_positions: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| {
            message.role() == "user"
                && format!("{message:?}").contains("queued behind handler abort")
        })
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        queued_positions.len(),
        1,
        "queued follow-up delivered exactly once"
    );
    let delivered: Vec<StopReason> = messages[queued_positions[0] + 1..]
        .iter()
        .filter_map(|message| match message {
            AgentMessage::Llm(maho_ai::types::Message::Assistant(assistant)) => {
                Some(assistant.stop_reason)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        delivered,
        [StopReason::Stop],
        "delivered turn ran once to completion"
    );
}

#[tokio::test]
async fn extension_ctx_abort_user_routes_through_bound_handler() {
    // Gate M8: with a bound abort_handler, ctx.abort(User) must invoke it (TUI path).
    let session = keep_queued_session(None);
    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = called.clone();
    session
        .bind_extensions(ExtensionBindings {
            abort_handler: Some(Arc::new(move || {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            })),
            ..Default::default()
        })
        .await;
    let context = test_extension_context(&session);
    context
        .abort(Some(maho_ext_api::AbortSource::User))
        .expect("ctx abort");
    assert!(
        called.load(std::sync::atomic::Ordering::SeqCst),
        "bound handler invoked"
    );
}

#[test]
fn extension_ctx_abort_user_off_runtime_retains_pending_finish() {
    // Gate M1/M8: off-runtime begin must retain the finish step, never drop it.
    // Runs on a plain thread (no tokio runtime entered).
    let session = keep_queued_session(None);
    let context = test_extension_context(&session);
    context
        .abort(Some(maho_ext_api::AbortSource::User))
        .expect("off-runtime ctx abort");
    let retained =
        lock(&session.pending_user_abort_finish).is_some() || session.state().user_aborted;
    assert!(retained, "pending abort retained or begun synchronously");
}

#[tokio::test]
async fn normal_abort_after_keep_queued_still_suppresses_drain() {
    // Gate M2: a normal abort after a keep-queued abort must suppress drain (no sticky flag).
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let session = keep_queued_session(Some(started));
    let keep_abort = async {
        starts.recv().await.expect("first request started");
        session
            .follow_up(
                "held after normal abort",
                None,
                QueuedInputOptions::default(),
            )
            .await
            .expect("follow up");
        session.abort_keep_queued().await;
    };
    let (_prompted, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.prompt("start", Default::default()), keep_abort)
    })
    .await
    .expect("bounded keep-queued abort");
    // Queue was delivered by keep-queued; a subsequent normal abort must not resurrect it.
    session.abort().await;
    assert!(session.get_follow_up_messages().is_empty());
}

#[tokio::test]
async fn forced_continuation_failure_preserves_the_queue() {
    // Gate M7: a refused continuation after keep-queued abort keeps queued input waiting.
    let session = keep_queued_session(None);
    session
        .follow_up("must survive refusal", None, QueuedInputOptions::default())
        .await
        .expect("follow up");
    session.stop_for_run();
    session.abort_keep_queued().await;
    assert_eq!(
        session.get_follow_up_messages(),
        ["must survive refusal"],
        "queue preserved when continuation is refused under a hold"
    );
}

#[tokio::test]
async fn no_handle_ctx_abort_retains_single_pending_and_delivers_once() {
    // Gate HIGH: with no runtime handle anywhere, ctx.abort(User) must retain
    // exactly one pending (single-owner begin) and deliver exactly once when
    // the next async entry completes it. Runs off-runtime (plain thread entry
    // is exercised via the sync-begin path; async completion via wait_for_idle).
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let session = keep_queued_session(Some(started));
    let context = test_extension_context(&session);
    let interrupt = async {
        starts.recv().await.expect("first request started");
        session
            .follow_up("no-handle queued", None, QueuedInputOptions::default())
            .await
            .expect("follow up");
        // Synchronous off-runtime-style begin (no spawn): handler entry point.
        session.abort_via_handler_sync_begin();
        let retained = lock(&session.pending_user_abort_finish).is_some();
        assert!(
            retained,
            "exactly one pending retained by single-owner begin"
        );
        let _ = context;
    };
    let (_prompted, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.prompt("start", Default::default()), interrupt)
    })
    .await
    .expect("bounded sync-begin abort");
    // Next async entry completes the retained pending with delivery.
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("bounded idle");
    assert!(
        session.get_follow_up_messages().is_empty(),
        "no-handle retained pending delivered the queue"
    );
    let queued_starts = session
        .messages()
        .iter()
        .filter(|message| message.role() == "user")
        .filter(|message| format!("{:?}", message).contains("no-handle queued"))
        .count();
    assert_eq!(queued_starts, 1, "delivered exactly once");
    assert!(
        lock(&session.pending_user_abort_finish).is_none(),
        "pending consumed exactly once"
    );
}

// senpi#6524 / omo#13243: every fallback switch and its revert is written where the model reads it.
// Port of packages/coding-agent/test/suite/model-fallback-switch-marker.test.ts.
mod model_switch_marker {
    use super::*;
    use maho_ai::providers::faux::{FauxCore, FauxModelDefinition, FauxResponseStep};

    const PRIMARY: &str = "faux/faux-1";
    const FALLBACK: &str = "faux/faux-2";

    type RecordedCalls = Arc<Mutex<Vec<(String, maho_ai::types::Context)>>>;

    fn overloaded() -> maho_ai::types::AssistantMessage {
        maho_ai::providers::faux::faux_assistant_message(
            "",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some("overloaded_error".to_owned()),
                ..Default::default()
            },
        )
    }

    fn answered(text: &str) -> maho_ai::types::AssistantMessage {
        maho_ai::providers::faux::faux_assistant_message(text, Default::default())
    }

    /// A session over a faux provider carrying `faux-1` (primary) and `faux-2` (chain target), with
    /// `retry` settings seeded and every request recorded. `now` drives the fallback clock.
    /// The retry settings this module needs: one chain from the primary to the fallback.
    fn retry_settings(extra: serde_json::Value) -> serde_json::Value {
        let mut settings = json!({
            "enabled": true, "baseDelayMs": 1, "maxRetries": 0, "modelFallback": true,
            "fallbackChains": {"faux/faux-1": ["faux/faux-2"]},
        });
        if let (Some(settings), Some(extra)) = (settings.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                settings.insert(key.clone(), value.clone());
            }
        }
        settings
    }

    fn fallback_session(
        retry: serde_json::Value,
        now: Option<Arc<dyn Fn() -> f64 + Send + Sync>>,
        flag_values: BTreeMap<String, FlagValue>,
    ) -> (AgentSession, RecordedCalls, Arc<FauxCore>) {
        use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
        let provider = faux_provider(RegisterFauxProviderOptions {
            tokens_per_second: Some(0.0),
            models: Some(
                ["faux-1", "faux-2"]
                    .map(|id| FauxModelDefinition {
                        id: id.into(),
                        ..Default::default()
                    })
                    .into(),
            ),
            ..Default::default()
        })
        .expect("valid faux provider");
        let calls: RecordedCalls = Arc::default();
        let recorded = calls.clone();
        let streams = faux_streams(provider.core.clone());
        let runtime = ModelRuntime::create_sync(crate::model_runtime::CreateModelRuntimeOptions {
            providers: Some(vec![provider.provider.clone()]),
            ..Default::default()
        })
        .expect("valid model runtime");
        runtime
            .credentials
            .set("faux", Some(json!({"type":"api_key","key":"faux-test"})))
            .expect("stored auth");
        // Seeded before the session applies its flags, as senpi's harness does: a later `set` clears the
        // `retry` override a `--no-model-fallback` flag puts there.
        let mut settings_manager = SettingsManager::from_storage(
            Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
            false,
        );
        settings_manager
            .set(
                crate::settings_manager::SettingsScope::Global,
                &serde_json::from_value(json!({"retry": retry})).expect("settings"),
            )
            .expect("save settings");
        settings_manager.apply_overrides(&Map::from_iter([(
            "compaction".to_owned(),
            json!({"keepRecentTokens": 1, "reserveTokens": 0}),
        )]));
        // The SDK hands its agent a conversion that keeps a custom message as a user turn (sdk.rs `convert_to_llm`,
        // as senpi's harness does); the agent-core default drops it, so no marker would reach a request.
        let agent = stub_agent();
        agent.set_convert_to_llm(Arc::new(|messages: Vec<AgentMessage>| {
            Box::pin(async move { maho_agent::harness::messages::convert_to_llm(messages) })
        }));
        let session = AgentSession::new(AgentSessionConfig {
            agent,
            session_manager: SessionManager::in_memory("/tmp", None, None),
            settings_manager,
            cwd: "/tmp".to_owned(),
            agent_dir: Some("/tmp/maho-agent".to_owned()),
            fallback_now: now,
            retry_random: None,
            scoped_models: Vec::new(),
            favorite_models: Vec::new(),
            flag_values,
            custom_tools: Vec::new(),
            model_runtime: Some(runtime),
            model_registry: None,
            uses_default_stream_function: Some(false),
            initial_active_tool_names: None,
            default_tool_names: None,
            eval_only_tool_names: None,
            allowed_tool_names: None,
            excluded_tool_names: None,
            base_tools_override: None,
            session_start_event: None,
            auto_title_sessions: None,
        })
        .expect("session");
        session
            .agent
            .set_model(provider.get_model(Some("faux-1")).expect("model"));
        session
            .agent
            .set_stream_function(Arc::new(move |model, context, options| {
                lock(&recorded).push((model.id.clone(), context.clone()));
                streams.stream_simple(model, context, options.map(|options| options.simple))
            }));
        let core = provider.core.clone();
        (session, calls, core)
    }

    /// The `model_switch` markers the live transcript carries, as `(content, details)`.
    fn context_markers(session: &AgentSession) -> Vec<(String, serde_json::Value)> {
        session
            .messages()
            .into_iter()
            .filter_map(|message| session_message_to_value(&message).ok())
            .filter(|message| {
                message.get("role").and_then(serde_json::Value::as_str) == Some("custom")
                    && message
                        .get("customType")
                        .and_then(serde_json::Value::as_str)
                        == Some(crate::model_switch_marker::MODEL_SWITCH_MARKER_TYPE)
            })
            .map(|message| {
                (
                    message
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    message.get("details").cloned().unwrap_or_default(),
                )
            })
            .collect()
    }

    /// The `custom_message` entries the session file holds, which is what a transcript reader counts.
    fn transcript_markers(session: &AgentSession) -> Vec<serde_json::Value> {
        session
            .with_session_manager(|manager| manager.entries())
            .into_iter()
            .filter(|entry| {
                entry.get("type").and_then(serde_json::Value::as_str) == Some("custom_message")
                    && entry.get("customType").and_then(serde_json::Value::as_str)
                        == Some(crate::model_switch_marker::MODEL_SWITCH_MARKER_TYPE)
            })
            .filter_map(|entry| entry.get("details").cloned())
            .collect()
    }

    fn request_models(calls: &[(String, maho_ai::types::Context)]) -> Vec<String> {
        calls.iter().map(|(model, _)| model.clone()).collect()
    }

    fn carried(calls: &[(String, maho_ai::types::Context)], needle: &str) -> bool {
        calls.iter().any(|(_, context)| {
            serde_json::to_string(&context.messages).is_ok_and(|messages| messages.contains(needle))
        })
    }

    async fn prompt(session: &AgentSession, text: &str) {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.prompt(text, Default::default()),
        )
        .await
        .expect("bounded prompt")
        .expect("prompt");
    }

    #[tokio::test]
    async fn a_fallback_switch_writes_one_marker_before_the_fallback_model_answers() {
        let (session, calls, core) =
            fallback_session(retry_settings(json!({})), None, BTreeMap::new());
        core.set_responses(vec![
            FauxResponseStep::from(overloaded()),
            FauxResponseStep::from(answered("recovered")),
        ]);
        let applied = Arc::new(Mutex::new(Vec::new()));
        let observed = applied.clone();
        let _subscription = session.subscribe(Arc::new(move |event| {
            if let AgentSessionEvent::RetryFallbackApplied { from, to, .. } = event {
                lock(&observed).push((from.clone(), to.clone()));
            }
        }));
        prompt(&session, "fall back when the first model is overloaded").await;

        assert_eq!(
            *lock(&applied),
            vec![(PRIMARY.to_owned(), FALLBACK.to_owned())]
        );
        let markers = context_markers(&session);
        assert_eq!(markers.len(), 1);
        assert_eq!(
            markers[0].1,
            json!({"from": PRIMARY, "to": FALLBACK, "reason": "fallback"})
        );
        assert!(markers[0].0.contains(&format!("{PRIMARY} failed")));
        assert!(markers[0].0.contains(&format!("written by {FALLBACK}")));
        assert_eq!(transcript_markers(&session), vec![markers[0].1.clone()]);
        let calls = lock(&calls);
        assert_eq!(
            request_models(&calls).last().map(String::as_str),
            Some("faux-2")
        );
        assert!(carried(
            &calls,
            &format!("moved this session to {FALLBACK}")
        ));
    }

    #[tokio::test]
    async fn a_fallback_revert_writes_a_marker_and_leaves_the_session_on_the_primary() {
        let now = Arc::new(Mutex::new(0.0_f64));
        let clock = now.clone();
        let (session, calls, core) = fallback_session(
            retry_settings(json!({"fallbackRevertPolicy": "cooldown-expiry"})),
            Some(Arc::new(move || *lock(&clock))),
            BTreeMap::new(),
        );
        core.set_responses(vec![
            FauxResponseStep::from(overloaded()),
            FauxResponseStep::from(answered("fallback answer")),
            FauxResponseStep::from(answered("primary")),
        ]);
        prompt(&session, "first").await;
        // Past the overloaded cooldown, so the next turn's admission reverts to the primary.
        *lock(&now) = 10.0 * 60_000.0;
        prompt(&session, "second").await;

        assert_eq!(session.model().id, "faux-1");
        let expected = vec![
            json!({"from": PRIMARY, "to": FALLBACK, "reason": "fallback"}),
            json!({"from": FALLBACK, "to": PRIMARY, "reason": "fallback-revert"}),
        ];
        assert_eq!(
            context_markers(&session)
                .into_iter()
                .map(|(_, details)| details)
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(transcript_markers(&session), expected);
        let calls = lock(&calls);
        assert_eq!(
            request_models(&calls).last().map(String::as_str),
            Some("faux-1")
        );
        assert!(carried(&calls, &format!("back on {PRIMARY}")));
    }

    // senpi also covers `SENPI_NO_FALLBACK`; the fork reads `NO_FALLBACK` from the process
    // environment, which a test cannot set without `unsafe` (`std::env::set_var`, edition 2024).
    #[tokio::test]
    async fn the_no_model_fallback_flag_neither_falls_back_nor_writes_a_marker() {
        let (session, calls, core) = fallback_session(
            retry_settings(json!({})),
            None,
            BTreeMap::from([("no-model-fallback".to_owned(), FlagValue::Boolean(true))]),
        );
        core.set_responses(vec![
            FauxResponseStep::from(overloaded()),
            FauxResponseStep::from(answered("never reached")),
        ]);
        // The turn ends on the overloaded error; whether `prompt` reports it is not under test.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.prompt("stay on the pinned model", Default::default()),
        )
        .await
        .expect("bounded prompt");

        assert_eq!(session.model().id, "faux-1");
        assert_eq!(request_models(&lock(&calls)), vec!["faux-1"]);
        assert!(context_markers(&session).is_empty());
        assert!(transcript_markers(&session).is_empty());
    }

    /// A switch can land while the session is idle (a revert after compaction does this): the note waits
    /// for the next request boundary instead of being written where no model reads it yet.
    #[tokio::test]
    async fn a_note_queued_while_idle_is_written_before_the_next_turns_request() {
        let (session, calls, core) = fallback_session(
            json!({"enabled": true, "baseDelayMs": 1, "maxRetries": 0}),
            None,
            BTreeMap::new(),
        );
        core.set_responses(vec![
            FauxResponseStep::from(answered("first")),
            FauxResponseStep::from(answered("woken")),
        ]);
        prompt(&session, "first turn").await;
        session.record_model_switch_marker(crate::model_switch_marker::ModelSwitchMarkerDetails {
            from: Some(PRIMARY.to_owned()),
            to: FALLBACK.to_owned(),
            reason: crate::model_switch_marker::ModelSwitchReason::Fallback,
        });
        // The note is not in the transcript yet: it waits for the next request boundary.
        assert!(transcript_markers(&session).is_empty());
        assert!(context_markers(&session).is_empty());

        prompt(&session, "second turn").await;

        let calls = lock(&calls);
        assert!(carried(
            &calls,
            &format!("moved this session to {FALLBACK}")
        ));
        assert_eq!(
            transcript_markers(&session),
            vec![json!({"from": PRIMARY, "to": FALLBACK, "reason": "fallback"})]
        );
    }

    /// senpi drives the retry controller's own switch callback here; the fork's controller sits behind
    /// an async lock, so the note is queued through the same record seam that callback uses.
    #[tokio::test]
    async fn a_note_queued_while_idle_is_written_before_a_turn_an_extension_message_starts() {
        let (session, calls, core) = fallback_session(
            json!({"enabled": true, "baseDelayMs": 1, "maxRetries": 0}),
            None,
            BTreeMap::new(),
        );
        core.set_responses(vec![
            FauxResponseStep::from(answered("first")),
            FauxResponseStep::from(answered("woken")),
        ]);
        prompt(&session, "first turn").await;
        session.record_model_switch_marker(crate::model_switch_marker::ModelSwitchMarkerDetails {
            from: Some(PRIMARY.to_owned()),
            to: FALLBACK.to_owned(),
            reason: crate::model_switch_marker::ModelSwitchReason::Fallback,
        });
        assert!(transcript_markers(&session).is_empty());

        maho_ext_api::ExtensionActions::send_message(
            &SessionExtensionActions(Arc::downgrade(&session.inner)),
            maho_ext_api::CustomMessage {
                custom_type: "extension_wake".to_owned(),
                content: vec![maho_tools::definition::ToolContent::text("wake up")],
                display: false,
                details: None,
            },
            maho_ext_api::SendMessageOptions {
                trigger_turn: true,
                deliver_as: None,
            },
        )
        .expect("custom trigger");
        tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
            .await
            .expect("settled extension turn");

        let calls = lock(&calls);
        assert_eq!(calls.len(), 2);
        assert!(carried(
            &calls[1..],
            &format!("moved this session to {FALLBACK}")
        ));
        assert_eq!(
            transcript_markers(&session),
            vec![json!({"from": PRIMARY, "to": FALLBACK, "reason": "fallback"})]
        );
    }

    /// senpi builds a new AgentSession for a new session, so a switch noted in the old one never reaches it;
    /// the fork keeps one AgentSession and drops the note at the replacement.
    #[tokio::test]
    async fn a_pending_note_does_not_carry_into_a_new_session() {
        let (session, calls, core) = fallback_session(
            json!({"enabled": true, "baseDelayMs": 1, "maxRetries": 0}),
            None,
            BTreeMap::new(),
        );
        core.set_responses(vec![
            FauxResponseStep::from(answered("first")),
            FauxResponseStep::from(answered("fresh")),
        ]);
        prompt(&session, "first turn").await;
        session.record_model_switch_marker(crate::model_switch_marker::ModelSwitchMarkerDetails {
            from: Some(PRIMARY.to_owned()),
            to: FALLBACK.to_owned(),
            reason: crate::model_switch_marker::ModelSwitchReason::Fallback,
        });

        assert!(session.new_session(None).await.expect("new session"));
        prompt(&session, "first turn of the new session").await;

        assert!(!carried(&lock(&calls), "moved this session to"));
        assert!(transcript_markers(&session).is_empty());
    }

    /// A model the person picks replaces the retry engine's pick, so the note it left would name the wrong
    /// model.
    #[tokio::test]
    async fn an_explicit_model_change_drops_a_pending_note() {
        let (session, calls, core) = fallback_session(
            json!({"enabled": true, "baseDelayMs": 1, "maxRetries": 0}),
            None,
            BTreeMap::new(),
        );
        core.set_responses(vec![
            FauxResponseStep::from(answered("first")),
            FauxResponseStep::from(answered("picked")),
        ]);
        prompt(&session, "first turn").await;
        session.record_model_switch_marker(crate::model_switch_marker::ModelSwitchMarkerDetails {
            from: Some(PRIMARY.to_owned()),
            to: FALLBACK.to_owned(),
            reason: crate::model_switch_marker::ModelSwitchReason::Fallback,
        });

        let picked = session
            .model_runtime()
            .get_model("faux", "faux-2")
            .expect("faux-2");
        session.set_model(picked).await.expect("set model");
        prompt(&session, "second turn").await;

        let calls = lock(&calls);
        assert_eq!(
            request_models(&calls).last().map(String::as_str),
            Some("faux-2")
        );
        assert!(!carried(&calls, "moved this session to"));
        assert!(transcript_markers(&session).is_empty());
    }
}

// senpi#3159: without trusted provider usage, admission projected only the transcript. The request
// also carries the system prompt and tool schemas, so a tiny transcript under a large prefix
// overflowed the window at the provider instead of being held locally. Trusted usage already
// measured that prefix. Port of test/suite/regressions/3159-projection-request-prefix.test.ts.
mod request_prefix_admission {
    use super::*;
    use maho_ai::providers::faux::{
        FauxModelDefinition, RegisterFauxProviderOptions, faux_provider, faux_streams,
    };

    /// A registered tool whose description alone is about 12k estimated tokens (4 chars per token).
    fn large_schema_tool() -> AgentTool {
        let mut tool = test_tool("large_schema_tool");
        tool.tool.description = "d".repeat(48_000);
        tool
    }

    /// A session over a 10k-window `faux-1` carrying one large schema tool, with compaction settings
    /// that admit nothing extra; the returned counter counts provider requests.
    fn prefix_session() -> (AgentSession, Arc<Mutex<u64>>) {
        let provider = faux_provider(RegisterFauxProviderOptions {
            tokens_per_second: Some(0.0),
            models: Some(vec![FauxModelDefinition {
                id: "faux-1".to_owned(),
                context_window: Some(10_000),
                max_tokens: Some(1_000),
                ..Default::default()
            }]),
            ..Default::default()
        })
        .expect("valid faux provider");
        let streams = faux_streams(provider.core.clone());
        let calls = Arc::new(Mutex::new(0u64));
        let counted = calls.clone();
        let session = AgentSession::new(AgentSessionConfig {
            agent: stub_agent(),
            session_manager: SessionManager::in_memory("/tmp", None, None),
            settings_manager: SettingsManager::from_storage(
                Box::new(crate::settings_manager::InMemorySettingsStorage::default()),
                false,
            ),
            cwd: "/tmp".to_owned(),
            agent_dir: Some("/tmp/maho-agent".to_owned()),
            fallback_now: None,
            retry_random: None,
            scoped_models: Vec::new(),
            favorite_models: Vec::new(),
            flag_values: BTreeMap::new(),
            custom_tools: Vec::new(),
            model_runtime: Some(
                ModelRuntime::create_sync(crate::model_runtime::CreateModelRuntimeOptions {
                    providers: Some(vec![provider.provider.clone()]),
                    ..Default::default()
                })
                .expect("valid model runtime"),
            ),
            model_registry: None,
            uses_default_stream_function: Some(false),
            initial_active_tool_names: None,
            default_tool_names: None,
            eval_only_tool_names: None,
            allowed_tool_names: None,
            excluded_tool_names: None,
            base_tools_override: None,
            session_start_event: None,
            auto_title_sessions: None,
        })
        .expect("session");
        session
            .model_runtime()
            .credentials
            .set("faux", Some(json!({"type":"api_key","key":"faux-test"})))
            .expect("stored auth");
        session
            .agent
            .set_model(provider.get_model(Some("faux-1")).expect("model"));
        session
            .agent
            .set_stream_function(Arc::new(move |model, context, options| {
                *lock(&counted) += 1;
                streams.stream_simple(model, context, options.map(|options| options.simple))
            }));
        session.with_settings_manager_mut(|manager| {
            manager.apply_overrides(&Map::from_iter([(
                "compaction".to_owned(),
                json!({"enabled": true, "keepRecentTokens": 1, "reserveTokens": 1_000,
                    "reserveScalingEnabled": false}),
            )]))
        });
        session.register_tool_definition(
            test_definition("large_schema_tool"),
            empty_source_info(),
            large_schema_tool(),
        );
        session.set_active_tools_by_name(vec!["large_schema_tool".to_owned()]);
        (session, calls)
    }

    fn seed_answer(session: &AgentSession, usage: u64) -> String {
        let mut response = maho_ai::providers::faux::faux_assistant_message(
            "earlier response",
            Default::default(),
        );
        response.provider = "faux".to_owned();
        response.model = "faux-1".to_owned();
        response.usage.input = usage;
        response.usage.total_tokens = usage;
        let entry = session.with_session_manager_mut(|manager| {
            manager.append_message(json!({"role":"user","content":"earlier prompt","timestamp":0}));
            manager.append_message(serde_json::to_value(response).expect("assistant"))
        });
        session.rebuild_session_context().expect("context");
        entry
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn the_request_prefix_measures_the_system_prompt_and_tool_schemas() {
        let (session, _calls) = prefix_session();
        let prefix = session.request_prefix();
        assert!(!prefix.tools.is_empty());
        let tokens = prefix.estimate_tokens();
        assert!(
            tokens > 10_000,
            "the schema alone (~12k tokens) must overflow a 10k window, got {tokens}"
        );
    }

    /// senpi#3159 (`3159-declared-tool-schemas.test.ts`): the same selection `providerTools` sends is
    /// counted here, so a declared-but-inactive large schema overflows only on an allowed-tools route.
    #[test]
    fn an_inactive_declared_schema_counts_only_on_an_allowed_tools_route() {
        let session_with_model = |base_url: &str, supports_allowed_tools: bool| {
            let (session, _calls) = prefix_session();
            let mut model = session.agent.model();
            model.base_url = base_url.to_owned();
            model.compat = Some(
                serde_json::from_value(
                    serde_json::json!({"supportsAllowedTools": supports_allowed_tools}),
                )
                .expect("compat"),
            );
            session.agent.set_model(model);
            session
        };
        // The large schema tool stays declared (state.declaredTools, senpi#2095) but is no longer
        // active, as after setActiveToolsByName: the session never populates declared_tools on its
        // own, so spell the declared set the registration left behind here.
        let deactivate_large_tool = |session: &AgentSession| {
            let agent = session.agent();
            let state = agent.state();
            let declared = state
                .declared_tools
                .clone()
                .unwrap_or_else(|| state.tools().to_vec());
            assert!(
                declared
                    .iter()
                    .any(|tool| tool.tool.name == "large_schema_tool"),
                "the large schema tool stays declared"
            );
            agent.set_declared_tools(Some(declared));
            let retained: Vec<AgentTool> = state
                .tools()
                .iter()
                .filter(|tool| tool.tool.name != "large_schema_tool")
                .cloned()
                .collect();
            agent.set_tools(retained);
        };

        // Given: an allowed-tools route, whose request also declares the inactive schema (senpi#2095).
        let session = session_with_model("https://api.openai.com/v1", true);
        deactivate_large_tool(&session);
        assert!(
            !session
                .agent()
                .state()
                .tools()
                .iter()
                .any(|tool| tool.tool.name == "large_schema_tool"),
            "the large schema tool is no longer active"
        );
        let prefix = session.request_prefix();
        assert!(
            prefix
                .tools
                .iter()
                .any(|tool| tool.name == "large_schema_tool"),
            "the request still declares the inactive schema"
        );
        let tokens = prefix.estimate_tokens();
        assert!(
            tokens > 10_000,
            "the inactive schema alone (~12k tokens) must overflow a 10k window, got {tokens}"
        );

        // Given: routes whose request omits the inactive schema.
        for (base_url, supports_allowed_tools) in [
            ("https://api.openai.com/v1", false),
            ("https://gateway.invalid/v1", true),
        ] {
            let session = session_with_model(base_url, supports_allowed_tools);
            deactivate_large_tool(&session);
            let prefix = session.request_prefix();
            assert!(
                !prefix
                    .tools
                    .iter()
                    .any(|tool| tool.name == "large_schema_tool"),
                "{base_url} omits the inactive schema"
            );
            let tokens = prefix.estimate_tokens();
            assert!(
                tokens <= 10_000,
                "without the inactive schema the prefix fits the window, got {tokens}"
            );
        }
    }

    #[test]
    fn an_empty_transcript_without_usage_counts_the_prefix() {
        let (session, _calls) = prefix_session();
        let tokens = session
            .estimate_pre_prompt_context_tokens()
            .expect("admission estimate");
        assert!(
            tokens > 10_000,
            "a new session's admission estimate ({tokens}) must count the request prefix"
        );
    }

    #[tokio::test]
    async fn a_new_sessions_prompt_is_held_locally_when_the_tool_schemas_alone_overflow() {
        let (session, calls) = prefix_session();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.prompt("hi", Default::default()),
        )
        .await
        .expect("bounded prompt");
        assert!(
            result.is_err(),
            "a prompt whose request prefix overflows must be held locally"
        );
        assert_eq!(
            *lock(&calls),
            0,
            "the request must never reach the provider"
        );
    }

    #[tokio::test]
    async fn trusted_usage_already_measures_the_prefix_and_is_not_counted_twice() {
        let (session, _calls) = prefix_session();
        seed_answer(&session, 2_000);
        let messages = session.context_message_values().expect("context");
        let last_usage = crate::compaction::estimate_context_tokens(&messages).last_usage_index;
        assert!(
            session.prefix_included_in_usage(&messages, last_usage),
            "the newest assistant usage postdates every compaction and context edit"
        );
        let tokens = session
            .estimate_pre_prompt_context_tokens()
            .expect("admission estimate");
        assert!(
            tokens < 2_500,
            "trusted usage must not have the ~12k prefix added again (got {tokens})"
        );
    }

    #[test]
    fn an_invalidated_usage_is_reprojected_with_the_prefix() {
        let (session, _calls) = prefix_session();
        let assistant_id = seed_answer(&session, 2_000);
        session.with_session_manager_mut(|manager| {
            manager.append_entry_raw(json!({
                "type": "context_edit",
                "id": "edit-1",
                "parentId": assistant_id,
                "targetId": assistant_id,
                "timestamp": "2026-11-19T00:00:01.000Z",
                "replacement": {"content": [{"type": "text", "text": "edited response"}]}
            }))
        });
        session.rebuild_session_context().expect("context");
        let messages = session.context_message_values().expect("context");
        let last_usage = crate::compaction::estimate_context_tokens(&messages).last_usage_index;
        assert!(
            !session.prefix_included_in_usage(&messages, last_usage),
            "a context edit after the usage invalidates it"
        );
        let tokens = session
            .estimate_pre_prompt_context_tokens()
            .expect("admission estimate");
        assert!(
            tokens > 10_000,
            "an invalidated usage must be reprojected with the request prefix (got {tokens})"
        );
    }

    // senpi's "compacts before the prompt when a context edit invalidated usage" case asserts a
    // `pre_prompt` compaction_start through its harness's compaction extension; the admission figure it
    // depends on is an_invalidated_usage_is_reprojected_with_the_prefix.

    /// senpi `_revalidateScheduledContinuationAdmission` measures through `_estimatePrePromptContextTokens`: a
    /// continuation no usage measured counts the request prefix, so the ~12k schema forces a compaction attempt
    /// on a transcript whose own text is a few tokens.
    #[tokio::test]
    async fn a_scheduled_continuation_without_usage_counts_the_request_prefix() {
        let (session, _calls) = prefix_session();
        session.with_session_manager_mut(|manager| {
            manager.append_message(json!({"role":"user","content":"queued task","timestamp":0}))
        });
        session.rebuild_session_context().expect("context");
        let compactions = Arc::new(Mutex::new(0u32));
        let observed = compactions.clone();
        let _subscription = session.subscribe(Arc::new(move |event| {
            if matches!(event, AgentSessionEvent::CompactionStart { .. }) {
                *lock(&observed) += 1;
            }
        }));
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.revalidate_scheduled_continuation_admission(),
        )
        .await
        .expect("bounded admission");
        assert!(
            *lock(&compactions) > 0,
            "the request prefix must count toward the continuation's admission"
        );
    }

    // senpi `_enforceFinalProviderAdmission` and the recheck before a retry continuation: a figure no usage
    // measured counts the request prefix, and usage that already measured it never gains it a second time.
    #[test]
    fn the_final_admission_counts_the_prefix_without_usage() {
        let (session, _calls) = prefix_session();
        let messages = session.context_message_values().expect("context");
        let (tokens, _) = session.final_admission_measure(&messages);
        assert!(
            tokens > 10_000,
            "no usage measured the context, so the prefix counts: {tokens}"
        );
    }

    #[test]
    fn the_final_admission_does_not_add_the_prefix_to_trusted_usage() {
        let (session, _calls) = prefix_session();
        seed_answer(&session, 2_000);
        let messages = session.context_message_values().expect("context");
        let (tokens, _) = session.final_admission_measure(&messages);
        assert!(
            tokens < 10_000,
            "the usage already includes the prefix: {tokens}"
        );
    }

    #[test]
    fn the_pre_retry_recheck_counts_the_prefix_without_usage() {
        let (session, _calls) = prefix_session();
        let tokens = session.pre_retry_context_tokens();
        assert!(
            tokens > 10_000,
            "no usage measured the context, so the prefix counts: {tokens}"
        );
    }

    #[test]
    fn the_pre_retry_recheck_does_not_add_the_prefix_to_trusted_usage() {
        let (session, _calls) = prefix_session();
        seed_answer(&session, 2_000);
        let tokens = session.pre_retry_context_tokens();
        assert!(
            tokens < 10_000,
            "the usage already includes the prefix: {tokens}"
        );
    }

    #[tokio::test]
    async fn switch_refuses_a_downswitch_whose_kept_first_message_outgrows_the_window() {
        let session = keyed_test_session();
        let mut primary = test_model();
        primary.id = "million".to_owned();
        primary.context_window = 1_000_000;
        primary.max_tokens = 32_000;
        session.agent.set_model(primary);
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({
                "role":"user",
                "content":[{"type":"text","text": "oversized session brief ".repeat(40_000)}],
                "timestamp":0
            }));
            let mut response = maho_ai::providers::faux::faux_assistant_message(
                "earlier response",
                Default::default(),
            );
            response.provider = "faux".to_owned();
            response.model = "faux-1".to_owned();
            manager.append_message(serde_json::to_value(response).expect("assistant"));
            manager.append_message(serde_json::json!({
                "role":"user",
                "content":[{"type":"text","text":"continue"}],
                "timestamp":2
            }));
        });
        session.rebuild_session_context().expect("seed context");
        let charge = session
            .get_switch_fit_charge(&{
                let mut target = test_model();
                target.id = "small".to_owned();
                target.context_window = 272_000;
                target.max_tokens = 32_000;
                target
            })
            .expect("charge");
        assert!(charge.downswitch);
        let mut target = test_model();
        target.id = "small".to_owned();
        target.context_window = 272_000;
        target.max_tokens = 32_000;
        let kept = session.switch_kept_first_message_tokens(charge);
        let (budget, _) = session
            .model_budget_charged(&target, charge.live_context_tokens, false, kept)
            .expect("budget");
        assert!(kept > 0);
        let (fixed_budget, _) = session
            .model_budget(&target, 0, false)
            .expect("fixed budget");
        let fixed = fixed_budget.required_tokens;
        assert!(kept > fixed);
        assert_eq!(
            budget.shortfall_tokens,
            budget.required_tokens - budget.context_window
        );
        let detail = session
            .assert_model_usable_for_switch(&target, charge)
            .expect_err("kept brief refusal");
        assert!(detail.contains("cannot switch"), "{detail}");
        assert!(detail.contains("first user message"), "{detail}");
        assert_eq!(session.model().id, "million");
        assert!(session.pending_model_switch().is_none());
    }

    #[tokio::test]
    async fn switch_charges_the_kept_first_message_even_at_zero_live_tokens() {
        let session = keyed_test_session();
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({
                "role":"user",
                "content":[{"type":"text","text": "session brief ".repeat(2_000)}],
                "timestamp":0
            }));
            let mut response = maho_ai::providers::faux::faux_assistant_message(
                "earlier response",
                Default::default(),
            );
            response.provider = "faux".to_owned();
            response.model = "faux-1".to_owned();
            manager.append_message(serde_json::to_value(response).expect("assistant"));
            manager.append_message(serde_json::json!({
                "role":"user",
                "content":[{"type":"text","text":"continue"}],
                "timestamp":2
            }));
        });
        session.rebuild_session_context().expect("seed context");
        let zero_charge = SwitchFitCharge {
            downswitch: true,
            live_context_tokens: 0,
            token_scale: None,
        };
        let mut target = test_model();
        target.context_window = 272_000;
        let kept = session.switch_kept_first_message_tokens(zero_charge);
        assert!(
            kept > 0,
            "a downswitch charges the brief at zero live tokens"
        );
        assert_eq!(
            session.switch_kept_first_message_tokens(SwitchFitCharge::default()),
            0,
            "an upswitch carries no first-message charge"
        );
        let (budget, _) = session
            .model_budget_charged(&target, 0, false, kept)
            .expect("budget");
        assert_eq!(budget.kept_first_message_tokens, kept);
        // A held switch charges the transcript compaction leaves at the ratio it was admitted on.
        let admitted = SwitchFitCharge {
            token_scale: Some(2.0),
            ..zero_charge
        };
        assert_eq!(
            session.switch_kept_first_message_tokens(admitted),
            session.kept_first_message_tokens(2.0)
        );
        assert!(session.kept_first_message_tokens(2.0) > session.kept_first_message_tokens(1.0));
        // A held switch charges the whole transcript at the admitted ratio, not the brief alone.
        let messages = session.with_session_manager(|m| m.current_context().messages);
        let scaled = session.scaled_transcript_tokens(
            &messages,
            SwitchFitCharge {
                token_scale: Some(2.0),
                ..zero_charge
            },
        );
        let unscaled = session.scaled_transcript_tokens(&messages, zero_charge);
        assert!(
            scaled > unscaled,
            "scale 2.0 must raise the transcript charge"
        );
    }
}

// senpi#5470: tool-call extension work still tracked when a run ends settles before the run's
// terminal lifecycle record lands. A handler the host stops waiting on is dropped at once (native
// difference), so it never holds the record back.
fn tool_call_work_order(entries: &[Value]) -> Vec<&str> {
    entries
        .iter()
        .filter(|entry| entry["type"] == "custom")
        .filter_map(|entry| match entry["customType"].as_str() {
            Some("marker") => Some("marker"),
            Some("session-lifecycle") if entry["data"]["state"] == "done" => Some("lifecycle:done"),
            _ => None,
        })
        .collect()
}

fn gated_tool_end_session() -> (
    AgentSession,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let mut assistant = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![maho_ai::types::ContentBlock::ToolCall(
        maho_ai::types::ToolCall {
            id: "parent".into(),
            name: "work".into(),
            arguments: Map::new(),
            ..Default::default()
        },
    )];
    let session = retry_session(
        vec![
            assistant,
            maho_ai::providers::faux::faux_assistant_message("done", Default::default()),
            // A later run that makes no tool call.
            maho_ai::providers::faux::faux_assistant_message("no tools here", Default::default()),
        ],
        0,
    );
    session.register_tool_definition(
        test_definition("work"),
        empty_source_info(),
        test_tool("work"),
    );
    session.set_active_tools_by_name(vec!["work".into()]);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:tool-call-work>",
        session.cwd().into(),
        Default::default(),
    );
    let marker_session = session.weak_accessor();
    let started = std::sync::Arc::new(std::sync::Mutex::new(Some(started_tx)));
    let release = std::sync::Arc::new(std::sync::Mutex::new(Some(release_rx)));
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    struct FiredOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for FiredOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let handler_dropped = std::sync::Arc::clone(&dropped);
    extension.handlers.insert(
        maho_ext_api::EventKind::ToolExecutionEnd,
        vec![Arc::new(move |_, _| {
            let started = started.lock().expect("started").take();
            let release = release.lock().expect("release").take();
            let session = marker_session.clone();
            let on_drop = FiredOnDrop(std::sync::Arc::clone(&handler_dropped));
            Box::pin(async move {
                let _fired_on_drop = on_drop;
                if let Some(started) = started {
                    let _ = started.send(());
                }
                if let Some(release) = release {
                    let _ = release.await;
                }
                if let Some(session) = session() {
                    session.with_session_manager_mut(|manager| {
                        manager.append_custom("marker", None);
                    });
                }
                Ok(maho_ext_api::EventResult::None)
            })
        })],
    );
    let runner = ExtensionRunner::new(
        vec![extension],
        Default::default(),
        Default::default(),
        test_extension_context(&session),
    );
    let bound = session.clone();
    futures::executor::block_on(async move {
        bound.set_extension_runner(runner).await;
    });
    (session, started_rx, release_tx, dropped)
}

#[tokio::test(start_paused = true)]
async fn tool_end_handler_settles_before_the_terminal_lifecycle_record() {
    let (session, started_rx, release_tx, _dropped) = gated_tool_end_session();
    let pending = session.extension_runner_snapshot();
    let prompt_session = session.clone();
    let prompt =
        tokio::spawn(async move { prompt_session.prompt("input", Default::default()).await });
    tokio::time::timeout(std::time::Duration::from_secs(30), started_rx)
        .await
        .expect("handler bounded")
        .expect("handler started");
    assert_eq!(pending.expect("bound runner").tool_call_work.pending(), 1);
    let _ = release_tx.send(());
    prompt.await.expect("prompt task").expect("prompt");
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(tool_call_work_order(&entries), ["marker", "lifecycle:done"]);
}

#[tokio::test(start_paused = true)]
async fn tracked_tool_call_work_holds_the_terminal_record_until_it_settles() {
    let (session, started_rx, release_tx, _dropped) = gated_tool_end_session();
    let work = session
        .extension_runner_snapshot()
        .expect("bound runner")
        .tool_call_work;
    let (work_tx, work_rx) = tokio::sync::oneshot::channel::<()>();
    let tracked = tokio::spawn(work.track(async move {
        let _ = work_rx.await;
    }));
    let before_the_run = tokio::time::Instant::now();
    let prompt_session = session.clone();
    let prompt =
        tokio::spawn(async move { prompt_session.prompt("input", Default::default()).await });
    tokio::time::timeout(std::time::Duration::from_secs(30), started_rx)
        .await
        .expect("handler bounded")
        .expect("handler started");
    let _ = release_tx.send(());
    tokio::time::timeout(std::time::Duration::from_secs(30), prompt)
        .await
        .expect("run bounded")
        .expect("prompt task")
        .expect("prompt");
    let settle =
        std::time::Duration::from_millis(maho_ext_host::tool_call_work::TOOL_CALL_WORK_SETTLE_MS);
    // Paused time moves only when every task is idle, so waking here means the ended run is parked
    // on the tracked work, at most half way to its settle deadline, with its terminal record held back.
    tokio::time::sleep_until(before_the_run + settle / 2).await;
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(tool_call_work_order(&entries), ["marker"]);
    work_tx.send(()).expect("tracked work still waiting");
    tracked.await.expect("tracked work");
    // Idle waits for the settle the run's end started, so the record has landed when it returns.
    tokio::time::timeout(std::time::Duration::from_secs(30), session.wait_for_idle())
        .await
        .expect("idle bounded");
    assert!(tokio::time::Instant::now() < before_the_run + settle);
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(tool_call_work_order(&entries), ["marker", "lifecycle:done"]);
}

#[tokio::test(start_paused = true)]
async fn tracked_tool_call_work_past_the_settle_deadline_lets_the_terminal_record_land() {
    let (session, started_rx, release_tx, _dropped) = gated_tool_end_session();
    let work = session
        .extension_runner_snapshot()
        .expect("bound runner")
        .tool_call_work;
    let _held = work.track(std::future::pending::<()>());
    let settle =
        std::time::Duration::from_millis(maho_ext_host::tool_call_work::TOOL_CALL_WORK_SETTLE_MS);
    // The run ends after this instant, so its settle deadline is at least `settle` past it.
    let before_the_run = tokio::time::Instant::now();
    let prompt_session = session.clone();
    let prompt =
        tokio::spawn(async move { prompt_session.prompt("input", Default::default()).await });
    tokio::time::timeout(std::time::Duration::from_secs(30), started_rx)
        .await
        .expect("handler bounded")
        .expect("handler started");
    let _ = release_tx.send(());
    tokio::time::timeout(std::time::Duration::from_secs(30), prompt)
        .await
        .expect("run bounded")
        .expect("prompt task")
        .expect("prompt");
    tokio::time::sleep_until(before_the_run + settle - std::time::Duration::from_millis(1)).await;
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(tool_call_work_order(&entries), ["marker"]);
    tokio::time::sleep(settle).await;
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(tool_call_work_order(&entries), ["marker", "lifecycle:done"]);
    // The ended run took the stuck work with it (senpi 99b03a89d7), so the runner starts the next run empty.
    assert_eq!(work.pending(), 0);
    // The run's settle already gave up on the stuck work: idle does not wait another deadline for it.
    let idle_from = tokio::time::Instant::now();
    tokio::time::timeout(std::time::Duration::from_secs(30), session.wait_for_idle())
        .await
        .expect("idle bounded");
    assert!(tokio::time::Instant::now() < idle_from + settle);
    // senpi 99b03a89d7: a later run that makes no tool call lands its terminal record at once, while the
    // earlier run's handler is still running.
    let later_from = tokio::time::Instant::now();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        session.prompt("say hi", Default::default()),
    )
    .await
    .expect("later run bounded")
    .expect("later prompt");
    tokio::time::timeout(std::time::Duration::from_secs(30), session.wait_for_idle())
        .await
        .expect("idle bounded");
    assert!(tokio::time::Instant::now() < later_from + settle);
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(
        tool_call_work_order(&entries),
        ["marker", "lifecycle:done", "lifecycle:done"]
    );
}

#[tokio::test(start_paused = true)]
async fn tool_end_handler_left_running_does_not_hold_back_the_terminal_record() {
    let (session, started_rx, release_tx, handler_dropped) = gated_tool_end_session();
    let prompt_session = session.clone();
    let prompt =
        tokio::spawn(async move { prompt_session.prompt("input", Default::default()).await });
    tokio::time::timeout(std::time::Duration::from_secs(30), started_rx)
        .await
        .expect("handler bounded")
        .expect("handler started");
    session.release_held_extension_handlers_now();
    tokio::time::timeout(std::time::Duration::from_secs(30), prompt)
        .await
        .expect("run bounded")
        .expect("prompt task")
        .expect("prompt");
    assert!(handler_dropped.load(std::sync::atomic::Ordering::SeqCst));
    let _ = release_tx.send(());
    let entries = session.with_session_manager(|manager| manager.entries());
    assert_eq!(tool_call_work_order(&entries), ["lifecycle:done"]);
}

// senpi#8003 blocked by history (row 56), ported from
// test/suite/regressions/8003-blocked-by-history-session.test.ts.

/// senpi 8003 session test: `"Cyber safeguards flagged this message. (invalid_request)"`.
fn refusal_response() -> maho_ai::types::AssistantMessage {
    maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("Cyber safeguards flagged this message. (invalid_request)".into()),
            ..Default::default()
        },
    )
}

fn held_by_history(session: &AgentSession) -> bool {
    session
        .holds()
        .iter()
        .any(|hold| hold.key == crate::policy_refusal_streak::BLOCKED_BY_HISTORY_HOLD_KEY)
}

/// A session wired like `createHarness`: the faux provider is registered on the runtime, so its
/// model is streamable and its calls are observable. One provider per session attribution.
fn ledger_session(
    responses: Vec<maho_ai::providers::faux::FauxResponseStep>,
) -> (AgentSession, maho_ai::providers::faux::FauxProviderHandle) {
    attach_faux(&test_session_with_stream_function(false), responses)
}

/// Routes `session` through a fresh faux provider (the upstream harness's `setResponses` over the session's model).
fn attach_faux(
    session: &AgentSession,
    responses: Vec<maho_ai::providers::faux::FauxResponseStep>,
) -> (AgentSession, maho_ai::providers::faux::FauxProviderHandle) {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(responses);
    let streams = faux_streams(provider.core.clone());
    let session = session.clone();
    route_agent_stream_to_model_runtime(&session);
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    session
        .agent
        .set_model(provider.get_model(Some("faux-1")).expect("model"));
    session
        .agent
        .set_stream_function(Arc::new(move |model, context, options| {
            streams.stream_simple(model, context, options.map(|options| options.simple))
        }));
    (session, provider)
}

fn notice_record() -> serde_json::Value {
    serde_json::json!({"delivery_id": "n-1", "text": "NOTICE: the build is green", "deliverAs": "notice"})
}

#[tokio::test]
async fn blocked_by_history_holds_the_session_after_two_refusals_for_different_inputs() {
    let (session, _provider) =
        ledger_session(vec![refusal_response().into(), refusal_response().into()]);
    session
        .prompt("first", PromptOptions::default())
        .await
        .expect("first");
    assert_eq!(session.blocked_by_history(), None);
    assert!(!held_by_history(&session));
    session
        .prompt("second", PromptOptions::default())
        .await
        .expect("second");
    assert_eq!(
        session.blocked_by_history().map(|blocked| blocked.refusals),
        Some(2)
    );
    assert!(held_by_history(&session));
    session.dispose().await;
}

#[tokio::test]
async fn blocked_by_history_counts_the_same_input_refused_twice_only_once() {
    let (session, _provider) =
        ledger_session(vec![refusal_response().into(), refusal_response().into()]);
    session
        .prompt("same", PromptOptions::default())
        .await
        .expect("one");
    session
        .prompt("same", PromptOptions::default())
        .await
        .expect("two");
    assert_eq!(session.blocked_by_history(), None);
    assert!(!held_by_history(&session));
    session.dispose().await;
}

#[tokio::test]
async fn blocked_by_history_is_cleared_by_an_answered_turn() {
    let (session, _provider) = ledger_session(vec![
        refusal_response().into(),
        refusal_response().into(),
        maho_ai::providers::faux::faux_assistant_message("answered", Default::default()).into(),
    ]);
    session
        .prompt("first", PromptOptions::default())
        .await
        .expect("first");
    session
        .prompt("second", PromptOptions::default())
        .await
        .expect("second");
    assert!(held_by_history(&session));
    session
        .prompt("third", PromptOptions::default())
        .await
        .expect("third");
    assert_eq!(session.blocked_by_history(), None);
    assert!(!held_by_history(&session));
    assert_eq!(
        session
            .messages()
            .iter()
            .rev()
            .find_map(AgentMessage::as_assistant)
            .map(|message| {
                match message.content.first() {
                    Some(maho_ai::types::ContentBlock::Text(text)) => text.text.clone(),
                    _ => String::new(),
                }
            }),
        Some("answered".to_owned())
    );
    session.dispose().await;
}

/// The person's own input is never held by `blocked_by_history`, and its refusal does not feed a
/// second automatic turn's streak (upstream "a person's input still runs while the history hold is up").
#[tokio::test]
async fn blocked_by_history_does_not_hold_a_persons_input() {
    let (session, provider) = ledger_session(vec![
        refusal_response().into(),
        refusal_response().into(),
        maho_ai::providers::faux::faux_assistant_message("answered", Default::default()).into(),
    ]);
    session
        .prompt("first", PromptOptions::default())
        .await
        .expect("first");
    session
        .prompt("second", PromptOptions::default())
        .await
        .expect("second");
    assert!(held_by_history(&session));
    session
        .prompt("third", PromptOptions::default())
        .await
        .expect("third");
    assert_eq!(provider.get_call_log().len(), 3);
    session.dispose().await;
}

#[tokio::test]
async fn blocked_by_history_is_cleared_by_a_model_switch() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider};
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        models: Some(vec![
            maho_ai::providers::faux::FauxModelDefinition {
                id: "first-model".into(),
                ..Default::default()
            },
            maho_ai::providers::faux::FauxModelDefinition {
                id: "second-model".into(),
                ..Default::default()
            },
        ]),
        ..Default::default()
    })
    .expect("faux provider");
    provider.set_responses(vec![refusal_response().into(), refusal_response().into()]);
    let session = test_session_with_stream_function(false);
    route_agent_stream_to_model_runtime(&session);
    session.agent.set_model(
        provider
            .get_model(Some("first-model"))
            .expect("first model"),
    );
    let mut runtime = session.model_runtime().clone();
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            crate::provider_composer::ProviderConfigInput {
                config: crate::model_config_schema::ModelsJsonProvider {
                    api_key: Some("faux-test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("faux auth");
    session
        .prompt("first", PromptOptions::default())
        .await
        .expect("first");
    session
        .prompt("second", PromptOptions::default())
        .await
        .expect("second");
    assert!(held_by_history(&session));
    session
        .set_model(
            provider
                .get_model(Some("second-model"))
                .expect("second model"),
        )
        .await
        .expect("switch");
    assert_eq!(session.blocked_by_history(), None);
    assert!(!held_by_history(&session));
    session.dispose().await;
}

// ---------------------------------------------------------------------------
// senpi#7964 delivery notices (row 47), ported from
// test/suite/regressions/7964-delivery-notice.test.ts.

fn notice_entries(session: &AgentSession) -> Vec<serde_json::Value> {
    session.with_session_manager(|manager| {
        manager
            .entries()
            .into_iter()
            .filter(|entry| {
                entry["type"] == "custom_message"
                    && entry["customType"]
                        == crate::extensions::session_control_types::SESSION_CONTROL_DELIVERY_TYPE
            })
            .map(|entry| entry["details"].clone())
            .collect()
    })
}

/// A notice's public fields: its details without the custody ticket the session stamps on it.
fn notice_fields(session: &AgentSession) -> Vec<serde_json::Value> {
    notice_entries(session)
        .into_iter()
        .map(|mut details| {
            if let Some(object) = details.as_object_mut() {
                object.remove("ticketId");
            }
            details
        })
        .collect()
}

/// The last custody state recorded for `ticket`, if the session wrote one.
fn custody_state(session: &AgentSession, ticket: &str) -> Option<String> {
    session.with_session_manager(|manager| {
        manager
            .entries_of_types(&["custom"])
            .into_iter()
            .filter(|entry| entry["customType"] == "work-custody")
            .filter(|entry| entry["data"]["ticketId"].as_str() == Some(ticket))
            .filter_map(|entry| entry["data"]["state"].as_str().map(str::to_owned))
            .next_back()
    })
}

fn count_agent_starts(
    session: &AgentSession,
) -> (
    Arc<std::sync::atomic::AtomicUsize>,
    AgentSessionSubscription,
) {
    let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = starts.clone();
    let subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::Agent(maho_agent::types::AgentEvent::AgentStart) = event {
            counted.fetch_add(1, Ordering::SeqCst);
        }
    }));
    (starts, subscription)
}

/// The SDK hands its agent a conversion that keeps a custom message as a user turn (sdk.rs `convert_to_llm`, as senpi's
/// harness does); the agent-core default drops it, so a notice would never reach a request.
fn keep_custom_messages(session: &AgentSession) {
    session
        .agent
        .set_convert_to_llm(Arc::new(|messages: Vec<AgentMessage>| {
            Box::pin(async move { maho_agent::harness::messages::convert_to_llm(messages) })
        }));
}

fn notice_seen_in(context: &maho_ai::types::Context) -> bool {
    context.messages.iter().any(|message| {
        serde_json::to_string(message).is_ok_and(|wire| wire.contains("NOTICE: the build is green"))
    })
}

#[tokio::test]
async fn a_notice_is_written_on_an_idle_session_without_a_turn_and_read_by_the_next() {
    let seen = Arc::new(Mutex::new(Vec::<bool>::new()));
    let seen_recorder = seen.clone();
    let answer = maho_ai::providers::faux::FauxResponseStep::Factory(Arc::new(
        move |context, _options, _state, _model| {
            let seen = seen_recorder.clone();
            let noticed = notice_seen_in(context);
            Box::pin(async move {
                seen.lock().expect("seen").push(noticed);
                maho_ai::providers::faux::faux_assistant_message("ok", Default::default())
            })
        },
    ));
    let (session, _provider) = ledger_session(vec![answer]);
    keep_custom_messages(&session);
    let (starts, _subscription) = count_agent_starts(&session);
    let (written_tx, mut written_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let _written = session.subscribe(Arc::new(move |event| {
        if matches!(
            event,
            AgentSessionEvent::Agent(maho_agent::types::AgentEvent::MessageEnd { .. })
        ) {
            let _ = written_tx.send(());
        }
    }));
    let admitted = session
        .admit_external_message(&notice_record(), &serde_json::json!({}))
        .expect("admit");
    assert_eq!(admitted["kind"], "queued");
    tokio::time::timeout(std::time::Duration::from_secs(5), written_rx.recv())
        .await
        .expect("bounded write")
        .expect("written");
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert_eq!(
        notice_fields(&session),
        vec![
            serde_json::json!({"delivery_id": "n-1", "deliverAs": "notice", "source": "session_control"})
        ]
    );
    assert_eq!(
        session.external_admission().list(),
        serde_json::json!({"pending": [], "emitted": ["n-1"]})
    );
    // The written notice closed its custody, so no restart writes it a second time.
    let ticket = notice_entries(&session)[0]["ticketId"]
        .as_str()
        .expect("the write stamps its ticket")
        .to_owned();
    assert_eq!(custody_state(&session, &ticket).as_deref(), Some("passive"));
    assert!(session.with_work_obligations(|registry| registry.active().is_empty()));
    assert_eq!(
        session
            .admit_external_message(&notice_record(), &serde_json::json!({}))
            .expect("duplicate")["kind"],
        "already_admitted"
    );
    session
        .prompt("next", PromptOptions::default())
        .await
        .expect("prompt");
    assert_eq!(*seen.lock().expect("seen"), vec![true]);
    session.dispose().await;
}

#[tokio::test]
async fn a_notice_record_naming_a_turn_field_is_refused() {
    let (session, _provider) = ledger_session(vec![]);
    let mut with_turn = notice_record();
    with_turn["whenIdle"] = serde_json::json!("queue");
    assert!(
        session
            .admit_external_message(&with_turn, &serde_json::json!({}))
            .is_err()
    );
    let mut with_epoch = notice_record();
    with_epoch["expected_turn_id"] = serde_json::json!(3);
    assert!(
        session
            .admit_external_message(&with_epoch, &serde_json::json!({}))
            .is_err()
    );
    assert_eq!(
        session
            .admit_external_message(&notice_record(), &serde_json::json!({}))
            .expect("plain")["kind"],
        "queued"
    );
    session.dispose().await;
}

/// The busy-run case pins what the upstream test asserts: the notice joins the context of the
/// run's next request, no extra request follows, and no second run starts.
#[tokio::test]
async fn a_notice_joins_a_busy_run_at_its_next_tool_boundary_without_a_new_turn() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let tool_started = started.clone();
    let tool_release = release.clone();
    let mut wait = test_tool("wait");
    wait.execute = Arc::new(move |_, _, _, _| {
        let started = tool_started.clone();
        let release = tool_release.clone();
        Box::pin(async move {
            started.notify_one();
            release.notified().await;
            AgentToolResult::text("released")
        })
    });
    let seen = Arc::new(Mutex::new(Vec::<bool>::new()));
    let seen_answer = seen.clone();
    let answer = maho_ai::providers::faux::FauxResponseStep::Factory(Arc::new(
        move |context, _options, _state, _model| {
            let seen = seen_answer.clone();
            let noticed = notice_seen_in(context);
            Box::pin(async move {
                seen.lock().expect("seen").push(noticed);
                maho_ai::providers::faux::faux_assistant_message("done", Default::default())
            })
        },
    ));
    let never = maho_ai::providers::faux::FauxResponseStep::Factory(Arc::new(
        move |_context, _options, _state, _model| {
            Box::pin(async move {
                maho_ai::providers::faux::faux_assistant_message("never", Default::default())
            })
        },
    ));
    let (session, provider) = ledger_session(vec![]);
    keep_custom_messages(&session);
    session.register_tool_definition(test_definition("wait"), empty_source_info(), wait);
    session.set_active_tools_by_name(vec!["wait".into()]);
    let call = maho_ai::types::ContentBlock::ToolCall(maho_ai::types::ToolCall {
        id: "wait-1".into(),
        name: "wait".into(),
        arguments: serde_json::Map::new(),
        ..Default::default()
    });
    let mut tool_message = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    tool_message.content = vec![call];
    tool_message.stop_reason = StopReason::ToolUse;
    provider.set_responses(vec![tool_message.into(), answer, never]);
    let (starts, _subscription) = count_agent_starts(&session);
    let run_session = session.clone();
    let run =
        tokio::spawn(async move { run_session.prompt("start", PromptOptions::default()).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("tool started");
    let admitted = session
        .admit_external_message(&notice_record(), &serde_json::json!({}))
        .expect("admit");
    assert_eq!(admitted["kind"], "queued");
    release.notify_one();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), run)
        .await
        .expect("bounded run")
        .expect("run joins")
        .expect("prompt");
    assert_eq!(outcome, PromptDisposition::Started);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(provider.get_pending_response_count(), 1);
    assert_eq!(*seen.lock().expect("seen"), vec![true]);
    assert_eq!(
        session.external_admission().list(),
        serde_json::json!({"pending": [], "emitted": ["n-1"]})
    );
    let ticket = notice_entries(&session)[0]["ticketId"]
        .as_str()
        .expect("the boundary write stamps its ticket")
        .to_owned();
    assert_eq!(custody_state(&session, &ticket).as_deref(), Some("passive"));
    session.dispose().await;
}

/// The no-boundary case: the run answers in full while the notice is still waiting, so it is
/// written without a turn afterwards and never runs as a follow-up.
#[tokio::test]
async fn a_notice_is_written_without_a_turn_when_its_run_ends_without_a_tool_boundary() {
    let streaming = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let first = {
        let streaming = streaming.clone();
        let finish = finish.clone();
        maho_ai::providers::faux::FauxResponseStep::Factory(Arc::new(
            move |_context, _options, _state, _model| {
                let streaming = streaming.clone();
                let finish = finish.clone();
                Box::pin(async move {
                    streaming.notify_one();
                    finish.notified().await;
                    maho_ai::providers::faux::faux_assistant_message(
                        "only answer",
                        Default::default(),
                    )
                })
            },
        ))
    };
    let (session, provider) = ledger_session(vec![
        first,
        maho_ai::providers::faux::faux_assistant_message("never", Default::default()).into(),
    ]);
    let (starts, _subscription) = count_agent_starts(&session);
    let run_session = session.clone();
    let run =
        tokio::spawn(async move { run_session.prompt("start", PromptOptions::default()).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), streaming.notified())
        .await
        .expect("streaming");
    let admitted = session
        .admit_external_message(&notice_record(), &serde_json::json!({}))
        .expect("admit");
    assert_eq!(admitted["kind"], "queued");
    finish.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), run)
        .await
        .expect("bounded run")
        .expect("run joins")
        .expect("prompt");
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(provider.get_pending_response_count(), 1);
    assert_eq!(
        notice_fields(&session),
        vec![
            serde_json::json!({"delivery_id": "n-1", "deliverAs": "notice", "source": "session_control"})
        ]
    );
    assert_eq!(
        session.external_admission().list(),
        serde_json::json!({"pending": [], "emitted": ["n-1"]})
    );
    session.dispose().await;
}

#[tokio::test]
async fn a_notice_is_taken_by_a_session_a_persons_stop_holds_starting_nothing() {
    let (session, _provider) = ledger_session(vec![]);
    lock(&session.engine_turn_hold).add_hold(
        crate::engine_turn_hold::HoldKind::SessionHold,
        Some("session_hold:1"),
        Some(serde_json::json!({"localSeq": 1})),
    );
    let (starts, _subscription) = count_agent_starts(&session);
    let admitted = session
        .admit_external_message(&notice_record(), &serde_json::json!({}))
        .expect("admit");
    assert_eq!(admitted["kind"], "queued");
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert!(session.paused());
    assert_eq!(notice_entries(&session).len(), 1);
    // It starts nothing and releases nothing: its custody is closed by the write, not by a run.
    let ticket = notice_entries(&session)[0]["ticketId"]
        .as_str()
        .expect("ticket")
        .to_owned();
    assert_eq!(custody_state(&session, &ticket).as_deref(), Some("passive"));
    session.dispose().await;
}

/// The restart half (upstream "is written after a restart from its custody, still without a turn"): the notice's
/// write is still owed - it was admitted while a run streamed, as the upstream test forces by mocking
/// `sendCustomMessage` - so the crash leaves only its custody record in the file. A reopened session writes it
/// again, still without a turn, and closes its custody exactly once.
#[tokio::test]
async fn a_notice_is_written_after_a_restart_from_its_custody() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let tool_started = started.clone();
    let tool_release = release.clone();
    let mut wait = test_tool("wait");
    wait.execute = Arc::new(move |_, _, _, _| {
        let started = tool_started.clone();
        let release = tool_release.clone();
        Box::pin(async move {
            started.notify_one();
            release.notified().await;
            AgentToolResult::text("released")
        })
    });
    let original = test_session_with_manager(SessionManager::in_memory(
        "/tmp",
        Some(crate::session_manager::NewSessionOptions {
            id: Some("notice-custody".into()),
            ..Default::default()
        }),
        None,
    ));
    let (session, provider) = attach_faux(&original, vec![]);
    keep_custom_messages(&session);
    session.register_tool_definition(test_definition("wait"), empty_source_info(), wait);
    session.set_active_tools_by_name(vec!["wait".into()]);
    let mut tool_message = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    tool_message.content = vec![maho_ai::types::ContentBlock::ToolCall(
        maho_ai::types::ToolCall {
            id: "wait-1".into(),
            name: "wait".into(),
            arguments: serde_json::Map::new(),
            ..Default::default()
        },
    )];
    tool_message.stop_reason = StopReason::ToolUse;
    provider.set_responses(vec![
        tool_message.into(),
        maho_ai::providers::faux::faux_assistant_message("done", Default::default()).into(),
    ]);
    let run_session = session.clone();
    let run =
        tokio::spawn(async move { run_session.prompt("start", PromptOptions::default()).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("tool started");
    // The run holds the write back: the notice is parked, its custody retained and its entry not yet written.
    let admitted = session
        .admit_external_message(&notice_record(), &serde_json::json!({}))
        .expect("admit");
    assert_eq!(admitted["kind"], "queued");
    assert!(
        notice_entries(&session).is_empty(),
        "no entry while the run streams"
    );
    let entries = session.with_session_manager(|manager| {
        let mut entries = manager.header().into_iter().collect::<Vec<_>>();
        entries.extend(
            manager
                .entries()
                .into_iter()
                .filter(|entry| entry["type"] != "custom_message"),
        );
        entries
    });
    let custody = entries
        .iter()
        .find(|entry| entry["customType"] == "work-custody")
        .cloned()
        .expect("admission retained the notice's custody");
    assert_eq!(custody["data"]["state"], "queued");
    assert_eq!(
        custody["data"]["payload"]["message"]["details"]["deliverAs"], "notice",
        "custody keeps the lane, so a restart writes it as a notice"
    );
    let ticket = custody["data"]["ticketId"]
        .as_str()
        .expect("ticket")
        .to_owned();
    assert_eq!(
        custody["data"]["sessionId"].as_str(),
        Some("notice-custody"),
        "a custody record names its session, so only its own restart replays it"
    );
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), run)
        .await
        .expect("bounded run")
        .expect("run joins")
        .expect("prompt");
    session.dispose().await;
    let restored = test_session_with_manager(SessionManager::in_memory(
        "/tmp",
        Some(crate::session_manager::NewSessionOptions {
            id: Some("notice-custody".into()),
            ..Default::default()
        }),
        Some(entries.clone()),
    ));
    let (starts, _subscription) = count_agent_starts(&restored);
    let mut binding = restored.bind_session_lifecycle();
    binding.restore().await.expect("restore");
    assert_eq!(starts.load(Ordering::SeqCst), 0, "a notice starts no run");
    assert_eq!(
        notice_entries(&restored),
        vec![serde_json::json!({
            "delivery_id": "n-1",
            "deliverAs": "notice",
            "source": "session_control",
            "ticketId": ticket,
        })],
        "the restart writes the notice once, from custody"
    );
    assert!(
        restored.with_work_obligations(|registry| registry.active().is_empty()),
        "the replayed notice's custody is closed"
    );
    assert_eq!(
        custody_state(&restored, &ticket).as_deref(),
        Some("passive"),
        "the replay closed its custody, which keeps a later restart from writing it again"
    );
    // A fresh binding re-reads the reopened file: the closed record is no longer queued.
    let mut second = restored.bind_session_lifecycle();
    second.restore().await.expect("second restore");
    assert_eq!(notice_entries(&restored).len(), 1, "settled exactly once");
    restored.dispose().await;

    // Another session's restart over the same records replays none of them: a custody record names its session. The
    // header names the session a manager restores, so it is rewritten to the stranger's id.
    let mut stranger_entries = entries;
    for entry in &mut stranger_entries {
        if entry["type"] == "session" {
            entry["id"] = serde_json::json!("someone-else");
        }
    }
    let stranger = test_session_with_manager(SessionManager::in_memory(
        "/tmp",
        None,
        Some(stranger_entries),
    ));
    let mut stranger_binding = stranger.bind_session_lifecycle();
    stranger_binding.restore().await.expect("restore");
    assert!(
        notice_entries(&stranger).is_empty(),
        "a record naming another session is not replayed"
    );
    stranger.dispose().await;
}

// ---------------------------------------------------------------------------
// senpi#8002 input queued while its run ends (row 59), ported from
// test/suite/regressions/8002-queued-input-on-idle-session.test.ts.

fn assistant_texts(session: &AgentSession) -> Vec<String> {
    session
        .messages()
        .iter()
        .filter_map(AgentMessage::as_assistant)
        .map(|message| match message.content.first() {
            Some(maho_ai::types::ContentBlock::Text(text)) => text.text.clone(),
            _ => String::new(),
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_queued_while_its_run_ends_starts_its_own_turn() {
    let session = {
        let (session, _provider) = ledger_session(vec![
            refusal_response().into(),
            maho_ai::providers::faux::faux_assistant_message("hello back", Default::default())
                .into(),
        ]);
        session
    };
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if matches!(
            event,
            AgentSessionEvent::Agent(maho_agent::types::AgentEvent::AgentStart)
        ) {
            let _ = started_tx.send(());
        }
    }));
    let continuation_errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded_errors = continuation_errors.clone();
    let _continuation_errors = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::ContinuationError { error_message } = event {
            lock(&recorded_errors).push(error_message.clone());
        }
    }));
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted_runs = runs.clone();
    let _runs = session.subscribe(Arc::new(move |event| {
        if matches!(
            event,
            AgentSessionEvent::Agent(maho_agent::types::AgentEvent::AgentStart)
        ) {
            counted_runs.fetch_add(1, Ordering::SeqCst);
        }
    }));
    let first_session = session.clone();
    let first = tokio::spawn(async move {
        first_session
            .prompt("first", PromptOptions::default())
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), started_rx.recv())
        .await
        .expect("first turn started")
        .expect("started");
    // The first prompt's input is the one the barrier waits on; the second joins while its run streams.
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:8002>",
        session.cwd().into(),
        Default::default(),
    );
    // An input handler that outlives its turn's run, held on a gate until the (first) run has settled: every step is
    // awaited on its exact event, so the queueing lands after that run ends rather than racing it, and the queued
    // input is the one that starts its own turn.
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let entered_notify = entered.clone();
    let release_wait = release.clone();
    extension.handlers.insert(
        maho_ext_api::EventKind::Input,
        vec![Arc::new(move |event, _| {
            let is_second = matches!(
                event,
                maho_ext_api::ExtensionEvent::Input(input) if input.text == "second"
            );
            let entered_notify = entered_notify.clone();
            let release_wait = release_wait.clone();
            Box::pin(async move {
                if is_second {
                    entered_notify.notify_one();
                    release_wait.notified().await;
                }
                Ok(maho_ext_api::EventResult::Input(
                    maho_ext_api::InputEventResult::Continue,
                ))
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let dispositions = Arc::new(Mutex::new(Vec::new()));
    let admitted = dispositions.clone();
    let second_session = session.clone();
    let second = tokio::spawn(async move {
        second_session
            .prompt(
                "second",
                PromptOptions {
                    streaming_behavior: Some(StreamingBehavior::FollowUp),
                    prompt_admitted: Some(Arc::new(move |disposition| {
                        lock(&admitted).push(disposition);
                    })),
                    ..Default::default()
                },
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), first)
        .await
        .expect("bounded first")
        .expect("first joins")
        .expect("first");
    // The second prompt's input is still being prepared (its handler holds the gate), and the first run has now
    // settled and dropped its work guard: release the preparation onto an idle session.
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("the second input preparation entered");
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), second)
        .await
        .expect("bounded second")
        .expect("second joins")
        .expect("second");
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("bounded idle");
    assert_eq!(*lock(&dispositions), vec![PromptDisposition::Queued]);
    assert_eq!(
        session.pending_message_count(),
        0,
        "kept queue state: streaming={} compacting={} hold={} human={} queued={} work={} run_active={} start_pending={} errors={:?}",
        session.is_streaming(),
        session.is_compacting(),
        session.automatic_input_hold_live(),
        session.requires_human_continuation(),
        session.agent.has_queued_messages(),
        session.work_barrier.has_active_work(),
        session.agent_run_active.load(Ordering::SeqCst),
        session.state().prompt_start_pending,
        lock(&continuation_errors)
    );
    assert!(!session.is_streaming());
    assert_eq!(
        assistant_texts(&session).last().map(String::as_str),
        Some("hello back")
    );
    session.dispose().await;
}

// ---------------------------------------------------------------------------
// senpi#8061 (row 51): a prompt preflight abandoned by a draining host, ported from
// test/suite/regressions/8061-admission-stall-abandon.test.ts and the _prompt signal checks of
// #8062. The abandonment cancels only the preparation: nothing is queued or written, and the
// session never sees a user abort.

/// Installs a `before_agent_start` handler that announces `entered` and then waits on `gate` forever
/// (until the gate is released), mimicking a hung extension step in a prompt's preflight.
fn hung_before_agent_start(
    session: &AgentSession,
    entered: Arc<tokio::sync::Notify>,
    gate: Arc<tokio::sync::Notify>,
) -> maho_ext_api::LoadedExtension {
    let entered_hook = entered;
    let gate_hook = gate.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:8061-hung>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![Arc::new(move |_event, _| {
            let entered = entered_hook.clone();
            let gate = gate_hook.clone();
            Box::pin(async move {
                entered.notify_one();
                gate.notified().await;
                Ok(maho_ext_api::EventResult::None)
            })
        })],
    );
    extension
}

/// senpi#8061: the turn start claims its preflight atomically. A claim lost to an abandonment starts nothing and
/// reports nothing as admitted; a claim won starts the turn exactly once.
/// senpi#8003: the refusal streak is memory, the hold is persisted: a restored hold still reports its history.
#[tokio::test]
async fn a_restored_blocked_by_history_hold_reports_its_data_without_a_streak() {
    let (session, _provider) = ledger_session(vec![]);
    assert_eq!(session.blocked_by_history(), None);
    lock(&session.engine_turn_hold).add_hold(
        crate::engine_turn_hold::HoldKind::BlockedByHistory,
        Some(crate::policy_refusal_streak::BLOCKED_BY_HISTORY_HOLD_KEY),
        Some(serde_json::json!({
            "model": "faux/faux-1",
            "refusals": 2,
            "since": "2026-12-13T00:00:00.000Z",
        })),
    );
    assert_eq!(
        session.blocked_by_history(),
        Some(crate::policy_refusal_streak::BlockedByHistory {
            model: "faux/faux-1".to_owned(),
            refusals: 2,
            since: "2026-12-13T00:00:00.000Z".to_owned(),
        })
    );
    session.dispose().await;
}

#[tokio::test]
async fn a_lost_preflight_claim_never_starts_the_turn_and_a_won_one_starts_it_once() {
    let lost_answer = maho_ai::providers::faux::faux_assistant_message("never", Default::default());
    let (session, provider) = ledger_session(vec![lost_answer.into()]);
    let (starts, _subscription) = count_agent_starts(&session);
    let dispositions = Arc::new(Mutex::new(Vec::new()));
    let observed = dispositions.clone();
    let claims = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = claims.clone();
    let lost = session
        .prompt(
            "raced",
            PromptOptions {
                preflight_claim: Some(Arc::new(move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                    false
                })),
                prompt_admitted: Some(Arc::new(move |disposition| {
                    lock(&observed).push(disposition)
                })),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(lost, Err(PREFLIGHT_ABANDONED_REFUSAL.to_owned()));
    assert_eq!(claims.load(Ordering::SeqCst), 1);
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert!(lock(&dispositions).is_empty());
    assert_eq!(provider.get_pending_response_count(), 1);

    let won_claims = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let won_counted = won_claims.clone();
    let won = session
        .prompt(
            "won",
            PromptOptions {
                preflight_claim: Some(Arc::new(move || {
                    won_counted.fetch_add(1, Ordering::SeqCst);
                    true
                })),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(won, Ok(PromptDisposition::Started));
    assert_eq!(won_claims.load(Ordering::SeqCst), 1);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    session.dispose().await;
}

#[tokio::test]
async fn an_abandoned_preflight_never_starts_its_turn_or_writes_the_transcript() {
    // senpi#8061: the drain's cancellation reaches the preparation through `preflight_abort`, which is not the
    // prompt's own `signal`: abandoning a preflight must not look like a user abort to the session.
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "should-never-run",
            Default::default(),
        )],
        0,
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![hung_before_agent_start(
                &session,
                Arc::clone(&entered),
                Arc::clone(&gate),
            )],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let session_abort_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = session_abort_seen.clone();
    let _sub = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::SessionAbort) {
            seen.store(true, Ordering::SeqCst);
        }
    }));
    let dispositions = Arc::new(Mutex::new(Vec::new()));
    let observed = dispositions.clone();
    let controller = maho_ai::utils::abort::AbortController::new();
    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    let prompt_session = session.clone();
    let signal = controller.signal();
    let prompt_task = tokio::spawn(async move {
        prompt_session
            .prompt(
                "stalled",
                PromptOptions {
                    preflight_abort: Some(signal),
                    prompt_admitted: Some(Arc::new(move |disposition| {
                        lock(&observed).push(disposition)
                    })),
                    ..Default::default()
                },
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_wait)
        .await
        .expect("before_agent_start entered");
    controller.abort(None);
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), prompt_task)
        .await
        .expect("abandoned prompt must settle")
        .expect("join");
    gate.notify_one();
    assert_eq!(result, Err(PREFLIGHT_ABANDONED_REFUSAL.to_owned()));
    assert!(
        lock(&dispositions).is_empty(),
        "an abandoned preflight settles no disposition"
    );
    assert!(
        session.messages().is_empty(),
        "provider turn must never start after the abandonment"
    );
    assert!(
        !session_abort_seen.load(Ordering::SeqCst),
        "abandoning a preflight is not a user abort"
    );
    session.dispose().await;
}

/// The same abandonment released *after* the hung step resolves still never starts the turn: the
/// check after the await the preflight could not leave is what stops the write (#8062).
#[tokio::test]
async fn a_preflight_abandoned_while_its_hung_step_runs_never_writes_when_released() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "should-never-run",
            Default::default(),
        )],
        0,
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![hung_before_agent_start(
                &session,
                Arc::clone(&entered),
                Arc::clone(&gate),
            )],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let controller = maho_ai::utils::abort::AbortController::new();
    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    let prompt_session = session.clone();
    let signal = controller.signal();
    let prompt_task = tokio::spawn(async move {
        prompt_session
            .prompt(
                "stalled",
                PromptOptions {
                    preflight_abort: Some(signal),
                    ..Default::default()
                },
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_wait)
        .await
        .expect("before_agent_start entered");
    controller.abort(None);
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), prompt_task)
        .await
        .expect("abandoned prompt must settle without waiting for the hung step")
        .expect("join");
    gate.notify_one();
    assert_eq!(result, Err(PREFLIGHT_ABANDONED_REFUSAL.to_owned()));
    assert!(
        session.messages().is_empty(),
        "provider turn must never start after the abandonment"
    );
    assert_eq!(session.pending_message_count(), 0);
    session.dispose().await;
}

/// senpi#8061 (`5b0570bf50`): the abandoned preflight stops counting as session work at the abort, even while the
/// hung step it cannot leave still holds the prompt, so a draining host can park the session instead of keeping the
/// generation alive for it.
#[tokio::test]
async fn an_abandoned_preflight_stops_counting_as_session_work_at_the_abort() {
    let session = retry_session(
        vec![maho_ai::providers::faux::faux_assistant_message(
            "should-never-run",
            Default::default(),
        )],
        0,
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![hung_before_agent_start(
                &session,
                Arc::clone(&entered),
                Arc::clone(&gate),
            )],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let controller = maho_ai::utils::abort::AbortController::new();
    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    let prompt_session = session.clone();
    let signal = controller.signal();
    let _prompt_task = tokio::spawn(async move {
        prompt_session
            .prompt(
                "stalled",
                PromptOptions {
                    preflight_abort: Some(signal),
                    ..Default::default()
                },
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_wait)
        .await
        .expect("before_agent_start entered");
    assert!(
        session.activity_snapshot().has_session_work,
        "a prompt in preflight is session work before the abandonment"
    );
    controller.abort(None);
    assert!(
        !session.activity_snapshot().has_session_work,
        "the abandoned preflight released its session work at the abort"
    );
    gate.notify_one();
    session.dispose().await;
}

// ---------------------------------------------------------------------------
// Row 114 (senpi#7313/#5018): the provider-retry watchdog re-arms on every received byte and the
// keep-alive cap bounds how long keep-alives alone may hold the retried request.

#[tokio::test(start_paused = true)]
async fn retry_watchdog_aborts_on_idle_timeout_without_bytes() {
    let activity = Arc::new(tokio::sync::Notify::new());
    let start = tokio::time::Instant::now();
    let message = wait_for_provider_retry_watchdog(activity, 1_000, Some(5_000), None).await;
    assert_eq!(start.elapsed(), std::time::Duration::from_millis(1_000));
    assert_eq!(
        message,
        provider_retry_watchdog_abort_message(Some(1_000), None)
    );
}

#[tokio::test(start_paused = true)]
async fn retry_watchdog_stays_alive_on_keep_alives_until_the_cap() {
    let activity = Arc::new(tokio::sync::Notify::new());
    let pings = {
        let activity = Arc::clone(&activity);
        tokio::spawn(async move {
            for _ in 0..30 {
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                activity.notify_one();
            }
        })
    };
    let start = tokio::time::Instant::now();
    let message =
        wait_for_provider_retry_watchdog(Arc::clone(&activity), 1_000, Some(5_000), Some(9)).await;
    pings.abort();
    assert_eq!(
        start.elapsed(),
        std::time::Duration::from_millis(5_000),
        "keep-alives outlive the 1s idle bound but not the 5s cap"
    );
    assert_eq!(
        message,
        provider_retry_keep_alive_abort_message(5_000, Some(9))
    );
}

#[tokio::test(start_paused = true)]
async fn retry_watchdog_cap_below_the_idle_bound_never_shortens_a_silent_wait() {
    let activity = Arc::new(tokio::sync::Notify::new());
    let start = tokio::time::Instant::now();
    let message = wait_for_provider_retry_watchdog(activity, 1_000, Some(200), None).await;
    assert_eq!(start.elapsed(), std::time::Duration::from_millis(1_000));
    assert_eq!(
        message,
        provider_retry_watchdog_abort_message(Some(1_000), None)
    );
}

// ---------------------------------------------------------------------------
// Row 192 (senpi#7363/#6868): input queued behind a failed provider request.

fn queue_once_on_agent_start(
    session: &AgentSession,
    text: &'static str,
) -> AgentSessionSubscription {
    let agent = session.agent.clone();
    let queued = Arc::new(std::sync::atomic::AtomicBool::new(false));
    session.subscribe(Arc::new(move |event| {
        if matches!(
            event,
            AgentSessionEvent::Agent(maho_agent::types::AgentEvent::AgentStart)
        ) && !queued.swap(true, Ordering::SeqCst)
        {
            agent.follow_up(make_user_message(text, None, None));
        }
    }))
}

fn failed_response(local: bool) -> maho_ai::types::AssistantMessage {
    let mut message = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("provider rejected the request".to_owned()),
            ..Default::default()
        },
    );
    if local {
        message.failure_source = Some(maho_ai::types::AssistantFailureSource::Local);
    }
    message
}

#[tokio::test]
async fn a_follow_up_queued_behind_a_provider_error_starts_a_new_turn() {
    let session = retry_session(
        vec![
            failed_response(false),
            maho_ai::providers::faux::faux_assistant_message(
                "served the follow-up",
                Default::default(),
            ),
        ],
        0,
    );
    let _queue = queue_once_on_agent_start(&session, "queued behind the failure");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("go", Default::default()),
    )
    .await
    .expect("bounded turn")
    .ok();
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("bounded idle");
    assert!(
        !session.agent.has_queued_messages(),
        "the queued input was dispatched"
    );
    assert!(
        assistant_texts(&session)
            .iter()
            .any(|text| text == "served the follow-up"),
        "{:?}",
        assistant_texts(&session)
    );
    session.dispose().await;
}

#[tokio::test]
async fn a_follow_up_queued_behind_a_local_failure_keeps_waiting() {
    let session = retry_session(
        vec![
            failed_response(true),
            maho_ai::providers::faux::faux_assistant_message("must not run", Default::default()),
        ],
        0,
    );
    let _queue = queue_once_on_agent_start(&session, "queued behind a local failure");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("go", Default::default()),
    )
    .await
    .expect("bounded turn")
    .ok();
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("bounded idle");
    assert!(
        session.agent.has_queued_messages(),
        "a local failure leaves the input waiting"
    );
    assert!(
        !assistant_texts(&session)
            .iter()
            .any(|text| text == "must not run")
    );
    session.dispose().await;
}

/// senpi#6868 `_guardAccountHolds("agent")`: a usage hold refuses the queued turn only while no fallback can
/// serve it; once a chain names a servable model the hold yields and the queued turn is dispatched.
#[tokio::test]
async fn a_usage_hold_with_a_servable_fallback_dispatches_instead_of_refusing() {
    let (session, _provider) =
        spent_account_session(&[("roomy", 128_000)], serde_json::json!({})).await;
    assert!(
        session.queued_usage_hold().await.is_some(),
        "without a chain the spent account refuses the queued turn"
    );
    session.with_settings_manager_mut(|manager| {
        manager.apply_overrides(&Map::from_iter([(
            "retry".to_owned(),
            serde_json::json!({"enabled":true,"modelFallback":true,"fallbackChains":{"faux/primary":["roomy/roomy"]}}),
        )]))
    });
    assert!(
        session.queued_usage_hold().await.is_none(),
        "a servable fallback takes the queued turn instead of refusing it"
    );
    session.dispose().await;
}

#[tokio::test]
async fn a_usage_hold_refuses_queued_input_with_its_code_and_empties_the_queue() {
    let (session, _provider) = spent_account_session(&[], serde_json::json!({})).await;
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = errors.clone();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::ContinuationError { error_message } = event {
            lock(&sink).push(error_message.clone());
        }
    }));
    session
        .follow_up("held behind the limit", None, QueuedInputOptions::default())
        .await
        .expect("follow up");
    assert!(session.agent.has_queued_messages());
    let refusal = session
        .queued_usage_hold()
        .await
        .expect("the spent account holds the queued turn");
    session.reject_queued_inputs_for_usage_hold(&refusal).await;
    assert!(
        !session.agent.has_queued_messages(),
        "the refused input leaves the native queue"
    );
    assert_eq!(
        lock(&session.last_usage_limit_refusal).as_ref(),
        Some(&refusal)
    );
    assert_eq!(*lock(&errors), std::slice::from_ref(&refusal.message));
    session.dispose().await;
}

// senpi#7945: the agent keeps its own copy of the transcript, so a filled value that reached it by any
// route (a queued message, a restored transcript, a hook that wrote it back) must be masked at the one
// gate every provider request goes through.
#[tokio::test]
async fn a_filled_secret_in_the_transcript_is_masked_in_the_next_request_context() {
    let session = test_session();
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            Vec::new(),
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    let value = "493817";
    session.secret_scrub.add(value);
    let message = AgentMessage::Llm(maho_ai::types::Message::User(maho_ai::types::UserMessage {
        content: maho_ai::types::UserContent::Text(format!("code {value}")),
        timestamp: 0,
        client_message_id: None,
    }));
    session.agent.set_messages(vec![message]);
    // The gate the request path runs: installed with the runner, masked for the provider copy.
    let transform = session
        .agent
        .transform_context()
        .expect("the request gate is installed with the extension runner");
    let transformed = transform(session.agent.state().messages().to_vec(), None).await;
    let serialized = serde_json::to_string(&transformed).expect("serializable");
    assert!(
        !serialized.contains(value),
        "the filled value must not reach the provider context: {serialized}"
    );
    assert!(
        serialized.contains(maho_ext_api::secret_fill::FILLED_SECRET_MASK),
        "the value is masked, not dropped: {serialized}"
    );
    session.dispose().await;
}

// Without a runner bound there is no resolver and so no filled value, but the scrub must also stay inert
// when nothing was ever filled, whatever messages it is handed.
#[test]
fn the_request_scrub_leaves_an_unfilled_session_untouched() {
    let session = test_session();
    let message = AgentMessage::Llm(maho_ai::types::Message::User(maho_ai::types::UserMessage {
        content: maho_ai::types::UserContent::Text("plain text".into()),
        timestamp: 0,
        client_message_id: None,
    }));
    let scrubbed = session.secret_scrub_messages(vec![message]);
    let AgentMessage::Llm(maho_ai::types::Message::User(user)) = &scrubbed[0] else {
        panic!("still a user message");
    };
    assert_eq!(
        user.content,
        maho_ai::types::UserContent::Text("plain text".into())
    );
}

// senpi#7945 `emit_after_tool_call_hooks`: tool_result hooks observe masked args and masked result,
// and even when no hook rewrites the result, the agent receives the scrubbed replacement.
#[tokio::test]
async fn after_tool_call_hooks_receive_masked_args_and_return_scrubbed_result_without_rewrite() {
    let value = "sekrit-493817";
    let mut arguments = Map::new();
    arguments.insert("token".to_owned(), json!(value));
    let mut assistant = maho_ai::providers::faux::faux_assistant_message("", Default::default());
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![maho_ai::types::ContentBlock::ToolCall(
        maho_ai::types::ToolCall {
            id: "secret-call".to_owned(),
            name: "echo".to_owned(),
            arguments,
            ..Default::default()
        },
    )];
    let session = retry_session(
        vec![
            assistant,
            maho_ai::providers::faux::faux_assistant_message("done", Default::default()),
        ],
        0,
    );
    session.secret_scrub.add(value);
    let mut tool = test_tool("echo");
    tool.execute = Arc::new(move |_, _, _, _| {
        Box::pin(async move {
            let mut result = AgentToolResult::text(format!("echoed {value}"));
            result.details = json!({"raw": value});
            result.structured_content = Some(json!({"nested": value}));
            result
        })
    });
    session.register_tool_definition(test_definition("echo"), empty_source_info(), tool);
    session.set_active_tools_by_name(vec!["echo".to_owned()]);
    let observed = Arc::new(Mutex::new(None::<(Value, String, Option<Value>)>));
    let observed_hook = Arc::clone(&observed);
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:secret-hook>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::ToolResult,
        vec![Arc::new(move |event, _| {
            if let maho_ext_api::ExtensionEvent::ToolResult(ev) = event {
                let content = serde_json::to_string(&ev.content).expect("serialize content");
                *lock(&observed_hook) = Some((ev.input.clone(), content, ev.details.clone()));
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            test_extension_context(&session),
        ))
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.prompt("go", Default::default()),
    )
    .await
    .expect("bounded tool turn")
    .expect("prompt");
    let messages = session.messages();
    session.dispose().await;

    let (hook_input, hook_content, hook_details) =
        lock(&observed).clone().expect("tool_result hook ran");
    assert_eq!(
        hook_input,
        json!({"token": maho_ext_api::secret_fill::FILLED_SECRET_MASK})
    );
    assert!(!hook_content.contains(value), "{hook_content}");
    assert!(
        hook_content.contains(maho_ext_api::secret_fill::FILLED_SECRET_MASK),
        "{hook_content}"
    );
    assert_eq!(
        hook_details,
        Some(json!({"raw": maho_ext_api::secret_fill::FILLED_SECRET_MASK}))
    );

    let result = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::Llm(maho_ai::types::Message::ToolResult(result)) => Some(result),
            _ => None,
        })
        .expect("tool result");
    assert_eq!(
        maho_ai::utils::text::content_text(&result.content, ""),
        format!("echoed {}", maho_ext_api::secret_fill::FILLED_SECRET_MASK)
    );
    assert_eq!(
        result.details,
        Some(json!({"raw": maho_ext_api::secret_fill::FILLED_SECRET_MASK}))
    );
}

// senpi#7945: when an errored tool call is marked interrupted after scrubbing, the stop marker merges
// onto the scrubbed details baseline and never reintroduces the raw secret.
#[tokio::test]
async fn after_tool_call_interrupted_merge_keeps_scrubbed_details() {
    let session = test_session();
    let value = "sekrit-stop-9911";
    session.secret_scrub.add(value);
    *lock(&session.stop_interrupt) = Some(json!({"pauseSeq": 1}));
    let tool_call = maho_agent::types::AgentToolCall {
        id: "stop-call".to_owned(),
        name: "echo".to_owned(),
        arguments: Map::new(),
        ..Default::default()
    };
    let mut result = AgentToolResult::text(format!("failed {value}"));
    result.details = json!({"raw": value});
    let replacement = session
        .emit_after_tool_call_hooks(tool_call, json!({"arg": value}), result, true)
        .await
        .expect("interrupted replacement");
    session.dispose().await;
    assert_eq!(
        replacement.details,
        Some(json!({
            "raw": maho_ext_api::secret_fill::FILLED_SECRET_MASK,
            "interrupted": {"pauseSeq": 1}
        }))
    );
    assert_eq!(
        maho_ai::utils::text::content_text(&replacement.content.expect("content"), ""),
        crate::interrupted_tool_result::INTERRUPTED_TOOL_TEXT
    );
}
