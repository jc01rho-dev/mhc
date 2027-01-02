use maho_test_support::{
    faux::{FauxResponse, FauxScript},
    faux_session::FauxSession,
};

/// The mounted host's history-fetch channel sender, shared behind the mode's mount.
type HistorySender = std::sync::Arc<
    std::sync::Mutex<
        Option<tokio::sync::mpsc::UnboundedSender<(u64, Result<Vec<serde_json::Value>, String>)>>,
    >,
>;

struct EditorHost;
impl maho_tui::components::editor::EditorTuiHost for EditorHost {
    fn request_render(&self) {}
    fn terminal_rows(&self) -> usize {
        36
    }
}

/// Counts the redraw hooks a mode requests through its host, so tests can assert that a committed
/// theme or an appearance change asks the frame loop for a full repaint.
#[derive(Default)]
struct RedrawTrackingHost {
    renders: std::cell::Cell<u64>,
    invalidates: std::cell::Cell<u64>,
    full_redraws: std::cell::Cell<u64>,
}
impl RedrawTrackingHost {
    fn render_requests(&self) -> u64 {
        self.renders.get()
    }
    fn invalidate_requests(&self) -> u64 {
        self.invalidates.get()
    }
    fn full_redraw_requests(&self) -> u64 {
        self.full_redraws.get()
    }
    fn reset(&self) {
        self.renders.set(0);
        self.invalidates.set(0);
        self.full_redraws.set(0);
    }
}
impl maho_tui::components::editor::EditorTuiHost for RedrawTrackingHost {
    fn request_render(&self) {
        self.renders.set(self.renders.get() + 1);
    }
    fn terminal_rows(&self) -> usize {
        36
    }
    fn invalidate(&self) {
        self.invalidates.set(self.invalidates.get() + 1);
    }
    fn request_full_redraw(&self) {
        self.renders.set(self.renders.get() + 1);
        self.full_redraws.set(self.full_redraws.get() + 1);
    }
}

fn native_mode() -> (
    maho_interactive::interactive_mode::InteractiveMode,
    tempfile::TempDir,
) {
    native_mode_with_provider(None, "faux", "faux-1", false)
}

fn native_mode_with_provider(
    cwd_override: Option<&str>,
    provider_id: &str,
    model_id: &str,
    unknown_initial_model: bool,
) -> (
    maho_interactive::interactive_mode::InteractiveMode,
    tempfile::TempDir,
) {
    native_mode_with_session_and_provider(
        cwd_override,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        provider_id,
        model_id,
        unknown_initial_model,
    )
}

fn native_mode_at(
    cwd_override: Option<&str>,
) -> (
    maho_interactive::interactive_mode::InteractiveMode,
    tempfile::TempDir,
) {
    native_mode_with_provider(cwd_override, "faux", "faux-1", false)
}

fn native_mode_with_session(
    cwd_override: Option<&str>,
    session_manager: impl FnOnce(&str) -> maho_core::session_manager::SessionManager,
) -> (
    maho_interactive::interactive_mode::InteractiveMode,
    tempfile::TempDir,
) {
    native_mode_with_session_and_provider(cwd_override, session_manager, "faux", "faux-1", false)
}

fn native_mode_with_session_and_provider(
    cwd_override: Option<&str>,
    session_manager: impl FnOnce(&str) -> maho_core::session_manager::SessionManager,
    provider_id: &str,
    model_id: &str,
    unknown_initial_model: bool,
) -> (
    maho_interactive::interactive_mode::InteractiveMode,
    tempfile::TempDir,
) {
    let (mode, directory, _) = native_mode_with_session_and_provider_retaining_session(
        cwd_override,
        session_manager,
        provider_id,
        model_id,
        unknown_initial_model,
    );
    (mode, directory)
}

pub(crate) fn native_mode_with_session_and_provider_retaining_session(
    cwd_override: Option<&str>,
    session_manager: impl FnOnce(&str) -> maho_core::session_manager::SessionManager,
    provider_id: &str,
    model_id: &str,
    unknown_initial_model: bool,
) -> (
    maho_interactive::interactive_mode::InteractiveMode,
    tempfile::TempDir,
    std::sync::Arc<maho_core::agent_session::AgentSession>,
) {
    use maho_ai::providers::faux::{FauxAssistantMessageOptions, faux_assistant_message};
    native_mode_with_session_provider_and_responses(
        cwd_override,
        session_manager,
        provider_id,
        model_id,
        unknown_initial_model,
        vec![
            faux_assistant_message(
                "hello",
                FauxAssistantMessageOptions {
                    timestamp: Some(0),
                    ..Default::default()
                },
            )
            .into(),
        ],
    )
}

fn native_mode_with_session_provider_and_responses(
    cwd_override: Option<&str>,
    session_manager: impl FnOnce(&str) -> maho_core::session_manager::SessionManager,
    provider_id: &str,
    model_id: &str,
    unknown_initial_model: bool,
    responses: Vec<maho_ai::providers::faux::FauxResponseStep>,
) -> (
    maho_interactive::interactive_mode::InteractiveMode,
    tempfile::TempDir,
    std::sync::Arc<maho_core::agent_session::AgentSession>,
) {
    native_mode_with_session_provider_responses_and_host(
        cwd_override,
        session_manager,
        provider_id,
        model_id,
        unknown_initial_model,
        responses,
        std::rc::Rc::new(EditorHost),
    )
}

fn native_mode_with_editor_host(
    editor_host: std::rc::Rc<dyn maho_tui::components::editor::EditorTuiHost>,
) -> (
    maho_interactive::interactive_mode::InteractiveMode,
    tempfile::TempDir,
) {
    use maho_ai::providers::faux::{FauxAssistantMessageOptions, faux_assistant_message};
    let (mode, directory, _) = native_mode_with_session_provider_responses_and_host(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
        vec![
            faux_assistant_message(
                "hello",
                FauxAssistantMessageOptions {
                    timestamp: Some(0),
                    ..Default::default()
                },
            )
            .into(),
        ],
        editor_host,
    );
    (mode, directory)
}

fn native_mode_with_session_provider_responses_and_host(
    cwd_override: Option<&str>,
    session_manager: impl FnOnce(&str) -> maho_core::session_manager::SessionManager,
    provider_id: &str,
    model_id: &str,
    unknown_initial_model: bool,
    responses: Vec<maho_ai::providers::faux::FauxResponseStep>,
    editor_host: std::rc::Rc<dyn maho_tui::components::editor::EditorTuiHost>,
) -> (
    maho_interactive::interactive_mode::InteractiveMode,
    tempfile::TempDir,
    std::sync::Arc<maho_core::agent_session::AgentSession>,
) {
    use maho_ai::providers::faux::{
        FauxModelDefinition, RegisterFauxProviderOptions, faux_provider, faux_streams,
    };
    use maho_core::agent_session::{AgentSession, AgentSessionConfig};
    use std::sync::Arc;
    let directory = tempfile::tempdir().expect("directory");
    let cwd = cwd_override.map_or_else(
        || directory.path().to_string_lossy().into_owned(),
        str::to_owned,
    );
    let provider = faux_provider(RegisterFauxProviderOptions {
        api: Some("faux".into()),
        provider: Some(provider_id.into()),
        models: Some(vec![FauxModelDefinition {
            id: model_id.into(),
            ..Default::default()
        }]),
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    let model = if unknown_initial_model {
        maho_ai::types::Model {
            provider: "unknown".into(),
            id: "unknown".into(),
            ..provider.get_model(Some(model_id)).expect("model")
        }
    } else {
        provider.get_model(Some(model_id)).expect("model")
    };
    provider.set_responses(responses);
    let streams = faux_streams(provider.core.clone());
    let stream_fn: maho_agent::types::StreamFn = Arc::new(move |model, context, options| {
        let mut context = context.clone();
        context.system_prompt = context.system_prompt.filter(|prompt| !prompt.is_empty());
        streams.stream_simple(model, &context, options.map(|options| options.simple))
    });
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(directory.path().join("models.json")),
            auth_path: Some(directory.path().join("auth.json")),
            providers: Some(vec![provider.provider.clone()]),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let session = AgentSession::new(AgentSessionConfig {
        agent: maho_agent::Agent::new(maho_agent::AgentOptions {
            initial_state: Some(maho_agent::agent::PartialAgentState {
                model: Some(model),
                ..Default::default()
            }),
            stream_fn: Some(stream_fn),
            ..Default::default()
        }),
        session_manager: session_manager(&cwd),
        settings_manager: maho_core::settings_manager::SettingsManager::from_storage(
            Box::new(maho_core::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: cwd.clone(),
        agent_dir: Some(cwd),
        fallback_now: Some(Arc::new(|| 0.0)),
        retry_random: Some(Arc::new(|| 0.5)),
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: Default::default(),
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
        auto_title_sessions: Some(false),
    })
    .expect("session");
    let session = Arc::new(session);
    let mode = maho_interactive::interactive_mode::InteractiveMode::new(
        session.clone(),
        maho_interactive::theme::Theme::builtin(
            "dark",
            maho_interactive::theme::ColorMode::Truecolor,
        )
        .expect("theme"),
        editor_host,
    );
    (mode, directory, session)
}

#[tokio::test]
async fn native_prompt_renders_one_user_card_and_one_completed_assistant() {
    let (mut mode, _directory) = native_mode();
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            mode.submit("hi", Default::default())
        )
        .await
        .expect("bounded turn")
        .expect("prompt"),
        maho_core::agent_session::PromptDisposition::Started
    );
    assert!(mode.agent_idle);
    for width in [40, 80, 120] {
        // The transcript, not the dock: the footer prints the temp-directory cwd, whose random
        // suffix could contain the echoed prompt.
        let (document, _dock) = mode.render_split(width);
        let text = document.join("\n");
        assert_eq!(text.matches("hi").count(), 1, "user echo at {width}");
        assert_eq!(text.matches("hello").count(), 1, "assistant at {width}");
    }
}

#[tokio::test]
async fn native_faux_events_include_user_and_final_assistant_before_idle() {
    let session = FauxSession::new(FauxScript {
        name: "interactive-native".into(),
        prompt: "hi".into(),
        responses: vec![FauxResponse {
            content: "hello".into(),
            stop_reason: "stop".into(),
        }],
    });
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), session.run_native())
        .await
        .expect("bounded turn")
        .expect("native session");
    let events: Vec<maho_agent::types::AgentEvent> =
        serde_json::from_value(result["events"].clone()).expect("native typed events");
    assert!(matches!(
        events.first(),
        Some(maho_agent::types::AgentEvent::AgentStart)
    ));
    assert!(matches!(
        events.last(),
        Some(maho_agent::types::AgentEvent::AgentEnd { .. })
    ));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, maho_agent::types::AgentEvent::MessageEnd { .. }))
            .count(),
        2
    );
}

#[test]
fn tool_lifecycle_updates_one_card_and_replaces_partial_result() {
    use maho_agent::types::AgentEvent;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.handle_event(&AgentEvent::ToolExecutionStart {
        parent_tool_call_id: None,
        tool_call_id: "call-1".into(),
        tool_name: "custom".into(),
        args: serde_json::json!({}),
    });
    mode.handle_event(&AgentEvent::ToolExecutionUpdate {
        parent_tool_call_id: None,
        tool_call_id: "call-1".into(),
        tool_name: "custom".into(),
        args: serde_json::json!({}),
        partial_result: serde_json::json!({"content":[{"type":"text","text":"partial-value"}]}),
    });
    assert!(mode.render(80).join("\n").contains("partial-value"));
    mode.handle_event(&AgentEvent::ToolExecutionEnd {
        parent_tool_call_id: None,
        tool_call_id: "call-1".into(),
        tool_name: "custom".into(),
        result: serde_json::json!({"content":[{"type":"text","text":"final-value"}]}),
        is_error: false,
    });
    let rendered = mode.render(80).join("\n");
    assert!(!rendered.contains("partial-value"));
    assert_eq!(rendered.matches("final-value").count(), 1);
}

#[test]
fn terminal_title_follows_the_running_tool_then_returns_to_the_normal_title() {
    use maho_agent::types::AgentEvent;
    let (mut mode, directory) = native_mode();
    let app_title = maho_core::config::app_title();
    let cwd_basename = directory
        .path()
        .file_name()
        .expect("cwd basename")
        .to_string_lossy()
        .into_owned();
    let normal = format!("{app_title} - {cwd_basename}");
    assert_eq!(mode.terminal_window_title(), normal);
    assert!(
        !mode.terminal_progress_active(),
        "showTerminalProgress defaults to off"
    );
    mode.handle_event(&AgentEvent::ToolExecutionStart {
        parent_tool_call_id: None,
        tool_call_id: "call-1".into(),
        tool_name: "bash".into(),
        args: serde_json::json!({"command":"ls"}),
    });
    assert_eq!(
        mode.terminal_window_title(),
        format!("{app_title} - Running bash: ls")
    );
    mode.handle_event(&AgentEvent::ToolExecutionEnd {
        parent_tool_call_id: None,
        tool_call_id: "call-1".into(),
        tool_name: "bash".into(),
        result: serde_json::json!({"content":[]}),
        is_error: false,
    });
    assert_eq!(mode.terminal_window_title(), normal);
}

#[test]
fn tool_end_without_start_still_renders_final_result() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.handle_event(&maho_agent::types::AgentEvent::ToolExecutionEnd {
        parent_tool_call_id: None,
        tool_call_id: "orphan".into(),
        tool_name: "custom".into(),
        result: serde_json::json!({"content":[{"type":"text","text":"failed-result"}]}),
        is_error: true,
    });
    assert!(mode.render(80).join("\n").contains("failed-result"));
}

#[tokio::test]
async fn enter_captures_editor_text_clears_draft_and_submits_native_prompt() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.handle_input("hi");
    mode.handle_input("\r");
    assert!(mode.editor.editor.get_text().is_empty());
    assert_eq!(
        mode.submit_editor().await.expect("submit"),
        Some(maho_core::agent_session::PromptDisposition::Started)
    );
    assert!(mode.render(80).join("\n").contains("hello"));
    assert_eq!(
        mode.submit_editor().await.expect("empty submission queue"),
        None
    );
}

/// A startup message ending in a newline (`@clip.wav` alone builds one) keeps the media queued with it.
#[tokio::test]
async fn an_initial_message_with_a_trailing_newline_keeps_its_media() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let audio = maho_ai::types::ContentBlock::Audio(maho_ai::types::AudioContent {
        data: "UklGRg==".into(),
        mime_type: "audio/wav".into(),
    });
    let expected = serde_json::to_value(&audio).expect("audio json");
    mode.enqueue_initial_message("listen\n", None, Some(vec![audio]));
    mode.submit_editor().await.expect("submit");
    let user = session
        .with_session_manager(|manager| manager.entries())
        .into_iter()
        .find(|entry| entry["message"]["role"] == "user")
        .expect("user message");
    assert!(
        user["message"]["content"]
            .as_array()
            .is_some_and(|content| content.contains(&expected)),
        "the audio part reaches the prompt: {user}"
    );
}

#[tokio::test]
async fn a_media_mention_that_starts_a_turn_attaches_the_file() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    std::fs::write(
        std::path::Path::new(&session.cwd()).join("clip.wav"),
        [1u8, 2, 3],
    )
    .expect("clip");
    mode.enqueue_submission("listen to @clip.wav", None);
    mode.submit_editor().await.expect("submit");
    let entries = session.with_session_manager(|manager| manager.entries());
    let user = entries
        .iter()
        .find(|entry| entry["message"]["role"] == "user")
        .expect("user message");
    let audio = serde_json::json!({"type": "audio", "data": "AQID", "mimeType": "audio/wav"});
    assert!(
        user["message"]["content"]
            .as_array()
            .is_some_and(|content| content.contains(&audio)),
        "the mentioned file is attached: {user}"
    );
}

/// Text queued behind a running turn is sent as typed: a mention of a file that is not there does not drop it.
#[tokio::test]
async fn a_media_mention_behind_a_running_turn_is_sent_as_text() {
    let (mut mode, _entered, _polls, _directory) = never_ready_mode();
    mode.enqueue_submission("first", None);
    mode.dispatch_submission().await.expect("first turn");
    mode.enqueue_submission("compare with @missing.wav", None);
    assert_eq!(
        mode.dispatch_submission().await.expect("steered text"),
        Some(maho_core::agent_session::PromptDisposition::Started)
    );
}

async fn next_auth_lifecycle_event(
    mode: &mut maho_interactive::interactive_mode::InteractiveMode,
    events: &mut tokio::sync::broadcast::Receiver<
        maho_interactive::interactive_mode::AuthLifecycleEvent,
    >,
    mut wanted: impl FnMut(&maho_interactive::interactive_mode::AuthLifecycleEvent) -> bool,
) -> maho_interactive::interactive_mode::AuthLifecycleEvent {
    let mut observed = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            tokio::select! {
                event = events.recv() => {
                    let event = event.expect("authentication lifecycle channel");
                    if wanted(&event) { return event; }
                    observed.push(event);
                }
                event = mode.drain_next_auth_event() => {
                    event.expect("authentication event channel");
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("bounded authentication lifecycle event; observed: {observed:?}"))
}

#[tokio::test]
async fn login_api_key_saves_credential_and_logout_removes_it() {
    use maho_interactive::interactive_mode::{AuthLifecycleEvent, AuthLifecycleOutcome};
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode();
    let auth_path = directory.path().join("auth.json");
    let mut events = mode.subscribe_auth_lifecycle();
    mode.enqueue_submission(
        &maho_interactive::interactive_mode::internal_command("/login-provider faux api_key"),
        None,
    );
    assert_eq!(
        mode.dispatch_submission().await.expect("login"),
        Some(maho_core::agent_session::PromptDisposition::Handled)
    );
    assert_eq!(
        next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(
            event,
            AuthLifecycleEvent::PromptReady
        ))
        .await,
        AuthLifecycleEvent::PromptReady
    );
    mode.handle_input("test-key");
    mode.handle_input("\r");
    assert!(
        matches!(next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(event, AuthLifecycleEvent::LoginCompleted { .. })).await,
        AuthLifecycleEvent::LoginCompleted { provider_name, method: maho_interactive::login_outcome::LoginMethod::ApiKey, outcome: AuthLifecycleOutcome::Success }
            if provider_name == "faux")
    );
    assert!(
        matches!(next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(event, AuthLifecycleEvent::LoginCatalogCompleted { .. })).await,
        AuthLifecycleEvent::LoginCatalogCompleted { provider_name, outcome: Ok(()), selection_error: None } if provider_name == "faux")
    );
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&auth_path).expect("auth file"))
            .expect("auth json");
    assert_eq!(stored["faux"]["key"], "test-key");

    let mut events = mode.subscribe_auth_lifecycle();
    mode.enqueue_submission("/logout", None);
    assert_eq!(
        mode.dispatch_submission().await.expect("logout"),
        Some(maho_core::agent_session::PromptDisposition::Handled)
    );
    mode.poll_after_paint(std::task::Waker::noop());
    mode.handle_input("\r");
    assert_eq!(
        mode.dispatch_submission().await.expect("logout provider"),
        Some(maho_core::agent_session::PromptDisposition::Handled)
    );
    mode.poll_after_paint(std::task::Waker::noop());
    assert!(
        matches!(next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(event, AuthLifecycleEvent::LogoutCompleted { .. })).await,
        AuthLifecycleEvent::LogoutCompleted { provider_name, auth_type: maho_interactive::components::oauth_selector::AuthSelectorAuthType::ApiKey, outcome: Ok(()) }
            if provider_name == "faux")
    );
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&auth_path).expect("auth file"))
            .expect("auth json");
    assert!(
        stored.get("faux").is_none(),
        "logout must remove the stored credential: {stored}"
    );
}

struct UnconfirmedChatGptRevocation;

#[async_trait::async_trait]
impl maho_ai::auth::types::OAuthAuth for UnconfirmedChatGptRevocation {
    fn name(&self) -> &str {
        "Offline ChatGPT"
    }

    async fn login(
        &self,
        _: &maho_ai::auth::types::ProviderAuthInteraction,
    ) -> anyhow::Result<maho_ai::auth::types::OAuthCredential> {
        anyhow::bail!("this fixture cannot log in")
    }

    async fn refresh(
        &self,
        _: &maho_ai::auth::types::OAuthCredential,
        _: &maho_ai::utils::abort::AbortSignal,
    ) -> anyhow::Result<maho_ai::auth::types::OAuthCredential> {
        anyhow::bail!("this fixture cannot refresh")
    }

    fn has_revoke(&self) -> bool {
        true
    }

    async fn revoke(
        &self,
        _: &maho_ai::auth::types::OAuthCredential,
        _: Option<maho_ai::auth::types::LogoutOptions>,
    ) -> anyhow::Result<maho_ai::auth::types::OAuthRevocationResult> {
        Ok(maho_ai::auth::types::OAuthRevocationResult::RemoteRevocationUnconfirmed)
    }

    async fn to_auth(
        &self,
        _: &maho_ai::auth::types::OAuthCredential,
    ) -> anyhow::Result<maho_ai::auth::types::ModelAuth> {
        Ok(Default::default())
    }
}

#[tokio::test]
async fn chatgpt_logout_selector_renders_unconfirmed_remote_revocation() {
    use maho_core::credential_accounts::CHATGPT_SUBSCRIPTION;
    use maho_interactive::interactive_mode::AuthLifecycleEvent;
    use maho_tui::tui::Component;

    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        CHATGPT_SUBSCRIPTION,
        "faux-1",
        false,
    );
    let mut runtime = session.model_registry().model_runtime.clone();
    runtime
        .register_provider(
            CHATGPT_SUBSCRIPTION,
            maho_core::provider_composer::ProviderConfigInput {
                oauth: Some(std::sync::Arc::new(UnconfirmedChatGptRevocation)),
                ..Default::default()
            },
        )
        .expect("register fake revoker");
    runtime
        .credentials
        .set(
            CHATGPT_SUBSCRIPTION,
            Some(serde_json::json!({
                "type": "oauth", "access": "fixture-access", "refresh": "fixture-refresh",
                "expires": 4_102_444_800_000_u64, "route": "siwc"
            })),
        )
        .expect("seed isolated auth");
    let mut events = mode.subscribe_auth_lifecycle();
    mode.enqueue_submission("/logout", None);
    mode.dispatch_submission()
        .await
        .expect("open logout selector");
    mode.poll_after_paint(std::task::Waker::noop());
    mode.handle_input("\r");
    mode.dispatch_submission().await.expect("submit provider");
    mode.poll_after_paint(std::task::Waker::noop());
    let outcome = next_auth_lifecycle_event(&mut mode, &mut events, |event| {
        matches!(event, AuthLifecycleEvent::LogoutCompleted { .. })
    })
    .await;
    assert!(matches!(
        outcome,
        AuthLifecycleEvent::LogoutCompleted {
            outcome: Ok(()),
            ..
        }
    ));
    let rendered = mode.render(120).join("\n");
    assert!(rendered.contains("Remote revocation was not confirmed"));
    assert!(rendered.contains("disconnect the app in ChatGPT Settings"));
}

#[tokio::test]
async fn login_cached_default_is_selected_before_catalog_refresh_completes() {
    use maho_interactive::interactive_mode::{AuthLifecycleEvent, AuthLifecycleOutcome};
    use maho_tui::tui::Component;
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "anthropic",
        "claude-opus-5-6",
        true,
    );
    let session_id = session.session_id();
    let mut events = mode.subscribe_auth_lifecycle();
    mode.enqueue_submission(
        &maho_interactive::interactive_mode::internal_command("/login-provider anthropic api_key"),
        None,
    );
    assert_eq!(
        mode.dispatch_submission().await.expect("login"),
        Some(maho_core::agent_session::PromptDisposition::Handled)
    );
    assert_eq!(
        next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(
            event,
            AuthLifecycleEvent::PromptReady
        ))
        .await,
        AuthLifecycleEvent::PromptReady
    );
    mode.handle_input("test-key");
    mode.handle_input("\r");
    assert!(
        matches!(next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(event, AuthLifecycleEvent::LoginCompleted { .. })).await,
        AuthLifecycleEvent::LoginCompleted { provider_name, method: maho_interactive::login_outcome::LoginMethod::ApiKey, outcome: AuthLifecycleOutcome::Success } if provider_name == "anthropic")
    );
    assert_eq!(session.model().provider, "anthropic");
    assert_eq!(session.model().id, "claude-opus-5-6");
    assert_eq!(session.session_id(), session_id);
    assert!(matches!(
        next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(
            event,
            AuthLifecycleEvent::LoginCatalogCompleted { .. }
        ))
        .await,
        AuthLifecycleEvent::LoginCatalogCompleted {
            outcome: Ok(()),
            selection_error: None,
            ..
        }
    ));
    assert_eq!(session.model().provider, "anthropic");
    assert_eq!(session.model().id, "claude-opus-5-6");
    assert_eq!(session.session_id(), session_id);
}

#[tokio::test]
async fn radius_login_selects_its_concrete_default_model() {
    use maho_interactive::interactive_mode::AuthLifecycleEvent;
    use maho_tui::tui::Component;

    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "radius",
        "claude-opus-5-5",
        true,
    );
    let mut events = mode.subscribe_auth_lifecycle();
    mode.enqueue_submission(
        &maho_interactive::interactive_mode::internal_command("/login-provider radius api_key"),
        None,
    );
    assert_eq!(
        mode.dispatch_submission().await.expect("login"),
        Some(maho_core::agent_session::PromptDisposition::Handled)
    );
    next_auth_lifecycle_event(&mut mode, &mut events, |event| {
        matches!(event, AuthLifecycleEvent::PromptReady)
    })
    .await;
    mode.handle_input("test-key");
    mode.handle_input("\r");
    assert!(matches!(
        next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(
            event,
            AuthLifecycleEvent::LoginCatalogCompleted { .. }
        ))
        .await,
        AuthLifecycleEvent::LoginCatalogCompleted {
            outcome: Ok(()),
            selection_error: None,
            ..
        }
    ));
    assert_eq!(session.model().provider, "radius");
    assert_eq!(session.model().id, "claude-opus-5-5");
}

#[tokio::test]
async fn login_catalog_completion_does_not_replace_a_new_session_model() {
    use maho_interactive::interactive_mode::{AuthLifecycleEvent, AuthLifecycleOutcome};
    use maho_tui::tui::Component;
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "anthropic",
        "claude-opus-4-8",
        true,
    );
    let mut events = mode.subscribe_auth_lifecycle();
    mode.enqueue_submission(
        &maho_interactive::interactive_mode::internal_command("/login-provider anthropic api_key"),
        None,
    );
    assert_eq!(
        mode.dispatch_submission().await.expect("login"),
        Some(maho_core::agent_session::PromptDisposition::Handled)
    );
    assert_eq!(
        next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(
            event,
            AuthLifecycleEvent::PromptReady
        ))
        .await,
        AuthLifecycleEvent::PromptReady
    );
    mode.handle_input("test-key");
    mode.handle_input("\r");
    assert!(matches!(
        next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(
            event,
            AuthLifecycleEvent::LoginCompleted { .. }
        ))
        .await,
        AuthLifecycleEvent::LoginCompleted {
            outcome: AuthLifecycleOutcome::Success,
            ..
        }
    ));
    session.new_session(None).await.expect("new session");
    let new_session_id = session.session_id();
    let new_model = session.model();
    assert!(matches!(
        next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(
            event,
            AuthLifecycleEvent::LoginCatalogCompleted { .. }
        ))
        .await,
        AuthLifecycleEvent::LoginCatalogCompleted {
            outcome: Ok(()),
            selection_error: None,
            ..
        }
    ));
    assert_eq!(session.session_id(), new_session_id);
    assert_eq!(session.model().provider, new_model.provider);
    assert_eq!(session.model().id, new_model.id);
}

#[tokio::test]
async fn login_cancel_shows_neutral_status_and_leaves_auth_unchanged() {
    use maho_interactive::interactive_mode::{AuthLifecycleEvent, AuthLifecycleOutcome};
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode();
    let auth_path = directory.path().join("auth.json");
    let before = std::fs::read_to_string(&auth_path).ok();
    let mut events = mode.subscribe_auth_lifecycle();
    mode.enqueue_submission(
        &maho_interactive::interactive_mode::internal_command("/login-provider faux api_key"),
        None,
    );
    assert_eq!(
        mode.dispatch_submission().await.expect("login"),
        Some(maho_core::agent_session::PromptDisposition::Handled)
    );
    assert_eq!(
        next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(
            event,
            AuthLifecycleEvent::PromptReady
        ))
        .await,
        AuthLifecycleEvent::PromptReady
    );
    mode.handle_input("\u{1b}");
    assert!(
        matches!(next_auth_lifecycle_event(&mut mode, &mut events, |event| matches!(event, AuthLifecycleEvent::LoginCompleted { .. })).await,
        AuthLifecycleEvent::LoginCompleted { provider_name, method: maho_interactive::login_outcome::LoginMethod::ApiKey, outcome: AuthLifecycleOutcome::Cancelled }
            if provider_name == "faux")
    );
    assert_eq!(std::fs::read_to_string(&auth_path).ok(), before);
}

#[tokio::test]
async fn empty_enter_does_not_start_provider_turn() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.handle_input("\r");
    assert_eq!(mode.submit_editor().await.expect("empty"), None);
    assert!(mode.agent_idle);
}

#[tokio::test]
async fn rename_command_updates_session_without_consuming_provider_response() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    assert_eq!(
        mode.submit("/rename named-session", Default::default())
            .await
            .expect("rename"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    assert!(mode.render(80).join("\n").contains("named-session"));
    assert_eq!(
        mode.submit("hi", Default::default())
            .await
            .expect("native turn"),
        maho_core::agent_session::PromptDisposition::Started
    );
    assert!(mode.render(80).join("\n").contains("hello"));
}

#[tokio::test]
async fn invalid_thinking_command_does_not_become_provider_input() {
    let (mut mode, _directory) = native_mode();
    assert!(
        mode.submit("/thinking nonsense", Default::default())
            .await
            .is_err()
    );
    assert!(mode.agent_idle);
    assert_eq!(
        mode.submit("hi", Default::default())
            .await
            .expect("native turn"),
        maho_core::agent_session::PromptDisposition::Started
    );
}

#[tokio::test]
async fn rename_without_argument_opens_real_input_and_commits_enter() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    assert_eq!(
        mode.submit("/rename", Default::default())
            .await
            .expect("dialog"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    mode.handle_input("dialog-name");
    mode.handle_input("\r");
    assert!(mode.render(80).join("\n").contains("dialog-name"));
    assert!(mode.editor.editor.get_text().is_empty());
}

#[tokio::test]
async fn rename_warns_when_the_session_normalizes_the_name_and_skips_an_unchanged_commit() {
    use maho_tui::tui::Component;
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    mode.submit("/rename a\nb", Default::default())
        .await
        .expect("rename");
    assert!(
        mode.render(80)
            .join("\n")
            .contains(r#"Session name was normalized from "a\nb" to "a b""#)
    );
    let entries = || {
        session.with_session_manager(|manager| {
            manager
                .entries()
                .iter()
                .filter(|entry| {
                    entry.get("type").and_then(serde_json::Value::as_str) == Some("session_info")
                })
                .count()
        })
    };
    let before = entries();
    mode.submit("/rename", Default::default())
        .await
        .expect("dialog");
    mode.handle_input("\r");
    assert_eq!(
        entries(),
        before,
        "confirming the unchanged name appends no session_info entry"
    );
}

#[tokio::test]
async fn native_footer_reflects_session_name_and_selected_model() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("/name footer-name", Default::default())
        .await
        .expect("rename");
    let snapshot = mode.footer_snapshot();
    assert_eq!(snapshot.session_name.as_deref(), Some("footer-name"));
    assert_eq!(snapshot.model_id.as_deref(), Some("faux-1"));
    let lines = mode.render(120);
    let footer = &lines[lines.len() - 2];
    let status = lines.last().expect("status row");
    assert!(footer.contains("faux-1"), "{footer:?}");
    assert!(
        maho_tui::utils::strip_terminal_sequences(status)
            .trim()
            .is_empty(),
        "{status:?}"
    );
}

#[test]
fn ctrl_c_clear_then_second_press_requests_shutdown_without_timing_luck() {
    let (mut mode, _directory) = native_mode();
    mode.editor.editor.set_text("draft");
    mode.handle_input_at("\x03", 1000);
    assert!(mode.editor.editor.get_text().is_empty());
    assert!(!mode.shutdown_requested);
    mode.handle_input_at("\x03", 1499);
    assert!(mode.shutdown_requested);
}

#[test]
fn a_second_ctrl_c_read_late_after_a_blocked_loop_still_quits() {
    let (mut mode, _directory) = native_mode();
    mode.handle_input_at("\x03", 1000);
    // The loop was blocked: its next frame runs long after the window was due, then reads the press.
    // Painting that frame may itself take long.
    mode.take_frame_rebuild(5000.0);
    mode.handle_input_at("\x03", 5400);
    assert!(mode.shutdown_requested);
}

#[test]
fn a_second_ctrl_c_after_the_window_closed_starts_a_new_one() {
    let (mut mode, _directory) = native_mode();
    mode.handle_input_at("\x03", 1000);
    // The host wakes for the two frames that close the window, and then has no more reason to.
    assert_eq!(mode.quit_window_wait_ms(1100), Some(400));
    mode.take_frame_rebuild(1500.0);
    assert_eq!(mode.quit_window_wait_ms(1500), Some(50));
    mode.take_frame_rebuild(1550.0);
    assert_eq!(mode.quit_window_wait_ms(1550), None);
    mode.handle_input_at("\x03", 1560);
    assert!(!mode.shutdown_requested);
    mode.handle_input_at("\x03", 1600);
    assert!(mode.shutdown_requested);
}

#[test]
fn a_second_ctrl_c_clears_input_typed_since_the_first() {
    let (mut mode, _directory) = native_mode();
    mode.handle_input_at("\x03", 1000);
    mode.editor.editor.set_text("typed between");
    mode.handle_input_at("\x03", 1100);
    assert!(!mode.shutdown_requested);
    assert!(mode.editor.editor.get_text().is_empty());
    mode.handle_input_at("\x03", 1200);
    assert!(mode.shutdown_requested);
}

#[test]
fn question_opens_shortcut_overlay_and_next_key_dismisses_while_typing() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let before = mode.render(80).len();
    mode.handle_input_at("?", 0);
    assert_eq!(mode.editor.editor.get_text(), "?");
    assert!(mode.render(80).len() > before);
    mode.handle_input_at("a", 1);
    assert_eq!(mode.editor.editor.get_text(), "?a");
    assert_eq!(mode.render(80).len(), before);
}

#[tokio::test]
async fn jsonl_export_preserves_native_messages_and_quoted_path() {
    let (mut mode, directory) = native_mode();
    mode.submit("hi", Default::default()).await.expect("prompt");
    let path = directory.path().join("export with spaces.jsonl");
    assert_eq!(
        mode.submit(
            &format!("/export \"{}\"", path.display()),
            Default::default()
        )
        .await
        .expect("export"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    let entries = std::fs::read_to_string(path)
        .expect("export")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("jsonl"))
        .collect::<Vec<_>>();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["type"] == "message")
            .count(),
        2
    );
}

#[test]
fn command_path_parser_preserves_quotes_and_first_argument_semantics() {
    use maho_interactive::interactive_mode::get_path_command_argument;
    assert_eq!(
        get_path_command_argument("/export 'a b.jsonl' ignored", "/export").as_deref(),
        Some("a b.jsonl")
    );
    assert_eq!(
        get_path_command_argument("/export a.jsonl ignored", "/export").as_deref(),
        Some("a.jsonl")
    );
    assert_eq!(
        get_path_command_argument("/export 'unclosed", "/export"),
        None
    );
}

#[tokio::test]
async fn extension_select_uses_real_selector_and_returns_enter_choice() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let choices = vec!["first".into(), "second".into()];
    let selected = ui.select("Pick", &choices, Default::default());
    mode.render(80);
    mode.handle_input_at("\x1b[B", 0);
    mode.handle_input_at("\r", 1);
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), selected)
            .await
            .expect("bounded selector"),
        Some("second".into())
    );
}

#[tokio::test]
async fn extension_input_uses_real_input_and_returns_typed_value() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let answer = ui.input("Name", None, Default::default());
    mode.render(80);
    mode.handle_input_at("typed-value", 0);
    mode.handle_input_at("\r", 1);
    assert_eq!(answer.await.as_deref(), Some("typed-value"));
}

#[test]
fn extension_editor_widgets_and_status_reach_native_surface() {
    use maho_ext_api::{ExtensionUi, WidgetContent};
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.extension_ui.set_editor_text("extension-draft");
    mode.extension_ui.set_widget(
        "fixture",
        Some(WidgetContent::Lines(vec!["widget-value".into()])),
        Default::default(),
    );
    mode.extension_ui
        .set_status("fixture", Some("extension-status"));
    let lines = mode.render(120).join("\n");
    assert_eq!(mode.extension_ui.get_editor_text(), "extension-draft");
    assert!(lines.contains("widget-value"));
    assert!(lines.contains("extension-status"));
    mode.extension_ui
        .set_widget("fixture", None, Default::default());
    assert!(!mode.render(120).join("\n").contains("widget-value"));
}

#[test]
fn assistant_text_segments_remain_on_either_side_of_tool_card() {
    use maho_agent::types::AgentEvent;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let message: maho_agent::types::AgentMessage = serde_json::from_value(serde_json::json!({"role":"assistant", "content":[{"type":"text","text":"before-tool"},{"type":"toolCall","id":"ordered","name":"custom","arguments":{}},{"type":"text","text":"after-tool"}], "api":"faux", "provider":"faux", "model":"faux-1", "usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},"stopReason":"toolUse","timestamp":0})).expect("message");
    mode.handle_event(&AgentEvent::MessageStart {
        message: message.clone(),
        streaming: None,
    });
    mode.handle_event(&AgentEvent::MessageEnd { message });
    mode.handle_event(&AgentEvent::ToolExecutionEnd {
        parent_tool_call_id: None,
        tool_call_id: "ordered".into(),
        tool_name: "custom".into(),
        result: serde_json::json!({"content":[{"type":"text","text":"tool-output"}]}),
        is_error: false,
    });
    let lines = mode.render(80).join("\n");
    assert!(lines.find("before-tool").expect("head") < lines.find("tool-output").expect("tool"));
    assert!(lines.find("tool-output").expect("tool") < lines.find("after-tool").expect("tail"));
    assert_eq!(lines.matches("after-tool").count(), 1);
}

/// senpi e07bfbad0e on the real screen: a key typed while only the streaming answer changed above
/// the viewport must not replay the scrollback; the first key after the turn catches up.
#[test]
fn a_key_typed_while_an_answer_streams_does_not_replay_the_scrollback() {
    use maho_agent::types::AgentEvent;
    use maho_tui::tui::{Component, ScrollbackReplayHold, TuiBase};
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc};
    fn assistant(text: &str) -> maho_agent::types::AgentMessage {
        serde_json::from_value(json!({"role":"assistant", "content":[{"type":"text", "text":text}], "api":"faux", "provider":"faux", "model":"faux-1", "usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},"stopReason":"stop","timestamp":0})).expect("message")
    }
    // A patch preview like upstream's: a count in the first row, above the viewport, and a window of
    // the last lines whose wraps vary. Rows leave the window as others enter it, so no update is a
    // plain append, which would scroll in place and leave nothing stale.
    fn answer(streamed: usize) -> maho_agent::types::AgentMessage {
        let mut rows = vec![
            format!("patch: {streamed} lines"),
            String::new(),
            "```".to_owned(),
        ];
        for line in streamed - 26..streamed {
            rows.push(format!("+ line {line}"));
            rows.extend((0..line % 3).map(|part| format!("  wrap {line}.{part}")));
        }
        rows.push("```".to_owned());
        assistant(&rows.join("\n"))
    }
    let (mut mode, _directory) = native_mode();
    mode.handle_ui_request(
        maho_interactive::interactive_extension_ui::UiRequest::SettingChanged(
            "smoothStreaming".into(),
            json!(false),
        ),
    );
    for index in 0..30 {
        mode.add_history_message(&assistant(&format!("history {index}")));
    }
    mode.handle_event(&AgentEvent::MessageStart {
        message: answer(30),
        streaming: None,
    });
    let mode = Rc::new(RefCell::new(mode));
    let stream = |streamed: usize| {
        let message = answer(streamed);
        let partial = message.as_assistant().expect("assistant").clone();
        mode.borrow_mut().handle_event(&AgentEvent::MessageUpdate {
            message,
            assistant_message_event: maho_ai::types::AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: String::new(),
                partial,
            },
            response_id: None,
        });
    };
    let mut terminal = ScreenTerminal {
        writes: String::new(),
        screen: maho_test_support::vterm::VirtualTerminal::new(80, 20),
        input: None,
        stopped: false,
    };
    let mut base = TuiBase::new();
    base.set_mux_detector(Box::new(|| false));
    base.add_child(mode.clone() as Rc<RefCell<dyn Component>>);
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    stream(30);
    base.do_render(&mut terminal);
    base.set_scrollback_replay_hold(ScrollbackReplayHold::On);

    terminal.writes.clear();
    let replays = base.scrollback_replays();
    for streamed in 31..=33 {
        stream(streamed);
        base.do_render(&mut terminal);
        base.handle_terminal_input("x", false);
        base.do_render(&mut terminal);
    }
    assert_eq!(
        base.scrollback_replays(),
        replays,
        "a key typed mid-stream replayed the scrollback"
    );

    mode.borrow_mut().handle_event(&AgentEvent::MessageEnd {
        message: answer(33),
    });
    base.set_scrollback_replay_hold(ScrollbackReplayHold::UntilInput);
    base.handle_terminal_input("x", false);
    base.do_render(&mut terminal);
    assert!(
        base.scrollback_replays() > replays,
        "the first key after the turn catches the stale rows up"
    );
}

/// senpi 1064: each `message_update` of a stream that grows between tool cards draws every text
/// segment once, on its side of the cards.
#[test]
fn streamed_updates_draw_each_text_segment_once_on_its_side_of_the_tool_cards() {
    use maho_agent::types::AgentEvent;
    use maho_tui::tui::Component;
    use serde_json::{Value, json};
    fn append_to_last_text(content: &mut [Value], delta: &str) {
        if let Some(Value::String(text)) =
            content.last_mut().and_then(|block| block.get_mut("text"))
        {
            text.push_str(delta);
        }
    }
    fn assistant(content: &[Value]) -> maho_agent::types::AgentMessage {
        serde_json::from_value(json!({"role":"assistant", "content":content, "api":"faux", "provider":"faux", "model":"faux-1", "usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},"stopReason":"stop","timestamp":0})).expect("message")
    }
    let deltas: [fn(&mut Vec<Value>); 8] = [
        |content| content.push(json!({"type": "text", "text": "ALPHA 한글"})),
        |content| append_to_last_text(content, " \u{1F44D}\u{1F3FD}"),
        |content| {
            content.push(json!({"type": "toolCall", "id": "t1", "name": "custom", "arguments": {"marker": "TOOL-t1"}}))
        },
        |content| content.push(json!({"type": "text", "text": "BRAVO"})),
        |content| append_to_last_text(content, " 漢字"),
        |content| {
            content.push(json!({"type": "toolCall", "id": "t2", "name": "custom", "arguments": {"marker": "TOOL-t2"}}))
        },
        |content| content.push(json!({"type": "text", "text": "CHARLIE"})),
        |content| append_to_last_text(content, " \u{1F1F0}\u{1F1F7} end"),
    ];
    let (mut mode, _directory) = native_mode();
    mode.handle_ui_request(
        maho_interactive::interactive_extension_ui::UiRequest::SettingChanged(
            "smoothStreaming".into(),
            json!(false),
        ),
    );
    let mut content: Vec<Value> = Vec::new();
    mode.handle_event(&AgentEvent::MessageStart {
        message: assistant(&content),
        streaming: None,
    });

    for (update, delta) in deltas.iter().enumerate() {
        delta(&mut content);
        let message = assistant(&content);
        let partial = message.as_assistant().expect("assistant").clone();
        mode.handle_event(&AgentEvent::MessageUpdate {
            message,
            assistant_message_event: maho_ai::types::AssistantMessageEvent::TextDelta {
                content_index: content.len() - 1,
                delta: String::new(),
                partial,
            },
            response_id: None,
        });

        let lines = mode.render(80).join("\n");
        let positions: Vec<usize> = content
            .iter()
            .map(|block| match block["text"].as_str() {
                Some(text) => {
                    let marker = text.split_once(' ').map_or(text, |(first, _)| first);
                    assert_eq!(
                        lines.matches(marker).count(),
                        1,
                        "update {update}: {marker} drawn once"
                    );
                    lines.find(marker).expect("text segment drawn")
                }
                None => {
                    let marker = format!("TOOL-{}", block["id"].as_str().unwrap_or_default());
                    lines.find(&marker).expect("tool card drawn")
                }
            })
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "update {update}: {positions:?}"
        );
    }
}

#[test]
fn streamed_tool_arguments_finish_with_exact_parsed_arguments() {
    use maho_agent::types::AgentEvent;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let message: maho_agent::types::AgentMessage = serde_json::from_value(serde_json::json!({"role":"assistant", "content":[{"type":"toolCall","id":"arguments","name":"custom","arguments":{"value":"exact-final"}}], "api":"faux", "provider":"faux", "model":"faux-1", "usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},"stopReason":"toolUse","timestamp":0})).expect("message");
    mode.handle_event(&AgentEvent::AgentStart);
    mode.handle_event(&AgentEvent::MessageStart {
        message: message.clone(),
        streaming: None,
    });
    mode.handle_event(&AgentEvent::MessageUpdate {
        message: message.clone(),
        assistant_message_event: maho_ai::types::AssistantMessageEvent::ToolcallDelta {
            content_index: 0,
            delta: "{\"value\":\"partial".into(),
            partial: message.as_assistant().expect("assistant").clone(),
        },
        response_id: None,
    });
    mode.handle_event(&AgentEvent::MessageEnd { message });
    mode.tick(1000.0);
    assert!(mode.render(80).join("\n").contains("exact-final"));
}

#[test]
fn plain_string_user_content_renders_in_native_transcript() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let message = serde_json::from_value(
        serde_json::json!({"role":"user","content":"string-user-message","timestamp":0}),
    )
    .expect("user message");
    mode.handle_event(&maho_agent::types::AgentEvent::MessageStart {
        message,
        streaming: None,
    });
    assert!(mode.render(80).join("\n").contains("string-user-message"));
}

#[tokio::test]
async fn registered_extension_markdown_transformer_reaches_native_assistant() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let mut api = maho_ext_api::ExtensionApi::new(
        maho_ext_api::LoadedExtension::new("native-fixture", "/tmp".into(), Default::default()),
        Default::default(),
        Default::default(),
        Default::default(),
    );
    api.register_markdown_transformer(std::sync::Arc::new(|text, context| {
        if context.message_type == maho_ext_api::MarkdownMessageType::Assistant {
            text.replace("hello", "transformed-reply")
        } else {
            text.into()
        }
    }));
    mode.use_registered_markdown_transformers(&[api.registered]);
    mode.submit("hi", Default::default())
        .await
        .expect("native turn");
    let lines = mode.render(80).join("\n");
    assert!(lines.contains("transformed-reply"));
    assert!(!lines.contains("hello"));
}

#[tokio::test]
async fn rebuilding_native_history_does_not_duplicate_existing_transcript() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("hi", Default::default()).await.expect("turn");
    mode.rebuild_history();
    mode.rebuild_history();
    assert_eq!(mode.render(80).join("\n").matches("hello").count(), 1);
}

#[test]
fn hidden_custom_history_is_not_rendered() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    for display in [false, true] {
        let message =
            maho_agent::types::AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(
                maho_agent::harness::messages::CustomMessage {
                    role: "custom".into(),
                    custom_type: "fixture".into(),
                    content: maho_agent::harness::messages::CustomMessageContent::Text(
                        if display {
                            "visible-value"
                        } else {
                            "hidden-value"
                        }
                        .into(),
                    ),
                    display,
                    details: None,
                    timestamp: 0,
                },
            ));
        mode.add_history_message(&message);
    }
    let rendered = mode.render(80).join("\n");
    assert!(rendered.contains("visible-value"));
    assert!(!rendered.contains("hidden-value"));
}

#[tokio::test]
async fn queued_messages_restore_in_enqueue_order_ahead_of_live_draft() {
    let (mut mode, _directory) = native_mode();
    mode.steer("first").await.expect("steer");
    mode.follow_up("second").await.expect("follow up");
    mode.editor.editor.set_text("draft");
    assert_eq!(mode.restore_queued_messages(false), 2);
    assert_eq!(mode.editor.editor.get_text(), "first\n\nsecond\n\ndraft");
    assert_eq!(mode.restore_queued_messages(false), 0);
}

#[tokio::test]
async fn smooth_reveal_ticks_show_buffered_text_and_final_event_flushes_it() {
    use maho_tui::tui::Component;
    let result = FauxSession::new(FauxScript {
        name: "pacing".into(),
        prompt: "hi".into(),
        responses: vec![FauxResponse {
            content: "paced-reply".into(),
            stop_reason: "stop".into(),
        }],
    })
    .run_native()
    .await
    .expect("native");
    let message: maho_agent::types::AgentMessage =
        serde_json::from_value(result["messages"][1].clone()).expect("assistant");
    let assistant = message.as_assistant().expect("assistant").clone();
    let (mut mode, _directory) = native_mode();
    mode.handle_event(&maho_agent::types::AgentEvent::MessageStart {
        message: message.clone(),
        streaming: None,
    });
    mode.handle_event(&maho_agent::types::AgentEvent::MessageUpdate {
        message: message.clone(),
        assistant_message_event: maho_ai::types::AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "paced-reply".into(),
            partial: assistant,
        },
        response_id: None,
    });
    for frame in 100..200 {
        mode.tick(f64::from(frame) * 100.0);
    }
    assert!(mode.render(80).join("\n").contains("paced-reply"));
    mode.handle_event(&maho_agent::types::AgentEvent::MessageEnd { message });
    assert_eq!(mode.render(80).join("\n").matches("paced-reply").count(), 1);
}

#[tokio::test]
async fn session_command_reports_native_turn_without_starting_another() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("hi", Default::default()).await.expect("turn");
    assert_eq!(
        mode.submit("/session", Default::default())
            .await
            .expect("stats"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    assert!(mode.render(80).join("\n").contains("In-memory"));
    assert!(mode.agent_idle);
}

#[test]
fn consecutive_extension_notifications_replace_status_not_append_it() {
    use maho_ext_api::{ExtensionUi, NotificationType};
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.extension_ui
        .notify("first-status", NotificationType::Info);
    mode.render(80);
    mode.extension_ui
        .notify("second-status", NotificationType::Info);
    let lines = mode.render(80).join("\n");
    assert!(!lines.contains("first-status"));
    assert_eq!(lines.matches("second-status").count(), 1);
}

#[test]
fn widget_refresh_keeps_insertion_order_and_caps_lines() {
    use maho_ext_api::{ExtensionUi, WidgetContent};
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.extension_ui.set_widget(
        "z",
        Some(WidgetContent::Lines(vec!["first-widget".into()])),
        Default::default(),
    );
    mode.extension_ui.set_widget(
        "a",
        Some(WidgetContent::Lines(vec!["second-widget".into()])),
        Default::default(),
    );
    mode.render(80);
    mode.extension_ui.set_widget(
        "z",
        Some(WidgetContent::Lines(
            (0..12).map(|n| format!("updated-widget-{n}")).collect(),
        )),
        Default::default(),
    );
    let lines = mode.render(80).join("\n");
    assert!(
        lines.find("updated-widget-0").expect("first")
            < lines.find("second-widget").expect("second")
    );
    assert!(!lines.contains("updated-widget-11"));
}

#[tokio::test]
async fn cancelled_extension_input_releases_composer() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let signal = maho_tools::definition::AbortSignal::default();
    let answer = ui.input(
        "Cancelled",
        None,
        maho_ext_api::ExtensionUiDialogOptions {
            signal: Some(signal.clone()),
            ..Default::default()
        },
    );
    mode.render(80);
    signal.abort();
    assert_eq!(answer.await, None);
    mode.render(80);
    mode.handle_input_at("new-draft", 0);
    assert_eq!(mode.editor.editor.get_text(), "new-draft");
}

#[test]
fn expansion_updates_completed_tool_cards_not_just_pending_cards() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let text = (0..100)
        .map(|n| format!("line-{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    mode.handle_event(&maho_agent::types::AgentEvent::ToolExecutionEnd {
        parent_tool_call_id: None,
        tool_call_id: "expanded".into(),
        tool_name: "ls".into(),
        result: serde_json::json!({"content":[{"type":"text","text":text}]}),
        is_error: false,
    });
    assert!(!mode.render(80).join("\n").contains("line-99"));
    mode.set_tools_expanded(true);
    assert!(mode.render(80).join("\n").contains("line-99"));
}

#[tokio::test]
async fn bare_thinking_selector_filters_then_cancels_without_provider_turn() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("/thinking", Default::default())
        .await
        .expect("selector");
    mode.render(80);
    mode.handle_input_at("off", 0);
    mode.render(80);
    mode.handle_input_at("\x1b", 1);
    mode.handle_input_at("draft", 2);
    assert_eq!(mode.editor.editor.get_text(), "draft");
    assert_eq!(mode.footer_snapshot().context_tokens, Some(0.0));
}

#[test]
fn working_row_animates_until_exact_agent_end_event() {
    let (mut mode, _directory) = native_mode();
    assert!(mode.working_frame(0.0).is_none());
    mode.handle_event(&maho_agent::types::AgentEvent::AgentStart);
    assert_ne!(mode.working_frame(100.0), mode.working_frame(700.0));
    mode.handle_event(&maho_agent::types::AgentEvent::AgentEnd {
        messages: Vec::new(),
    });
    assert!(mode.working_frame(800.0).is_none());
}

/// senpi 84e71c16d: the working row's presentation (its color shimmer) moves on its own 80 ms
/// cadence while the content (the elapsed text) keeps the session cadence, so a long session
/// still animates between its one-second content updates.
#[test]
fn long_session_working_row_animates_between_its_content_ticks() {
    let (mut mode, _directory) = native_mode_with_session(None, |cwd| {
        let mut manager = maho_core::session_manager::SessionManager::in_memory(cwd, None, None);
        for index in 0..2500 {
            manager.append_custom(
                "animation-fixture",
                Some(serde_json::json!({ "index": index })),
            );
        }
        assert!(
            manager.get_entry_count() >= 2500,
            "the session is a large one"
        );
        manager
    });
    mode.handle_event(&maho_agent::types::AgentEvent::AgentStart);
    let strip = |frame: &str| maho_tui::utils::strip_terminal_sequences(frame);
    let mut same_text_animated = 0;
    let mut content_advanced = 0;
    // The working row started at an unknown point of the mode clock, so walk several 480 ms
    // pairs: at least one stays inside a single content tick and must still repaint.
    for step in 0..10 {
        let first_time = 10_000.0 + f64::from(step) * 480.0;
        let first = mode.working_frame(first_time).expect("working frame");
        let next = mode
            .working_frame(first_time + 480.0)
            .expect("working frame");
        if strip(&first) == strip(&next) {
            if first != next {
                same_text_animated += 1;
            }
        } else {
            content_advanced += 1;
        }
    }
    assert!(
        same_text_animated > 0,
        "the shimmer moves between the one-second content ticks of a large session"
    );
    assert!(
        content_advanced > 0,
        "the elapsed text advances on its own one-second cadence"
    );
}

/// senpi 84e71c16d: a pending exploration group requests frames on its own, so an exploring
/// read keeps its spinner moving without a working row or tool output, and stops when it settles.
#[test]
fn pending_exploration_group_holds_the_frame_cadence_until_it_settles() {
    use maho_agent::types::AgentEvent;
    use maho_interactive::tool_progress::tool_spinner_glyph;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    // The spinner glyph the exploring header shows; the mode's own clock moves it on.
    let exploring_glyph =
        |mode: &mut maho_interactive::interactive_mode::InteractiveMode| -> String {
            let line = mode
                .render(120)
                .into_iter()
                .map(|line| maho_tui::utils::strip_terminal_sequences(&line))
                .find(|line| line.contains("Exploring"))
                .expect("exploring header");
            (0i64..10)
                .map(tool_spinner_glyph)
                .find(|glyph| line.contains(*glyph))
                .expect("spinner glyph")
                .to_string()
        };
    mode.handle_event(&AgentEvent::ToolExecutionStart {
        parent_tool_call_id: None,
        tool_call_id: "exploring".into(),
        tool_name: "read".into(),
        args: serde_json::json!({ "path": "fixture.ts" }),
    });
    let first = exploring_glyph(&mut mode);
    assert!(
        mode.frame_is_animating(),
        "a pending exploration spinner keeps the frame cadence"
    );
    // Further frames move the spinner on the mode clock; drop the call if it never moves.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let moved = loop {
        let glyph = exploring_glyph(&mut mode);
        if glyph != first {
            break glyph;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the pending group spinner never advanced past {first:?}"
        );
        // The spinner follows the mode's wall clock, one frame per 80 ms: yield until it crosses.
        std::thread::yield_now();
    };
    assert_ne!(moved, first, "the tick moved the spinner glyph");
    assert!(
        (0i64..10)
            .map(tool_spinner_glyph)
            .any(|glyph| glyph == moved.as_str()),
        "the advanced frame is a spinner glyph: {moved:?}"
    );
    assert!(
        mode.frame_is_animating(),
        "the pending group still animates one spinner frame later"
    );
    mode.handle_event(&AgentEvent::ToolExecutionEnd {
        parent_tool_call_id: None,
        tool_call_id: "exploring".into(),
        tool_name: "read".into(),
        result: serde_json::json!({ "content": [{ "type": "text", "text": "done" }] }),
        is_error: false,
    });
    mode.render(120);
    assert!(
        !mode.frame_is_animating(),
        "the settled group draws no spinner and asks for no more frames"
    );

    // A pending group that leaves the transcript stops holding the cadence on its own.
    mode.handle_event(&AgentEvent::ToolExecutionStart {
        parent_tool_call_id: None,
        tool_call_id: "exploring-again".into(),
        tool_name: "read".into(),
        args: serde_json::json!({ "path": "fixture.ts" }),
    });
    mode.render(120);
    assert!(
        mode.frame_is_animating(),
        "a second pending group holds the cadence"
    );
    mode.rebuild_history();
    assert!(
        !mode.frame_is_animating(),
        "a rebuilt transcript drops the projected pending group and stops animating"
    );
}

#[test]
fn extension_working_visibility_controls_native_active_row() {
    use maho_ext_api::ExtensionUi;
    let (mut mode, _directory) = native_mode();
    mode.handle_event(&maho_agent::types::AgentEvent::AgentStart);
    mode.extension_ui.set_working_visible(false).expect("hide");
    mode.drain_events();
    assert!(mode.working_frame(100.0).is_none());
    mode.extension_ui.set_working_visible(true).expect("show");
    mode.drain_events();
    assert!(mode.working_frame(100.0).is_some());
}

#[tokio::test]
async fn extension_editor_returns_prefill_through_real_multiline_component() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let result = ui.editor("Edit", Some("prefill"));
    mode.render(80);
    mode.handle_input_at("\r", 0);
    assert_eq!(result.await.expect("editor"), Some("prefill".into()));
}

#[tokio::test]
async fn extension_editor_ctrl_g_requests_a_terminal_hand_off() {
    use maho_ext_api::ExtensionUi;
    use maho_interactive::interactive_mode::TerminalRequest;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let _result = ui.editor("Edit", Some("prefill"));
    mode.render(80);
    mode.handle_input_at("\x07", 0);
    assert_eq!(
        mode.take_terminal_request(),
        Some(TerminalRequest::ExternalEditor)
    );
}

#[tokio::test]
async fn editor_with_aborted_signal_settles_with_none() {
    use maho_ext_api::{ExtensionUi, ExtensionUiDialogOptions};
    let (mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let signal = maho_ext_api::AbortSignal::default();
    signal.abort();
    let result = ui
        .editor_with_opts(
            "Edit",
            Some("prefill"),
            ExtensionUiDialogOptions {
                signal: Some(signal),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(result.expect("editor"), None);
}

#[tokio::test]
async fn editor_with_timeout_settles_with_none() {
    use maho_ext_api::{ExtensionUi, ExtensionUiDialogOptions};
    let (mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let result = ui
        .editor_with_opts(
            "Edit",
            Some("prefill"),
            ExtensionUiDialogOptions {
                timeout_ms: Some(1),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(result.expect("editor"), None);
}

#[test]
fn extension_terminal_input_transforms_consumes_and_unsubscribes() {
    use maho_ext_api::{ExtensionUi, TerminalInputResult};
    let (mut mode, _directory) = native_mode();
    let unsubscribe = mode
        .extension_ui
        .on_terminal_input(std::sync::Arc::new(|data| {
            Some(TerminalInputResult {
                consume: Some(data == "blocked"),
                data: Some("replacement".into()),
            })
        }))
        .expect("listener");
    mode.handle_input_at("blocked", 0);
    assert!(mode.editor.editor.get_text().is_empty());
    mode.handle_input_at("original", 1);
    assert_eq!(mode.editor.editor.get_text(), "replacement");
    unsubscribe();
    mode.editor.editor.set_text("");
    mode.handle_input_at("original", 2);
    assert_eq!(mode.editor.editor.get_text(), "original");
}

#[tokio::test]
async fn unintegrated_builtin_does_not_silently_become_provider_input() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    assert_eq!(
        mode.submit("/compact", Default::default())
            .await
            .expect("compact is handled with the pinned warning"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Nothing to compact (no messages yet)")
    );
    assert_eq!(
        mode.footer_snapshot().context_tokens,
        Some(0.0),
        "no command became a provider turn"
    );
}

#[tokio::test]
async fn html_export_writes_the_document_without_a_shared_host() {
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode_with_session(None, |cwd| {
        let session_dir = std::path::Path::new(cwd).join("sessions");
        std::fs::create_dir_all(&session_dir).expect("session dir");
        maho_core::session_manager::SessionManager::create(
            cwd,
            Some(&session_dir.to_string_lossy()),
            None,
        )
    });
    mode.submit("hi", Default::default()).await.expect("prompt");
    let path = directory.path().join("session.html");
    assert_eq!(
        mode.submit(&format!("/export {}", path.display()), Default::default())
            .await
            .expect("html export"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    assert!(
        std::fs::read_to_string(&path)
            .expect("html document")
            .contains("id=\"session-data\"")
    );
    assert!(mode.render(80).join("\n").contains("Session exported to:"));
}

#[test]
fn extension_expansion_and_keyboard_expansion_share_state() {
    use maho_ext_api::ExtensionUi;
    let (mut mode, _directory) = native_mode();
    mode.extension_ui.set_tools_expanded(true).expect("expand");
    mode.drain_events();
    assert!(mode.tools_expanded);
    mode.handle_input_at("\x0f", 0);
    assert!(!mode.extension_ui.get_tools_expanded().expect("read"));
}

#[test]
fn question_answer_history_uses_existing_collapsed_answer_chip() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let message: maho_agent::types::AgentMessage = serde_json::from_value(serde_json::json!({"role":"user","content":[{"type":"text","text":"[Answer to question request-1]\nThe user did not answer"}],"timestamp":1})).expect("message");
    mode.add_history_message(&message);
    let lines = mode.render(80).join("\n");
    assert!(lines.contains("request-1"));
    assert!(lines.contains("(no answer)"));
    assert!(!lines.contains("[Answer to question"));
}

#[tokio::test]
async fn armin_says_hi_command_renders_the_easter_egg_instead_of_prompting() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    assert_eq!(
        mode.submit("/arminsayshi", Default::default())
            .await
            .expect("handled"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    assert!(mode.render(80).join("\n").contains("ARMIN SAYS HI"));
    assert_eq!(
        mode.footer_snapshot().context_tokens,
        Some(0.0),
        "the command never became a provider turn"
    );
}

#[tokio::test]
async fn selecting_opencode_kimi_k2_5_shows_the_daxnuts_card() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode_with_provider(None, "opencode", "kimi-k2.5", false);
    mode.submit(
        &maho_interactive::interactive_mode::internal_command("/model-select opencode/kimi-k2.5"),
        Default::default(),
    )
    .await
    .expect("select");
    mode.tick(1_000_000.0);
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Free Kimi K2.5 via OpenCode Zen")
    );
}

#[tokio::test]
async fn demented_delves_command_renders_the_earendil_announcement() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    assert_eq!(
        mode.submit("/dementedelves", Default::default())
            .await
            .expect("handled"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    assert!(
        mode.render(80)
            .join("\n")
            .contains("pi has joined Earendil")
    );
    assert_eq!(
        mode.footer_snapshot().context_tokens,
        Some(0.0),
        "the command never became a provider turn"
    );
}

#[test]
fn startup_model_warnings_flag_a_risky_main_model() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode_with_provider(None, "qwen-cloud", "qwen-1", false);
    mode.show_startup_model_warnings();
    assert!(mode.render(80).join("\n").contains("Risky model warning"));
    let (mut safe, _safe_directory) = native_mode();
    safe.show_startup_model_warnings();
    assert!(!safe.render(80).join("\n").contains("Risky model warning"));
}

fn continuity_assistant(kind: &str) -> maho_agent::types::AgentMessage {
    serde_json::from_value(serde_json::json!({"role":"assistant", "content":[{"type":"text","text":"reply"}], "api":"faux", "provider":"faux", "model":"faux-1", "usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},"stopReason":"stop","timestamp":0,
        "diagnostics":[{"type":"claude_sdk_oauth_session_continuity","timestamp":0,"details":{"kind":kind}}]})).expect("message")
}

#[test]
fn continuity_notice_renders_after_a_live_assistant_message_end() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let message = continuity_assistant("flatten");
    mode.handle_event(&maho_agent::types::AgentEvent::MessageStart {
        message: message.clone(),
        streaming: None,
    });
    mode.handle_event(&maho_agent::types::AgentEvent::MessageEnd { message });
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Session continuity lost - resent the full conversation")
    );
}

#[test]
fn continuity_notice_is_rederived_on_history_replay_and_rebuild_resets_suppression() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.add_history_message(&continuity_assistant("disabled"));
    mode.add_history_message(&continuity_assistant("disabled"));
    assert_eq!(
        mode.render(80)
            .join("\n")
            .matches("Session continuity disabled")
            .count(),
        1,
        "the disabled notice renders once per transcript"
    );
    mode.rebuild_history();
    mode.add_history_message(&continuity_assistant("disabled"));
    assert_eq!(
        mode.render(80)
            .join("\n")
            .matches("Session continuity disabled")
            .count(),
        1,
        "rebuild resets the tracker so the notice reappears"
    );
}

#[tokio::test]
async fn new_command_replaces_native_session_and_clears_transcript() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("old-message", Default::default())
        .await
        .expect("turn");
    mode.submit("/new", Default::default()).await.expect("new");
    assert!(!mode.render(80).join("\n").contains("old-message"));
    assert_eq!(mode.footer_snapshot().context_tokens, Some(0.0));
}

#[tokio::test]
async fn new_command_drops_the_previous_sessions_prompt_history() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.rebuild_history();
    mode.editor.editor.add_to_history("old-session prompt");
    mode.submit("/new", Default::default()).await.expect("new");
    mode.handle_input("\x1b[A");
    assert_eq!(
        mode.editor.editor.get_text(),
        "",
        "Up recalls nothing from the replaced session"
    );
    mode.editor.editor.add_to_history("new-session prompt");
    mode.rebuild_history();
    mode.handle_input("\x1b[A");
    assert_eq!(
        mode.editor.editor.get_text(),
        "new-session prompt",
        "a same-session rebuild keeps history"
    );
}

#[tokio::test]
async fn new_command_confirms_with_the_accent_started_line() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("/new", Default::default()).await.expect("new");
    assert!(mode.render(80).join("\n").contains("✓ New session started"));
}

#[tokio::test]
async fn copy_without_agent_messages_renders_an_error_line() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    assert_eq!(
        mode.submit("/copy", Default::default())
            .await
            .expect("handled"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Error: No agent messages to copy yet.")
    );
}

#[tokio::test]
async fn session_info_does_not_replace_the_previous_status_line() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.set_tools_expanded(true);
    mode.submit("/session", Default::default())
        .await
        .expect("session info");
    let rendered = mode.render(80).join("\n");
    assert!(
        rendered.contains("Tool output: expanded"),
        "the previous status survives: {rendered}"
    );
    assert!(rendered.contains("Session Info"));
}

#[tokio::test]
async fn reload_reports_the_upstream_resource_message() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    assert_eq!(
        mode.submit("/reload", Default::default())
            .await
            .expect("reload"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    // senpi `Text(msg, 1, 0)` pads one column per side, so the 80-column message only fits unwrapped at >= 82.
    assert!(
        mode.render(120).join("\n").contains(
            "Reloading keybindings, extensions, skills, prompts, themes, and context files..."
        ),
        "the reload box replaces the editor first"
    );
    assert_eq!(
        mode.submit_editor().await.expect("queued reload"),
        Some(maho_core::agent_session::PromptDisposition::Handled)
    );
    let rendered = mode.render(80).join("\n");
    assert!(
        !rendered.contains("Reloading keybindings"),
        "the reload box is dismissed"
    );
    assert!(
        rendered.contains(
            "Reloaded keybindings, extensions, skills, prompts, themes, and context files"
        )
    );
}

// senpi#9882: keys typed while the reload box stood in for the composer were dropped.
#[tokio::test]
async fn the_composer_gets_what_was_typed_while_a_reload_ran() {
    let (mut mode, _directory) = native_mode();
    mode.submit("/reload", Default::default())
        .await
        .expect("reload");
    for key in ["h", "i"] {
        mode.handle_runtime_input(key, 0).await.expect("held key");
    }
    mode.deliver_reload_input().await.expect("still reloading");
    assert_eq!(mode.editor.editor.get_text(), "");
    mode.submit_editor().await.expect("queued reload");

    mode.deliver_reload_input().await.expect("delivered");
    assert_eq!(mode.editor.editor.get_text(), "hi");
    mode.deliver_reload_input().await.expect("nothing left");
    assert_eq!(mode.editor.editor.get_text(), "hi");
}

#[tokio::test]
async fn a_dialog_open_after_a_reload_does_not_get_the_keys_typed_during_it() {
    let (mut mode, _directory) = native_mode();
    mode.submit("/reload", Default::default())
        .await
        .expect("reload");
    mode.handle_runtime_input("y", 0).await.expect("held key");
    mode.submit_editor().await.expect("queued reload");
    let (reply, mut answer) = tokio::sync::oneshot::channel();
    mode.handle_ui_request(
        maho_interactive::interactive_extension_ui::UiRequest::Input {
            title: "Trust?".into(),
            timeout_ms: None,
            reply,
            private: Default::default(),
            secret: false,
        },
    );
    mode.deliver_reload_input().await.expect("held back");
    assert_eq!(mode.editor.editor.get_text(), "");

    for key in ["n", "\r"] {
        mode.handle_runtime_input(key, 1).await.expect("answer");
    }
    assert_eq!(
        answer.try_recv().expect("the dialog answered").as_deref(),
        Some("n"),
        "the held key is not part of the answer"
    );
    mode.deliver_reload_input().await.expect("delivered");
    assert_eq!(mode.editor.editor.get_text(), "y");
}

#[tokio::test]
async fn the_composer_gets_what_was_typed_before_a_reload_was_refused() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:refuse-reload>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::SessionBeforeReload,
        vec![std::sync::Arc::new(|_, _| {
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
            session.extension_context(mode.extension_ui.clone()),
        ))
        .await;
    mode.enqueue_submission("/reload", None);
    assert!(poll_dispatch(&mut mode).is_ready());
    mode.handle_runtime_input("k", 0).await.expect("held key");
    assert_eq!(mode.editor.editor.get_text(), "");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        std::future::poll_fn(|context| {
            mode.poll_after_paint(context.waker());
            if mode.has_parked_action_for_test() {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(())
            }
        }),
    )
    .await
    .expect("the veto settles");

    mode.deliver_reload_input().await.expect("delivered");
    assert_eq!(mode.editor.editor.get_text(), "k");
}

struct RestoreKeybindings(maho_tui::keybindings::KeybindingsManager);
impl Drop for RestoreKeybindings {
    fn drop(&mut self) {
        maho_tui::keybindings::set_keybindings(self.0.clone());
    }
}

#[tokio::test]
async fn reload_installs_the_keybindings_file_read_off_the_ui_thread() {
    let (mut mode, directory) = native_mode();
    let _restore = RestoreKeybindings((*maho_tui::keybindings::get_keybindings()).clone());
    std::fs::write(
        directory.path().join("keybindings.json"),
        r#"{"app.interrupt":"ctrl+j"}"#,
    )
    .expect("write keybindings");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        mode.submit("/reload", Default::default())
            .await
            .expect("reload");
        mode.submit_editor().await.expect("queued reload");
    })
    .await
    .expect("reload deadline");
    assert_eq!(
        maho_tui::keybindings::get_keybindings().get_keys("app.interrupt"),
        vec!["ctrl+j".to_owned()]
    );
}

#[tokio::test]
async fn reload_status_survives_the_live_loop_theme_detection_settling() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("/reload", Default::default())
        .await
        .expect("reload");
    mode.submit_editor().await.expect("queued reload");
    // The live loop polls the terminal theme every frame; `/reload` re-requested detection, so the
    // next poll queries OSC 11 and the reply settles it on the already-active dark theme.
    let theme = maho_interactive::theme::Theme::builtin(
        "dark",
        maho_interactive::theme::ColorMode::Truecolor,
    )
    .expect("theme");
    let mut ui = maho_interactive::tui_renderer::create_interactive_tui(
        maho_interactive::tui_renderer::InteractiveTuiOptions {
            tui_mode: maho_interactive::tui_renderer::TuiMode::Regular,
            show_hardware_cursor: false,
            bottom_shortcut: String::new(),
        },
        theme,
    );
    let mut terminal = ScreenTerminal {
        writes: String::new(),
        screen: maho_test_support::vterm::VirtualTerminal::new(120, 36),
        input: None,
        stopped: false,
    };
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    assert!(
        terminal.writes.contains("\x1b]11;?"),
        "the reload re-queries the terminal background"
    );
    ui.base_mut()
        .handle_terminal_input("\x1b]11;rgb:0000/0000/0000\x07", false);
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    mode.drain_events();
    let rendered = mode.render(120).join("\n");
    assert!(
        !rendered.contains("Reloading keybindings"),
        "the reload box is dismissed"
    );
    assert!(
        rendered.contains(
            "Reloaded keybindings, extensions, skills, prompts, themes, and context files"
        ),
        "senpi keeps the reload status visible: {rendered}"
    );
}

#[tokio::test]
async fn empty_compact_shows_the_pinned_no_messages_warning() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    assert_eq!(
        mode.submit("/compact", Default::default())
            .await
            .expect("handled"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Nothing to compact (no messages yet)"),
        "the pinned interactive warning replaces the core error"
    );
    assert_eq!(mode.footer_snapshot().context_tokens, Some(0.0));
}

#[tokio::test]
async fn compaction_and_retry_events_mount_status_indicators() {
    use maho_ext_api::{AgentSessionEvent, CompactionReason};
    use maho_tui::{tui::Component, utils::strip_terminal_sequences};
    let (mut mode, _directory) = native_mode();
    mode.handle_event(&maho_agent::types::AgentEvent::AgentStart);
    assert!(
        strip_terminal_sequences(&mode.render(120).join("\n")).contains("Working ("),
        "working status renders in the editor border before compaction"
    );
    mode.handle_session_event(&AgentSessionEvent::CompactionStart {
        reason: CompactionReason::Threshold,
        request_id: None,
    });
    let compacting_frame = strip_terminal_sequences(&mode.render(120).join("\n"));
    assert!(
        compacting_frame.contains("Auto-compacting... ("),
        "compaction shows the reasoned loader with its interrupt hint"
    );
    assert!(
        !compacting_frame.contains("Working ("),
        "compaction suppresses the embedded working indicator so both never render together: {compacting_frame}"
    );
    assert!(
        mode.working_frame(100.0).is_none(),
        "working_frame is suppressed while compaction owns the status indicator"
    );
    mode.handle_session_event(&AgentSessionEvent::CompactionEnd {
        reason: CompactionReason::Threshold,
        result: None,
        aborted: false,
        will_retry: false,
        request_id: None,
        accepted: Some(true),
        rejection_cause: None,
        error_message: None,
    });
    let resumed_frame = strip_terminal_sequences(&mode.render(120).join("\n"));
    assert!(
        !resumed_frame.contains("Auto-compacting"),
        "compaction end clears the indicator"
    );
    assert!(
        resumed_frame.contains("Working ("),
        "working status returns to the editor border when the turn is still active"
    );
    mode.handle_session_event(&AgentSessionEvent::AutoRetryStart {
        attempt: 1,
        max_attempts: 3,
        delay_ms: 2000,
        error_message: "boom".into(),
    });
    let retry_frame = strip_terminal_sequences(&mode.render(120).join("\n"));
    assert!(
        retry_frame.contains("Retrying (1/3) in 2s..."),
        "auto-retry shows the countdown indicator in the editor border"
    );
    assert!(
        !retry_frame.contains("Working ("),
        "auto-retry replaces the working indicator in the editor border"
    );
    mode.handle_session_event(&AgentSessionEvent::AutoRetryEnd {
        success: true,
        attempt: 1,
        final_error: None,
    });
    assert!(
        !strip_terminal_sequences(&mode.render(120).join("\n")).contains("Retrying (1/3)"),
        "auto-retry end clears the indicator"
    );
}

/// senpi#8804: a deadline-stopped run can take two abort graces to settle; it stops reading as working at the stop,
/// and the next run shows its own working status again.
#[tokio::test]
async fn a_deadline_stop_replaces_the_working_status_until_the_next_run() {
    use maho_ext_api::AgentSessionEvent;
    use maho_tui::{tui::Component, utils::strip_terminal_sequences};
    let (mut mode, _directory) = native_mode();
    mode.handle_event(&maho_agent::types::AgentEvent::AgentStart);
    assert!(strip_terminal_sequences(&mode.render(160).join("\n")).contains("Working ("));
    mode.handle_session_event(&AgentSessionEvent::TurnDeadlineStop {
        kind: "inactivity".into(),
        limit_ms: 3_600_000,
        elapsed_ms: 3_600_000,
    });
    let stopped = strip_terminal_sequences(&mode.render(160).join("\n"));
    assert!(!stopped.contains("Working ("), "{stopped}");
    assert!(
        stopped.contains("Stopped: no tool progress for 60 min"),
        "{stopped}"
    );
    mode.handle_event(&maho_agent::types::AgentEvent::AgentStart);
    assert!(strip_terminal_sequences(&mode.render(160).join("\n")).contains("Working ("));
}

/// senpi#10036: a working tip yields its rows when it would take the last two reply rows above the
/// default dock in a regular pane, and returns when the pane is tall enough again. A fullscreen
/// renderer keeps the tip even in a short pane.
#[tokio::test]
async fn a_working_tip_yields_the_last_reply_rows_in_a_short_pane() {
    use maho_interactive::tui_renderer::{InteractiveTuiOptions, TuiMode, create_interactive_tui};
    use maho_tui::{tui::Component, utils::strip_terminal_sequences};
    let (mut mode, _directory) = native_mode();
    let theme = maho_interactive::theme::Theme::builtin(
        "dark",
        maho_interactive::theme::ColorMode::Truecolor,
    )
    .expect("theme");
    let mount = |mode: &mut maho_interactive::interactive_mode::InteractiveMode,
                 tui_mode: TuiMode|
     -> std::rc::Rc<
        std::cell::RefCell<maho_interactive::tui_renderer::InteractiveTui>,
    > {
        let renderer = std::rc::Rc::new(std::cell::RefCell::new(create_interactive_tui(
            InteractiveTuiOptions {
                tui_mode,
                show_hardware_cursor: false,
                bottom_shortcut: String::new(),
            },
            theme.clone(),
        )));
        mode.set_mounted_renderer(renderer.clone());
        renderer
    };
    mode.handle_event(&maho_agent::types::AgentEvent::AgentStart);
    // The mode keeps only a weak handle, so the test holds the renderer for as long as it is mounted.
    let _regular = mount(&mut mode, TuiMode::Regular);
    mode.set_terminal_dimensions(120, 40);
    let tall = strip_terminal_sequences(&mode.render(120).join("\n"));
    assert!(
        tall.contains("Tip: "),
        "a tall pane shows the working tip: {tall}"
    );

    mode.set_terminal_dimensions(120, 8);
    let short = strip_terminal_sequences(&mode.render(120).join("\n"));
    assert!(
        !short.contains("Tip: "),
        "the short pane yields the tip: {short}"
    );
    assert!(
        short.contains("Working ("),
        "the spinner stays in the editor border: {short}"
    );

    mode.set_terminal_dimensions(120, 40);
    let tall_again = strip_terminal_sequences(&mode.render(120).join("\n"));
    assert!(
        tall_again.contains("Tip: "),
        "the tip returns when the pane grows: {tall_again}"
    );

    // The renderer borrows itself for the frame it renders, so the mode falls back to the cached
    // mode while it is borrowed: a short regular pane still yields the tip.
    mode.set_terminal_dimensions(120, 8);
    {
        let _borrowed = _regular.borrow_mut();
        let borrowed_short = strip_terminal_sequences(&mode.render(120).join("\n"));
        assert!(
            !borrowed_short.contains("Tip: "),
            "a borrowed regular renderer yields the tip from the cached mode: {borrowed_short}"
        );
        assert!(
            borrowed_short.contains("Working ("),
            "the spinner stays in the editor border while the renderer is borrowed: {borrowed_short}"
        );
    }

    // Switching the mounted renderer to fullscreen refreshes the cached mode, so a borrowed
    // fullscreen renderer keeps the working tip in a short pane.
    let _fullscreen = mount(&mut mode, TuiMode::Fullscreen);
    mode.set_terminal_dimensions(120, 8);
    {
        let _borrowed = _fullscreen.borrow_mut();
        let fullscreen_short = strip_terminal_sequences(&mode.render(120).join("\n"));
        assert!(
            fullscreen_short.contains("Tip: "),
            "a fullscreen renderer keeps the working tip in a short pane: {fullscreen_short}"
        );
    }

    // Switching back to regular refreshes the cache in the other direction too.
    let _regular_again = mount(&mut mode, TuiMode::Regular);
    mode.set_terminal_dimensions(120, 8);
    {
        let _borrowed = _regular_again.borrow_mut();
        let regular_again_short = strip_terminal_sequences(&mode.render(120).join("\n"));
        assert!(
            !regular_again_short.contains("Tip: "),
            "a borrowed regular renderer yields the tip again after the mode switch: {regular_again_short}"
        );
    }
}

fn oauth_refresh_failure_message(with_diagnostic: bool) -> maho_agent::types::AgentMessage {
    use maho_ai::providers::faux::{FauxAssistantMessageOptions, faux_assistant_message};
    use maho_ai::types::{AssistantMessageDiagnostic, ContentBlock, Message, StopReason};
    let mut message = faux_assistant_message(
        Vec::<ContentBlock>::new(),
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some("OAuth refresh failed for fixture".into()),
            timestamp: Some(0),
            ..Default::default()
        },
    );
    if with_diagnostic {
        message.diagnostics = Some(vec![AssistantMessageDiagnostic {
            kind: maho_ai::utils::retry::OAUTH_REFRESH_UNAVAILABLE_DIAGNOSTIC.into(),
            timestamp: 0,
            error: None,
            details: None,
        }]);
    }
    maho_agent::types::AgentMessage::Llm(Message::Assistant(std::sync::Arc::new(message)))
}

/// senpi#2897: a transient OAuth refresh failure belongs to the quiet retry episode.
#[tokio::test]
async fn retried_oauth_wording_stays_quiet_until_the_episode_succeeds() {
    use maho_agent::types::AgentEvent;
    use maho_ext_api::AgentSessionEvent;
    use maho_tui::{tui::Component, utils::strip_terminal_sequences};
    let (mut mode, _directory) = native_mode();
    let message = oauth_refresh_failure_message(true);
    mode.handle_event(&AgentEvent::MessageStart {
        message: message.clone(),
        streaming: None,
    });
    mode.handle_event(&AgentEvent::MessageEnd { message });
    let end_frame = strip_terminal_sequences(&mode.render(200).join("\n"));
    assert!(
        !end_frame.contains("OAuth refresh failed for fixture"),
        "{end_frame}"
    );
    mode.handle_session_event(&AgentSessionEvent::AutoRetryStart {
        attempt: 1,
        max_attempts: 3,
        delay_ms: 2000,
        error_message: "OAuth refresh failed for fixture".into(),
    });
    let retry_frame = strip_terminal_sequences(&mode.render(200).join("\n"));
    assert!(
        !retry_frame.contains("OAuth refresh failed"),
        "the collapsed notice keeps the raw failure out of the transcript: {retry_frame}"
    );
    assert!(
        retry_frame.contains("Retrying (1/3)"),
        "the retry status indicator is mounted: {retry_frame}"
    );
    mode.set_tools_expanded(true);
    let expanded_frame = strip_terminal_sequences(&mode.render(200).join("\n"));
    assert_eq!(
        expanded_frame
            .matches("OAuth refresh failed for fixture")
            .count(),
        1,
        "{expanded_frame}"
    );
    mode.set_tools_expanded(false);
    mode.handle_session_event(&AgentSessionEvent::AutoRetryEnd {
        success: true,
        attempt: 1,
        final_error: None,
    });
    let recovered_frame = strip_terminal_sequences(&mode.render(200).join("\n"));
    assert!(
        !recovered_frame.contains("Retrying (1/3)"),
        "a successful retry clears the indicator: {recovered_frame}"
    );
    assert!(
        !recovered_frame.contains("could not complete the request"),
        "a successful retry appends no final failure: {recovered_frame}"
    );
}

#[tokio::test]
async fn unmarked_oauth_failure_remains_visible_in_the_assistant_message() {
    use maho_agent::types::AgentEvent;
    use maho_tui::{tui::Component, utils::strip_terminal_sequences};
    let (mut mode, _directory) = native_mode();
    let message = oauth_refresh_failure_message(false);
    mode.handle_event(&AgentEvent::MessageStart {
        message: message.clone(),
        streaming: None,
    });
    mode.handle_event(&AgentEvent::MessageEnd { message });
    let frame = strip_terminal_sequences(&mode.render(200).join("\n"));
    assert!(
        frame.contains("OAuth refresh failed for fixture"),
        "{frame}"
    );
}

#[tokio::test]
async fn replayed_oauth_refresh_failure_keeps_details_expandable() {
    use maho_tui::{tui::Component, utils::strip_terminal_sequences};
    let (mut mode, _directory) = native_mode();
    mode.add_history_message(&oauth_refresh_failure_message(true));
    let collapsed = strip_terminal_sequences(&mode.render(200).join("\n"));
    assert!(
        !collapsed.contains("OAuth refresh failed for fixture"),
        "{collapsed}"
    );
    mode.set_tools_expanded(true);
    let expanded = strip_terminal_sequences(&mode.render(200).join("\n"));
    assert_eq!(
        expanded.matches("OAuth refresh failed for fixture").count(),
        1,
        "{expanded}"
    );
}

/// A replayed user message starts a new turn, so the next turn's outcome leaves the earlier failure's
/// notice in place.
#[tokio::test]
async fn replayed_turns_keep_their_own_provider_failure_notice() {
    use maho_ai::providers::faux::{FauxAssistantMessageOptions, faux_assistant_message};
    use maho_ai::types::Message;
    use maho_tui::{tui::Component, utils::strip_terminal_sequences};
    let (mut mode, _directory) = native_mode();
    let user: maho_agent::types::AgentMessage = serde_json::from_value(
        serde_json::json!({"role": "user", "content": "next", "timestamp": 1}),
    )
    .expect("message");
    let answer = maho_agent::types::AgentMessage::Llm(Message::Assistant(std::sync::Arc::new(
        faux_assistant_message(
            "answered",
            FauxAssistantMessageOptions {
                timestamp: Some(2),
                ..Default::default()
            },
        ),
    )));
    let mut notices = |message: &maho_agent::types::AgentMessage| {
        mode.add_history_message(message);
        strip_terminal_sequences(&mode.render(200).join("\n"))
            .matches("could not complete the request")
            .count()
    };
    let failure = oauth_refresh_failure_message(true);
    assert_eq!(notices(&failure), 1);
    assert_eq!(notices(&user), 1);
    assert_eq!(notices(&answer), 1);
    assert_eq!(notices(&user), 1);
    assert_eq!(notices(&failure), 2);
}

/// senpi#2897: a retry episode whose wording no classifier calls transient closes with the one
/// quiet final notice.
#[tokio::test]
async fn retried_failure_closes_with_one_quiet_notice_whatever_its_wording() {
    use maho_ext_api::AgentSessionEvent;
    use maho_tui::{tui::Component, utils::strip_terminal_sequences};
    let (mut mode, _directory) = native_mode();
    mode.handle_session_event(&AgentSessionEvent::AutoRetryStart {
        attempt: 1,
        max_attempts: 2,
        delay_ms: 2000,
        error_message: "OAuth refresh failed for fixture".into(),
    });
    mode.handle_session_event(&AgentSessionEvent::AutoRetryEnd {
        success: false,
        attempt: 2,
        final_error: Some("OAuth refresh failed for fixture".into()),
    });
    let frame = strip_terminal_sequences(&mode.render(200).join("\n"));
    assert!(
        frame.contains("The model provider could not complete the request after 2 retries"),
        "the episode closes with the quiet final notice: {frame}"
    );
    assert!(
        !frame.contains("Retry failed after"),
        "no verbose retry error is appended: {frame}"
    );
}

/// A hard failure that ends a retry no episode recorded keeps the verbose error.
#[tokio::test]
async fn hard_retry_failure_without_an_episode_stays_verbose() {
    use maho_ext_api::AgentSessionEvent;
    use maho_tui::{tui::Component, utils::strip_terminal_sequences};
    let (mut mode, _directory) = native_mode();
    mode.handle_session_event(&AgentSessionEvent::AutoRetryEnd {
        success: false,
        attempt: 1,
        final_error: Some("invalid api key".into()),
    });
    let frame = strip_terminal_sequences(&mode.render(200).join("\n"));
    assert!(
        frame.contains("Retry failed after 1 attempts: invalid api key"),
        "a non-retryable failure outside an episode is shown verbatim: {frame}"
    );
    assert!(
        !frame.contains("could not complete the request"),
        "no quiet provider notice is invented: {frame}"
    );
}

/// senpi `providerErrors?.newTurn()` on a user `message_start`: the next turn's retry episode gets
/// its own notice instead of hiding the previous turn's final summary.
#[tokio::test]
async fn a_new_user_turn_starts_a_fresh_provider_notice() {
    use maho_ext_api::AgentSessionEvent;
    use maho_tui::{tui::Component, utils::strip_terminal_sequences};
    let (mut mode, _directory) = native_mode();
    mode.handle_session_event(&AgentSessionEvent::AutoRetryStart {
        attempt: 1,
        max_attempts: 2,
        delay_ms: 2000,
        error_message: "OAuth refresh failed for fixture".into(),
    });
    mode.handle_session_event(&AgentSessionEvent::AutoRetryEnd {
        success: false,
        attempt: 2,
        final_error: Some("OAuth refresh failed for fixture".into()),
    });
    let message = serde_json::from_value(
        serde_json::json!({"role":"user","content":"next-turn","timestamp":0}),
    )
    .expect("user message");
    mode.handle_event(&maho_agent::types::AgentEvent::MessageStart {
        message,
        streaming: None,
    });
    mode.handle_session_event(&AgentSessionEvent::AutoRetryStart {
        attempt: 1,
        max_attempts: 2,
        delay_ms: 2000,
        error_message: "second failure".into(),
    });
    let frame = strip_terminal_sequences(&mode.render(200).join("\n"));
    assert!(
        frame.contains("The model provider could not complete the request after 2 retries"),
        "the previous turn's final summary survives the next turn's retry: {frame}"
    );
}

/// senpi#4295 (a37de3fcb3): `session_recovered` is shown as `showWarning(sanitizeTerminalLabel(notice))`.
#[tokio::test]
async fn session_recovered_shows_the_sanitized_notice_as_a_warning() {
    use maho_ext_api::AgentSessionEvent;
    use maho_tui::{tui::Component, utils::strip_terminal_sequences};
    let (mut mode, _directory) = native_mode();
    mode.handle_session_event(&AgentSessionEvent::SessionRecovered {
        cause: "disk_full".into(),
        backup_path: "/tmp/session.jsonl.torn".into(),
        dropped_bytes: 42,
        notice: "The last message wasn't saved\u{1b}[31m completely\n(disk full).".into(),
    });
    let frame = strip_terminal_sequences(&mode.render(200).join("\n"));
    assert!(
        frame.contains("Warning: The last message wasn't saved completely (disk full)."),
        "the notice is a sanitized one-line warning: {frame}"
    );
}

#[tokio::test]
async fn idle_mode_skips_frame_rebuilds_until_a_state_change() {
    use maho_ext_api::AgentSessionEvent;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    // The host loop renders every frame that asks for a rebuild; transcript warm-up advances on paint.
    let frame = |mode: &mut maho_interactive::interactive_mode::InteractiveMode, now_ms: f64| {
        let rebuild = mode.take_frame_rebuild(now_ms);
        if rebuild {
            mode.render(120);
        }
        rebuild
    };
    assert!(frame(&mut mode, 0.0), "the first frame is rebuilt");
    assert!(
        !frame(&mut mode, 16.0),
        "an idle mode with no change asks for no rebuild"
    );
    mode.handle_session_event(&AgentSessionEvent::AutoRetryStart {
        attempt: 1,
        max_attempts: 3,
        delay_ms: 2000,
        error_message: "boom".into(),
    });
    assert!(frame(&mut mode, 32.0), "a session event asks for a rebuild");
    assert!(
        frame(&mut mode, 48.0),
        "the running retry countdown keeps animating"
    );
    mode.handle_session_event(&AgentSessionEvent::AutoRetryEnd {
        success: true,
        attempt: 1,
        final_error: None,
    });
    assert!(
        frame(&mut mode, 64.0),
        "the end event repaints the cleared indicator"
    );
    assert!(
        !frame(&mut mode, 80.0),
        "idle again once the indicator is gone"
    );
}

/// A mounted dialog used to keep the frame cadence for as long as it stayed mounted, so a static
/// selector rebuilt and repainted the whole screen every frame. Only a dialog with work in flight
/// (`Component::is_animating`) may hold the cadence now.
#[tokio::test]
async fn static_selectors_do_not_hold_the_frame_cadence() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let frame = |mode: &mut maho_interactive::interactive_mode::InteractiveMode, now_ms: f64| {
        let rebuild = mode.take_frame_rebuild(now_ms);
        if rebuild {
            mode.render(120);
        }
        rebuild
    };
    // `/model` paints a static list: the mount repaints once, then the host idles.
    mode.submit("/model", Default::default())
        .await
        .expect("selector");
    assert!(frame(&mut mode, 0.0), "the mounted selector paints once");
    assert!(
        !frame(&mut mode, 16.0),
        "a static selector asks for no further rebuilds"
    );
    mode.handle_input_at("\x1b", 0);

    // `/resume` starts its session-list load on a worker thread: the cadence holds until that
    // result is drained on a frame, then idles.
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    maho_interactive::components::session_selector::arm_session_load_finished(finished_tx);
    mode.submit("/resume", Default::default())
        .await
        .expect("resume");
    assert!(
        mode.frame_is_animating(),
        "an in-flight session load holds the cadence"
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::task::spawn_blocking(move || finished_rx.recv()),
    )
    .await
    .expect("bounded session load")
    .expect("join the session load")
    .expect("the session load finished");
    assert!(
        mode.frame_is_animating(),
        "the queued load result still holds the cadence until a frame drains it"
    );
    assert!(
        frame(&mut mode, 48.0),
        "the queued load result is painted on the next frame"
    );
    let mut settled = false;
    for step in 0..64 {
        if !frame(&mut mode, 64.0 + f64::from(step)) {
            settled = true;
            break;
        }
    }
    assert!(settled, "idle once the session list has landed");
    mode.handle_input_at("\x1b", 0);

    // `/scoped-models` animates only while its catalog refresh is pending; the applied outcome
    // clears the receiver and the settled selector is static again.
    let (refreshed_tx, refreshed_rx) = std::sync::mpsc::channel();
    maho_interactive::interactive_mode::arm_scoped_refresh_finished(refreshed_tx);
    mode.submit("/scoped-models", Default::default())
        .await
        .expect("scoped models");
    assert!(
        mode.frame_is_animating(),
        "the pending catalog refresh holds the cadence"
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::task::spawn_blocking(move || refreshed_rx.recv()),
    )
    .await
    .expect("bounded catalog refresh")
    .expect("join the catalog refresh")
    .expect("the catalog refresh finished");
    assert!(
        mode.frame_is_animating(),
        "the queued refresh outcome still holds the cadence until a frame drains it"
    );
    assert!(
        frame(&mut mode, 128.0),
        "the queued refresh outcome is painted on the next frame"
    );
    assert!(
        mode.render(120)
            .join("\n")
            .contains("Model catalogs refreshed."),
        "the applied outcome replaces the refreshing line"
    );
    assert!(
        !mode.frame_is_animating(),
        "the applied refresh clears the only thing that animated"
    );
    let mut settled = false;
    for step in 0..64 {
        if !frame(&mut mode, 144.0 + f64::from(step)) {
            settled = true;
            break;
        }
    }
    assert!(settled, "the settled scoped-models selector is static");
}

#[tokio::test]
async fn native_shell_submission_renders_and_persists_without_model_turn() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("!printf shell-output", Default::default())
        .await
        .expect("shell");
    assert!(mode.render(80).join("\n").contains("shell-output"));
    mode.rebuild_history();
    assert!(mode.render(80).join("\n").contains("shell-output"));
}

#[test]
fn background_footer_keeps_idle_host_animating_until_status_clears() {
    use maho_ext_api::{BackgroundTaskStatus, ExtensionUi};
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.render(120);
    mode.take_frame_rebuild(0.0);
    assert!(!mode.take_frame_rebuild(16.0));
    let status = serde_json::to_string(&BackgroundTaskStatus {
        running: 1,
        total: 1,
        ..Default::default()
    })
    .unwrap();
    mode.extension_ui.set_status("omo-task", Some(&status));
    mode.render(120);
    mode.take_frame_rebuild(32.0);
    assert!(mode.take_frame_rebuild(48.0));
    mode.extension_ui.set_status("omo-task", None);
    mode.extension_ui
        .set_status("monitors", Some("◉ 1 monitor watching"));
    mode.render(120);
    mode.take_frame_rebuild(64.0);
    assert!(mode.take_frame_rebuild(80.0));
    mode.extension_ui
        .set_status("monitors", Some("◉ 1 monitor muted"));
    mode.render(120);
    mode.take_frame_rebuild(96.0);
    assert!(!mode.take_frame_rebuild(112.0));
}

#[tokio::test]
async fn bare_model_selector_cancels_and_releases_native_composer() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("/model", Default::default())
        .await
        .expect("selector");
    mode.take_frame_rebuild(0.0);
    let before = mode.render(80);
    assert!(!mode.take_frame_rebuild(1.0));
    mode.handle_input_at("\x1b[B", 1);
    let cached = mode.render_dialog_dock_if_cached(80, true);
    assert!(
        cached.is_some(),
        "arrow navigation inside static /model should reuse the cached document"
    );
    let (doc_len, dock) = cached.expect("cached dock");
    assert!(doc_len <= before.len());
    assert!(!dock.is_empty());
    mode.handle_input_at("\x1b", 2);
    assert!(
        mode.render_dialog_dock_if_cached(80, true).is_none(),
        "closing the selector must invalidate cached document reuse"
    );
    mode.handle_input_at("draft", 3);
    assert_eq!(mode.editor.editor.get_text(), "draft");
}

struct SideRow(std::sync::Arc<std::sync::atomic::AtomicI64>);
impl maho_tui::tui::Component for SideRow {
    fn render(&mut self, _: usize) -> Vec<String> {
        vec!["side-row".into()]
    }
    fn invalidate(&mut self) {}
    fn handle_mouse(
        &mut self,
        event: &maho_tui::tui::TuiMouseEvent,
    ) -> Option<maho_tui::tui::TuiMouseEventResult> {
        self.0.store(event.y, std::sync::atomic::Ordering::SeqCst);
        Some(Default::default())
    }
}

/// The fullscreen dock is its own region, so a reused dock keeps its side-panel rows dock-local; the
/// regular frame puts the dock below the document.
#[tokio::test]
async fn a_cached_dialog_dock_places_the_side_panel_in_its_own_region() {
    use maho_tui::tui::{Component, TuiMouseButton, TuiMouseEvent, TuiMouseEventType};
    let (mut mode, _directory) = native_mode();
    let hit = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(-1));
    let row = hit.clone();
    mode.handle_ui_request(
        maho_interactive::interactive_extension_ui::UiRequest::WidgetFactory(
            "omo-side-panel-native-fallback".into(),
            Some(std::sync::Arc::new(move |_, _| {
                Box::new(SideRow(row.clone()))
            })),
            Default::default(),
        ),
    );
    mode.add_history_message(
        &serde_json::from_value(
            serde_json::json!({"role": "user", "content": "hello", "timestamp": 1}),
        )
        .expect("message"),
    );
    mode.submit("/model", Default::default())
        .await
        .expect("selector");
    for dock_follows_document in [true, false] {
        mode.take_frame_rebuild(0.0);
        mode.render(80);
        mode.handle_input_at("\x1b[B", 1);
        let (doc_len, dock) = mode
            .render_dialog_dock_if_cached(80, dock_follows_document)
            .expect("cached dock");
        assert!(doc_len > 0);
        let dock_row = dock
            .iter()
            .position(|line| line.contains("side-row"))
            .expect("side panel row");
        let y =
            i64::try_from(dock_row + if dock_follows_document { doc_len } else { 0 }).expect("row");
        hit.store(-1, std::sync::atomic::Ordering::SeqCst);
        mode.handle_mouse(&TuiMouseEvent {
            event_type: TuiMouseEventType::Click,
            button: TuiMouseButton::Left,
            x: 0,
            y,
            screen_x: 0,
            screen_y: y,
            width: 80,
            height: 36,
            shift: false,
            alt: false,
            ctrl: false,
            wheel_delta: None,
            click_count: Some(1),
        });
        assert_eq!(
            hit.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "dock_follows_document={dock_follows_document}"
        );
    }
}

#[tokio::test]
async fn model_command_switches_on_a_bare_exact_id() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    assert_eq!(
        mode.submit("/model faux-1", Default::default())
            .await
            .expect("model"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    assert!(mode.render(80).join("\n").contains("Model: faux-1"));
}

#[tokio::test]
async fn model_command_miss_refreshes_then_opens_a_prefiltered_selector() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    assert_eq!(
        mode.submit("/model no-such-model", Default::default())
            .await
            .expect("model"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    let rendered = mode.render(80).join("\n");
    assert!(
        rendered.contains("Refreshing model catalogs…"),
        "the catalog refresh precedes the selector: {rendered}"
    );
    // The focused search input draws its cursor (reverse video) on the first cell, so match plain text.
    let plain = maho_tools::ansi::strip_ansi(&rendered);
    assert!(
        plain.contains("> no-such-model"),
        "the selector opens with the term as its search: {plain}"
    );
    mode.handle_input_at("\x1b", 0);
    mode.handle_input_at("draft", 1);
    assert_eq!(mode.editor.editor.get_text(), "draft");
}

#[tokio::test]
async fn resume_path_restores_exported_native_transcript() {
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode();
    mode.submit("saved-message", Default::default())
        .await
        .expect("turn");
    let path = directory.path().join("resume.jsonl");
    mode.submit(&format!("/export {}", path.display()), Default::default())
        .await
        .expect("export");
    mode.submit("/new", Default::default()).await.expect("new");
    mode.submit(
        &maho_interactive::interactive_mode::internal_command(format!(
            "/resume {}",
            path.display()
        )),
        Default::default(),
    )
    .await
    .expect("resume");
    assert!(mode.render(80).join("\n").contains("saved-message"));
}

/// A session file whose holders dir carries a live foreign holder (a spawned child whose real pid
/// and boot instant pass the same `NativeProbes`/`reclaim_lock_state` check production admission
/// uses), read by `session_holder_pids` with no host mounted. `/resume` must refuse the switch and
/// name the holder, never resume into the still-held transcript.
#[cfg(unix)]
#[tokio::test]
async fn resume_of_a_session_held_by_a_live_process_is_cancelled_and_names_the_holder() {
    use maho_core::schedule::runner_lease::ProcessProbes;
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode();
    let session_path = directory.path().join("held.jsonl");
    let session_cwd = directory.path().to_string_lossy().into_owned();
    let session_id = "held-session";
    std::fs::write(
        &session_path,
        format!(
            "{}\n",
            serde_json::json!({"type": "session", "id": session_id, "cwd": session_cwd})
        ),
    )
    .expect("write held session fixture");

    // A real child outlives the probe so `pid_alive`/`process_start_ms` both read it as genuinely
    // live, matching the production holder check instead of a fabricated pid that would just read
    // as stale.
    let mut holder = tokio::process::Command::new("sleep")
        .arg("300")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn holder process");
    let holder_pid = holder.id().expect("holder pid");

    let native = maho_core::schedule::native_probes::NativeProbes::new(std::sync::Arc::new(|| {
        chrono::Utc::now().timestamp_millis().max(0) as u64
    }))
    .expect("native probes");
    let boot_at_ms = native.boot_at_ms();
    let process_started_at_ms = native
        .process_start_ms(holder_pid)
        .await
        .expect("read holder start time")
        .expect("holder start time observed");

    let holders_dir = directory.path().join("session-holders").join(
        maho_core::schedule::runner_lease::encode_session_id(session_id),
    );
    std::fs::create_dir_all(&holders_dir).expect("create holders dir");
    std::fs::write(
        holders_dir.join(format!("{holder_pid}.json")),
        serde_json::json!({
            "pid": holder_pid,
            "bootAtMs": boot_at_ms,
            "processStartedAtMs": process_started_at_ms,
            "cwd": session_cwd,
        })
        .to_string(),
    )
    .expect("write holder lease");

    mode.submit(
        &maho_interactive::interactive_mode::internal_command(format!(
            "/resume {}",
            session_path.display()
        )),
        Default::default(),
    )
    .await
    .expect("resume");

    let rendered = mode.render(80).join("\n");
    assert!(
        rendered.contains(&holder_pid.to_string()) && rendered.contains("host session close"),
        "the cancel line names the holder and the close command: {rendered}"
    );
    assert!(
        !rendered.contains("--attach"),
        "the cancel line never names the host's own attach flag: {rendered}"
    );

    holder.kill().await.ok();
    holder.wait().await.ok();
}

/// The same holder admission with no lease file at all: `session_holder_pids` reports no holders,
/// so the host-less branch of `park_session_switch` falls through to the local switch and reaches
/// `SwitchTail::Local`.
#[tokio::test]
async fn resume_of_an_unheld_session_still_reaches_local_switch() {
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode();
    let session_path = directory.path().join("unheld.jsonl");
    let session_cwd = directory.path().to_string_lossy().into_owned();
    std::fs::write(
        &session_path,
        format!(
            "{}\n",
            serde_json::json!({"type": "session", "id": "unheld-session", "cwd": session_cwd})
        ),
    )
    .expect("write unheld session fixture");

    mode.submit(
        &maho_interactive::interactive_mode::internal_command(format!(
            "/resume {}",
            session_path.display()
        )),
        Default::default(),
    )
    .await
    .expect("resume");

    let rendered = mode.render(80).join("\n");
    assert!(
        rendered.contains("Resumed session"),
        "an unheld session resumes locally instead of being cancelled: {rendered}"
    );
}

#[tokio::test]
async fn native_runtime_model_keys_do_not_insert_control_input() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.handle_runtime_input("\x10", 0).await.expect("cycle");
    assert!(mode.editor.editor.get_text().is_empty());
    mode.handle_runtime_input("\x0c", 1)
        .await
        .expect("selector");
    mode.render(80);
    mode.handle_runtime_input("\x1b", 2).await.expect("cancel");
    mode.handle_runtime_input("draft", 3).await.expect("type");
    assert_eq!(mode.editor.editor.get_text(), "draft");
}

#[test]
fn native_editor_completes_builtin_command_from_canonical_catalog() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.editor.editor.set_text("/thi");
    mode.render(80);
    mode.handle_input_at("\t", 0);
    assert!(mode.editor.editor.is_showing_autocomplete());
    mode.handle_input_at("\t", 1);
    assert!(mode.editor.editor.get_text().starts_with("/thinking"));
}

#[test]
fn native_autocomplete_offers_skill_commands_only_while_enable_skill_commands_is_on() {
    use maho_tui::tui::Component;
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    session.set_prompt_resources(
        Vec::new(),
        vec![maho_core::skills::Skill {
            name: "guide".into(),
            description: "guide skill".into(),
            file_path: "/tmp/guide/SKILL.md".into(),
            base_dir: "/tmp/guide".into(),
            source_info: maho_core::source_info::create_synthetic_source_info(
                "/tmp/guide/SKILL.md",
                Default::default(),
            ),
            disable_model_invocation: false,
            provenance: None,
            allowed_set: None,
        }],
    );
    mode.handle_ui_request(
        maho_interactive::interactive_extension_ui::UiRequest::SettingChanged(
            "enableSkillCommands".into(),
            serde_json::json!(true),
        ),
    );
    mode.editor.editor.set_text("/skill:gu");
    mode.render(80);
    mode.handle_input_at("\t", 0);
    assert!(mode.editor.editor.is_showing_autocomplete());
    mode.handle_input_at("\t", 1);
    assert!(
        mode.editor.editor.get_text().starts_with("/skill:guide"),
        "{}",
        mode.editor.editor.get_text()
    );

    session
        .with_settings_manager_mut(|settings| {
            settings.set(
                maho_core::settings_manager::SettingsScope::Global,
                &[("enableSkillCommands".to_owned(), serde_json::json!(false))]
                    .into_iter()
                    .collect(),
            )
        })
        .expect("setting");
    mode.handle_ui_request(
        maho_interactive::interactive_extension_ui::UiRequest::SettingChanged(
            "enableSkillCommands".into(),
            serde_json::json!(false),
        ),
    );
    mode.editor.editor.set_text("/skill:gu");
    mode.render(80);
    mode.handle_input_at("\t", 2);
    mode.handle_input_at("\t", 3);
    assert!(
        !mode.editor.editor.get_text().starts_with("/skill:guide"),
        "{}",
        mode.editor.editor.get_text()
    );
}

#[test]
fn extension_select_counts_down_its_timeout_in_the_title_from_the_mode_tick() {
    use maho_tui::tui::Component;
    let (mut mode, _directory, _session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let (reply, mut answer) = tokio::sync::oneshot::channel();
    mode.handle_ui_request(
        maho_interactive::interactive_extension_ui::UiRequest::Select {
            title: "Pick".into(),
            options: vec!["a".into(), "b".into()],
            timeout_ms: Some(2_000),
            reply,
            private: Default::default(),
        },
    );
    assert!(mode.render(80).join("\n").contains("Pick (2s)"));
    mode.tick(1_000_000.0);
    assert_eq!(
        answer.try_recv().expect("expired selector answers"),
        None,
        "expiry cancels the selector"
    );
}

#[tokio::test]
async fn runtime_input_listener_consumes_model_shortcut_before_dispatch() {
    use maho_ext_api::{ExtensionUi, TerminalInputResult};
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let _unsubscribe = mode
        .extension_ui
        .on_terminal_input(std::sync::Arc::new(|_| {
            Some(TerminalInputResult {
                consume: Some(true),
                data: None,
            })
        }))
        .expect("listener");
    mode.handle_runtime_input("\x0c", 0).await.expect("input");
    assert!(!mode.render(80).join("\n").contains("Select Model"));
}

#[test]
fn skill_invocation_replay_separates_collapsed_skill_and_user_request() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let text = maho_core::skill_invocation::format_skill_invocation_prompt(
        &[maho_core::skill_invocation::SkillInvocationPromptSkill {
            name: "sample".into(),
            file_path: "/sample/SKILL.md".into(),
            base_dir: "/sample".into(),
            body: "private-body".into(),
        }],
        Some("user-request"),
    );
    let message = serde_json::from_value(
        serde_json::json!({"role":"user","content":[{"type":"text","text":text}],"timestamp":1}),
    )
    .expect("message");
    mode.add_history_message(&message);
    let lines = mode.render(80).join("\n");
    assert!(lines.contains("sample"));
    assert!(lines.contains("user-request"));
    assert!(!lines.contains("private-body"));
    mode.set_tools_expanded(true);
    assert!(mode.render(80).join("\n").contains("private-body"));
}

#[tokio::test]
async fn extension_question_cancel_releases_composer_and_preserves_unanswered_ids() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let request = maho_ext_api::QuestionRequest {
        request_id: "q".into(),
        questions: vec![maho_ext_api::Question {
            id: "item".into(),
            header: "Header".into(),
            question: "Choose".into(),
            options: vec![maho_ext_api::QuestionOption {
                label: "A".into(),
                description: None,
            }],
            multi_select: false,
        }],
        wait_for_answer: true,
        timeout_ms: 0,
        required: false,
    };
    let answer = ui.question(request, Default::default());
    mode.render(80);
    mode.handle_input_at("\x1b", 0);
    let response = answer.await.expect("question");
    assert_eq!(response.status, maho_ext_api::QuestionStatus::Cancelled);
    assert_eq!(response.unanswered, vec!["item"]);
    mode.handle_input_at("draft", 1);
    assert_eq!(mode.editor.editor.get_text(), "draft");
}

#[tokio::test]
async fn non_wait_question_keeps_composer_until_answer_chord() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let request = maho_ext_api::QuestionRequest {
        request_id: "async-q".into(),
        questions: vec![maho_ext_api::Question {
            id: "item".into(),
            header: "Header".into(),
            question: "Choose".into(),
            options: vec![maho_ext_api::QuestionOption {
                label: "A".into(),
                description: None,
            }],
            multi_select: false,
        }],
        wait_for_answer: false,
        timeout_ms: 0,
        required: false,
    };
    let answer = ui.question(request, Default::default());
    mode.render(80);
    mode.handle_input_at("draft", 0);
    assert_eq!(mode.editor.editor.get_text(), "draft");
    mode.handle_input_at("\x1ba", 1);
    mode.handle_input_at("\x1b", 2);
    mode.handle_input_at("continued", 3);
    assert_eq!(mode.editor.editor.get_text(), "draftcontinued");
    mode.handle_input_at("\x1ba", 4);
    mode.handle_input_at("\r", 5);
    assert_eq!(
        answer.await.expect("question").status,
        maho_ext_api::QuestionStatus::Answered
    );
    assert_eq!(mode.editor.editor.get_text(), "draftcontinued");
}

#[tokio::test]
async fn empty_enter_opens_pending_question_and_submits_selection() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let answer = ui.question(retained_question("empty-enter", false), Default::default());
    println!("{}", mode.render(80).join("\n"));

    mode.handle_input_at("\r", 0);
    println!("{}", mode.render(80).join("\n"));
    mode.handle_input_at(" ", 1);
    mode.handle_input_at("\x1b[13;5u", 2);

    let response = tokio::time::timeout(std::time::Duration::from_secs(5), answer)
        .await
        .expect("bounded answer")
        .expect("answer");
    assert_eq!(response.status, maho_ext_api::QuestionStatus::Answered);
    assert_eq!(response.answers["item"].selected, ["A"]);
}

#[tokio::test]
async fn question_shortcuts_preserve_existing_composer_text() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.editor.editor.set_text("draft");
    let ui = mode.extension_ui.clone();
    let answer = ui.question(
        retained_question("existing-draft", false),
        Default::default(),
    );
    mode.render(80);

    mode.handle_input_at("1", 0);
    mode.handle_input_at("x", 1);
    assert_eq!(mode.editor.editor.get_text(), "draft1x");
    mode.handle_input_at("\r", 2);

    assert_eq!(
        mode.submit_editor().await.expect("chat submission"),
        Some(maho_core::agent_session::PromptDisposition::Started)
    );
    mode.handle_input_at("\x1ba", 3);
    mode.handle_input_at("1", 4);
    mode.handle_input_at("\x1b[13;5u", 5);
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), answer)
        .await
        .expect("bounded answer")
        .expect("answer");
    assert_eq!(response.status, maho_ext_api::QuestionStatus::Answered);
    assert_eq!(response.answers["item"].selected, ["A"]);
}

#[tokio::test]
async fn cycling_pending_questions_does_not_retarget_a_draft_reply() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let first = ui.question(retained_question("cycle-first", false), Default::default());
    let second = ui.question(retained_question("cycle-second", false), Default::default());
    mode.render(80);
    mode.handle_input_at("x", 0);

    mode.handle_input_at("\x1b[1;3B", 1);
    mode.handle_input_at("y", 2);
    mode.handle_input_at("\r", 3);
    mode.dispatch_submission()
        .await
        .expect("comment submission");

    let response = tokio::time::timeout(std::time::Duration::from_secs(5), first)
        .await
        .expect("bounded first answer")
        .expect("first answer");
    assert_eq!(response.comment.as_deref(), Some("xy"));
    drop(second);
}

#[tokio::test]
async fn question_comment_accepts_batched_pasted_and_kitty_input() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    for (input, expected) in [
        ("batched reply", "batched reply"),
        ("\x1b[200~pasted reply\x1b[201~", "pasted reply"),
        ("\x1b[97u", "a"),
        ("\x1b[27;1;97~", "a"),
    ] {
        let (mut mode, _directory) = native_mode();
        let ui = mode.extension_ui.clone();
        let answer = ui.question(retained_question("comment", false), Default::default());
        mode.render(80);

        mode.handle_input_at(input, 0);
        mode.handle_input_at("\r", 1);
        assert_eq!(
            mode.dispatch_submission()
                .await
                .expect("comment submission"),
            Some(maho_core::agent_session::PromptDisposition::Handled)
        );

        let response = tokio::time::timeout(std::time::Duration::from_secs(5), answer)
            .await
            .expect("bounded answer")
            .expect("answer");
        assert_eq!(
            response.status,
            maho_ext_api::QuestionStatus::CommentSubmitted
        );
        assert_eq!(response.comment.as_deref(), Some(expected));
    }
}

#[tokio::test]
async fn pending_question_does_not_capture_dialog_digits() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let answer = ui.question(
        retained_question("dialog-pending", false),
        Default::default(),
    );
    let input = ui.input("Value", None, Default::default());
    mode.render(80);

    mode.handle_input_at("1", 0);
    mode.handle_input_at("\r", 1);

    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), input)
            .await
            .expect("bounded input")
            .as_deref(),
        Some("1")
    );
    drop(answer);
}

#[tokio::test]
async fn blocking_and_async_questions_resolve_in_arrival_order() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    for blocking_first in [true, false] {
        let (mut mode, _directory) = native_mode();
        let ui = mode.extension_ui.clone();
        let mut first_request = retained_question("mixed-first", blocking_first);
        first_request.questions[0].multi_select = false;
        let mut second_request = retained_question("mixed-second", !blocking_first);
        second_request.questions[0].multi_select = false;
        let first = ui.question(first_request, Default::default());
        let second = ui.question(second_request, Default::default());
        mode.render(80);

        mode.handle_input_at("1", 0);
        let first_response = tokio::time::timeout(std::time::Duration::from_secs(5), first)
            .await
            .expect("bounded first answer")
            .expect("first answer");
        mode.render(80);
        mode.handle_input_at("2", 1);
        let second_response = tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .expect("bounded second answer")
            .expect("second answer");

        assert_eq!(first_response.answers["item"].selected, ["A"]);
        assert_eq!(second_response.answers["item"].selected, ["B"]);
    }
}

#[tokio::test]
async fn dropped_async_question_removes_widget_and_keeps_composer() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let request = maho_ext_api::QuestionRequest {
        request_id: "dropped-q".into(),
        questions: vec![maho_ext_api::Question {
            id: "item".into(),
            header: "Header".into(),
            question: "discard-this-question".into(),
            options: vec![maho_ext_api::QuestionOption {
                label: "A".into(),
                description: None,
            }],
            multi_select: false,
        }],
        wait_for_answer: false,
        timeout_ms: 0,
        required: false,
    };
    let answer = ui.question(request, Default::default());
    assert!(mode.render(80).join("\n").contains("discard-this-question"));
    drop(answer);
    assert!(!mode.render(80).join("\n").contains("discard-this-question"));
    mode.handle_input_at("draft", 0);
    assert_eq!(mode.editor.editor.get_text(), "draft");
}

#[tokio::test]
async fn expanded_nonblocking_question_keeps_original_timeout() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let request = maho_ext_api::QuestionRequest {
        request_id: "deadline".into(),
        questions: vec![maho_ext_api::Question {
            id: "item".into(),
            header: "Header".into(),
            question: "Choose".into(),
            options: vec![maho_ext_api::QuestionOption {
                label: "A".into(),
                description: None,
            }],
            multi_select: false,
        }],
        wait_for_answer: false,
        timeout_ms: 1000,
        required: false,
    };
    let answer = ui.question(request, Default::default());
    mode.render(80);
    mode.handle_input_at("\x1ba", 0);
    mode.tick(2000.0);
    let response = answer.await.expect("deadline response");
    assert_eq!(response.status, maho_ext_api::QuestionStatus::TimedOut);
    assert_eq!(response.unanswered, ["item"]);
    mode.handle_input_at("draft", 2001);
    assert_eq!(mode.editor.editor.get_text(), "draft");
}

#[tokio::test]
async fn successive_questions_do_not_replace_an_unanswered_request() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let make = |id: &str| maho_ext_api::QuestionRequest {
        request_id: id.into(),
        questions: vec![maho_ext_api::Question {
            id: "item".into(),
            header: id.into(),
            question: "Choose".into(),
            options: vec![maho_ext_api::QuestionOption {
                label: "A".into(),
                description: None,
            }],
            multi_select: false,
        }],
        wait_for_answer: true,
        timeout_ms: 0,
        required: false,
    };
    let first = ui.question(make("first"), Default::default());
    let second = ui.question(make("second"), Default::default());
    mode.render(80);
    mode.handle_input_at("1", 0);
    assert_eq!(
        first.await.expect("first response").status,
        maho_ext_api::QuestionStatus::Answered
    );
    mode.render(80);
    mode.handle_input_at("1", 1);
    assert_eq!(
        second.await.expect("second response").status,
        maho_ext_api::QuestionStatus::Answered
    );
}

#[tokio::test]
async fn answer_command_addresses_the_second_pending_question_and_settles_only_it() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let make = |id: &str| maho_ext_api::QuestionRequest {
        request_id: id.into(),
        questions: vec![maho_ext_api::Question {
            id: "item".into(),
            header: format!("Header {id}"),
            question: "Choose".into(),
            options: vec![maho_ext_api::QuestionOption {
                label: "A".into(),
                description: None,
            }],
            multi_select: false,
        }],
        wait_for_answer: false,
        timeout_ms: 0,
        required: false,
    };
    let first = ui.question(make("first"), Default::default());
    let second = ui.question(make("second"), Default::default());
    mode.render(80);
    assert!(
        mode.render(80).join("\n").contains("Header first"),
        "the first pending question is shown"
    );
    mode.submit("/answer 2", Default::default())
        .await
        .expect("answer command");
    assert!(
        mode.render(80).join("\n").contains("Header second"),
        "expanding the second question"
    );
    mode.handle_input_at("\x1b", 1);
    assert!(
        mode.render(80).join("\n").contains("Header second"),
        "Esc keeps the question pending"
    );
    mode.handle_input_at("\x1ba", 2);
    mode.handle_input_at("1", 3);
    assert_eq!(
        second.await.expect("second response").status,
        maho_ext_api::QuestionStatus::Answered
    );
    assert!(
        mode.render(80).join("\n").contains("Header first"),
        "the first question is still pending"
    );
    drop(first);
}

#[tokio::test]
async fn answer_skip_dismisses_the_shown_question_and_keeps_the_other_pending() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let make = |id: &str| maho_ext_api::QuestionRequest {
        request_id: id.into(),
        questions: vec![maho_ext_api::Question {
            id: "item".into(),
            header: format!("Header {id}"),
            question: "Choose".into(),
            options: vec![maho_ext_api::QuestionOption {
                label: "A".into(),
                description: None,
            }],
            multi_select: false,
        }],
        wait_for_answer: false,
        timeout_ms: 0,
        required: false,
    };
    let first = ui.question(make("first"), Default::default());
    let second = ui.question(make("second"), Default::default());
    mode.render(80);
    mode.submit("/answer 2", Default::default())
        .await
        .expect("answer command");
    mode.submit("/answer skip", Default::default())
        .await
        .expect("skip command");
    let response = second.await.expect("skipped response");
    assert_eq!(response.status, maho_ext_api::QuestionStatus::Cancelled);
    assert_eq!(response.unanswered, ["item"]);
    mode.render(80);
    assert!(
        mode.render(80).join("\n").contains("Header first"),
        "the other question stays pending"
    );
    drop(first);
}

#[tokio::test]
async fn answer_list_numbering_and_unknown_numbers_reject_cleanly() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let make = |id: &str| maho_ext_api::QuestionRequest {
        request_id: id.into(),
        questions: vec![maho_ext_api::Question {
            id: "item".into(),
            header: format!("Header {id}"),
            question: "Choose".into(),
            options: vec![maho_ext_api::QuestionOption {
                label: "A".into(),
                description: None,
            }],
            multi_select: false,
        }],
        wait_for_answer: false,
        timeout_ms: 0,
        required: false,
    };
    let first = ui.question(make("first"), Default::default());
    let second = ui.question(make("second"), Default::default());
    mode.render(80);
    mode.submit("/answer 9", Default::default())
        .await
        .expect("unknown index");
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Choose a pending question number or /answer skip."),
        "unknown numbers are rejected"
    );
    assert!(
        mode.render(80).join("\n").contains("Header first"),
        "the shown question is unchanged"
    );
    drop(first);
    drop(second);
}

#[tokio::test]
async fn an_arriving_question_rings_the_terminal_once() {
    let (mut mode, _directory) = native_mode();
    let (reply, _received) = tokio::sync::oneshot::channel();
    mode.handle_ui_request(
        maho_interactive::interactive_extension_ui::UiRequest::Question {
            request: retained_question("bell", true),
            options: Default::default(),
            reply,
        },
    );
    let mut terminal = ScreenTerminal {
        writes: String::new(),
        screen: maho_test_support::vterm::VirtualTerminal::new(80, 24),
        input: None,
        stopped: false,
    };
    mode.flush_terminal_writes(&mut terminal);
    mode.flush_terminal_writes(&mut terminal);
    assert_eq!(terminal.writes, "\x07");
}

/// The entry loop renders the transcript and the dock itself, so they must leave the mounted
/// column its cells; below its minimum the column hides and they take the whole width again.
#[tokio::test]
async fn side_column_takes_its_cells_from_the_transcript_and_the_dock() {
    use maho_interactive::interactive_extension_ui::UiRequest;
    use maho_interactive::tui_renderer::{InteractiveTuiOptions, TuiMode, create_interactive_tui};
    use maho_tui::{components::text::Text, tui::Component, utils::visible_width};
    let (mut mode, _directory) = native_mode_at(Some("/tmp"));
    let theme = maho_interactive::theme::Theme::builtin(
        "dark",
        maho_interactive::theme::ColorMode::Truecolor,
    )
    .expect("theme");
    let mut screen = create_interactive_tui(
        InteractiveTuiOptions {
            tui_mode: TuiMode::Fullscreen,
            show_hardware_cursor: false,
            bottom_shortcut: String::new(),
        },
        theme,
    );
    let text = |text: &str| Text::with_padding(text, 0, 0);
    let root: std::rc::Rc<std::cell::RefCell<dyn Component>> =
        std::rc::Rc::new(std::cell::RefCell::new(text("transcript")));
    screen.set_render_root(root);
    let screen = std::rc::Rc::new(std::cell::RefCell::new(screen));
    mode.set_terminal_dimensions(200, 40);
    mode.set_mounted_renderer(screen.clone());
    let widest = |mode: &mut maho_interactive::interactive_mode::InteractiveMode,
                  columns: usize| {
        let (document, dock) = mode.render_split(columns);
        let width = |lines: Vec<String>| lines.iter().map(|line| visible_width(line)).max();
        width(document).max(width(dock)).expect("lines")
    };
    let full = widest(&mut mode, 200);
    assert!(
        full > 52,
        "the dock is laid out to the width it is given: {full}"
    );
    mode.handle_ui_request(UiRequest::SideColumn(Some(
        maho_ext_api::ExtensionSideColumn {
            factory: std::sync::Arc::new(move |_| Box::new(text("panel"))),
            width: std::sync::Arc::new(|_| 52),
            min_columns: 120,
            min_transcript_columns: 60,
        },
    )));
    assert_eq!(widest(&mut mode, 200), full - 52);
    let narrow_with_column = widest(&mut mode, 100);
    let frame = maho_tui::layout::render_layout_frame(
        &screen.borrow().base().get_mouse_layout_roots()[0],
        200,
        40,
    );
    let widths: Vec<_> = frame
        .root
        .children
        .iter()
        .map(|child| child.rect.width)
        .collect();
    assert_eq!(widths, [full - 52, 52]);
    // A column wider than the terminal leaves at least its minimum transcript cells.
    mode.handle_ui_request(UiRequest::SideColumn(Some(
        maho_ext_api::ExtensionSideColumn {
            factory: std::sync::Arc::new(move |_| Box::new(text("panel"))),
            width: std::sync::Arc::new(|_| 180),
            min_columns: 120,
            min_transcript_columns: 60,
        },
    )));
    assert_eq!(widest(&mut mode, 200), 60);
    mode.handle_ui_request(UiRequest::SideColumn(Some(
        maho_ext_api::ExtensionSideColumn {
            factory: std::sync::Arc::new(move |_| Box::new(text("panel"))),
            width: std::sync::Arc::new(|_| 52),
            min_columns: 120,
            min_transcript_columns: 60,
        },
    )));
    assert_eq!(widest(&mut mode, 200), full - 52);
    // The fullscreen exit path swaps a Regular renderer into the same shared cell and hands it over
    // again: the transcript takes the whole width, never the column's cells.
    screen.replace(create_interactive_tui(
        InteractiveTuiOptions {
            tui_mode: TuiMode::Regular,
            show_hardware_cursor: false,
            bottom_shortcut: String::new(),
        },
        maho_interactive::theme::Theme::builtin(
            "dark",
            maho_interactive::theme::ColorMode::Truecolor,
        )
        .expect("theme"),
    ));
    assert_eq!(widest(&mut mode, 200), full);
    mode.set_mounted_renderer(screen.clone());
    assert_eq!(widest(&mut mode, 200), full);
    mode.handle_ui_request(UiRequest::SideColumn(None));
    assert_eq!(widest(&mut mode, 200), full);
    assert_eq!(widest(&mut mode, 100), narrow_with_column);
}

/// A fullscreen terminal with an extension column hands the chat viewport the pane width itself; the
/// transcript is not narrowed a second time inside the viewport.
#[tokio::test]
async fn a_fullscreen_side_column_narrows_the_transcript_once() {
    use maho_interactive::interactive_extension_ui::UiRequest;
    use maho_interactive::tui_renderer::{InteractiveTuiOptions, TuiMode, create_interactive_tui};
    use maho_tui::components::text::Text;
    let (mode, _directory) = native_mode();
    let theme = maho_interactive::theme::Theme::builtin(
        "dark",
        maho_interactive::theme::ColorMode::Truecolor,
    )
    .expect("theme");
    let renderer = create_interactive_tui(
        InteractiveTuiOptions {
            tui_mode: TuiMode::Fullscreen,
            show_hardware_cursor: false,
            bottom_shortcut: String::new(),
        },
        theme,
    );
    let mut mounted =
        maho_interactive::interactive_terminal::InteractiveTerminal::new(mode, renderer);
    mounted
        .mode
        .borrow_mut()
        .handle_ui_request(UiRequest::SideColumn(Some(
            maho_ext_api::ExtensionSideColumn {
                factory: std::sync::Arc::new(|_| Box::new(Text::with_padding("panel", 0, 0))),
                width: std::sync::Arc::new(|_| 52),
                min_columns: 120,
                min_transcript_columns: 60,
            },
        )));
    let user: maho_agent::types::AgentMessage = serde_json::from_value(
        serde_json::json!({"role": "user", "content": "x".repeat(100), "timestamp": 1}),
    )
    .expect("message");
    let mut terminal = ScreenTerminal {
        writes: String::new(),
        screen: maho_test_support::vterm::VirtualTerminal::new(200, 40),
        input: None,
        stopped: false,
    };
    mounted.start(&mut terminal, false, false);
    mounted.mode.borrow_mut().add_history_message(&user);
    mounted.render(&mut terminal);
    let screen = terminal.screen.viewport().join("\n");
    assert!(
        screen.contains(&"x".repeat(100)),
        "the transcript keeps the 148-column pane, not a twice-narrowed 96: {screen}"
    );
    assert!(screen.contains("panel"), "the column is drawn: {screen}");
    mounted.stop(&mut terminal, true).expect("stop");
}

fn retained_question(id: &str, wait_for_answer: bool) -> maho_ext_api::QuestionRequest {
    maho_ext_api::QuestionRequest {
        request_id: id.into(),
        questions: vec![maho_ext_api::Question {
            id: "item".into(),
            header: id.into(),
            question: "Choose".into(),
            options: vec![
                maho_ext_api::QuestionOption {
                    label: "A".into(),
                    description: None,
                },
                maho_ext_api::QuestionOption {
                    label: "B".into(),
                    description: None,
                },
            ],
            multi_select: true,
        }],
        wait_for_answer,
        timeout_ms: 60_000,
        required: false,
    }
}

fn retained_options() -> maho_ext_api::QuestionOptions {
    maho_ext_api::QuestionOptions {
        initial_draft: Some(maho_ext_api::QuestionDraft {
            answers: Some(
                [(
                    "item".into(),
                    maho_ext_api::QuestionAnswer {
                        selected: vec!["A".into()],
                        text: None,
                    },
                )]
                .into(),
            ),
            comment: Some("retained-comment".into()),
        }),
        ..Default::default()
    }
}

/// The retained answer with no comment: a present comment settles the response as
/// comment-submitted (senpi `submitOutcome`), which the list-selection test does not assert.
fn retained_answer_options() -> maho_ext_api::QuestionOptions {
    maho_ext_api::QuestionOptions {
        initial_draft: Some(maho_ext_api::QuestionDraft {
            answers: Some(
                [(
                    "item".into(),
                    maho_ext_api::QuestionAnswer {
                        selected: vec!["A".into()],
                        text: None,
                    },
                )]
                .into(),
            ),
            comment: None,
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn blocking_question_seeds_the_producer_draft() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let answer = ui.question(
        retained_question("blocking-retained", true),
        retained_options(),
    );
    mode.render(80);
    mode.handle_input_at("\x1b[13;5u", 1);
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), answer)
        .await
        .expect("bounded answer")
        .expect("answer");
    assert_eq!(response.answers["item"].selected, ["A"]);
    assert_eq!(response.comment.as_deref(), Some("retained-comment"));
}

#[tokio::test]
async fn async_question_reexpansion_retains_progress_and_initial_comment() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let answer = ui.question(
        retained_question("async-retained", false),
        retained_options(),
    );
    mode.render(80);
    mode.submit("/answer", Default::default())
        .await
        .expect("expand");
    mode.handle_input_at("2", 1);
    mode.handle_input_at("\x1b", 2);
    mode.submit("/answer", Default::default())
        .await
        .expect("reexpand");
    mode.handle_input_at("\x1b[13;5u", 3);
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), answer)
        .await
        .expect("bounded answer")
        .expect("answer");
    assert_eq!(response.answers["item"].selected, ["A", "B"]);
    assert_eq!(response.comment.as_deref(), Some("retained-comment"));
}

#[tokio::test]
async fn answer_list_selection_expands_the_selected_request() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let first = ui.question(retained_question("first-list", false), retained_options());
    let second = ui.question(
        retained_question("second-list", false),
        retained_answer_options(),
    );
    mode.render(80);
    mode.submit("/answer", Default::default())
        .await
        .expect("list");
    mode.handle_input_at("\x1b[B", 1);
    mode.handle_input_at("\r", 2);
    mode.render(80);
    mode.handle_input_at("\x1b[13;5u", 3);
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), second)
        .await
        .expect("bounded selection")
        .expect("selected answer");
    assert_eq!(response.status, maho_ext_api::QuestionStatus::Answered);
    assert_eq!(response.answers["item"].selected, ["A"]);
    drop(first);
}

#[tokio::test(start_paused = true)]
async fn live_deadline_does_not_use_the_fixed_attachment_timeout() {
    use maho_ext_api::ExtensionUi;
    let theme = maho_interactive::theme::Theme::builtin(
        "dark",
        maho_interactive::theme::ColorMode::Truecolor,
    )
    .expect("theme");
    let (ui, mut requests) =
        maho_interactive::interactive_extension_ui::InteractiveExtensionUi::channel(
            maho_interactive::interactive_extension_ui::extension_theme(&theme),
        );
    let signal = maho_ext_api::AbortSignal::default();
    let answer = ui.question(
        retained_question("live", false),
        maho_ext_api::QuestionOptions {
            dialog: maho_ext_api::ExtensionUiDialogOptions {
                signal: Some(signal.clone()),
                timeout_ms: Some(1),
                ..Default::default()
            },
            get_deadline_at_ms: Some(std::sync::Arc::new(|| 100_000)),
            ..Default::default()
        },
    );
    let mut answer = Box::pin(answer);
    let maho_interactive::interactive_extension_ui::UiRequest::Question { reply, .. } =
        requests.recv().await.expect("question request")
    else {
        panic!("question request");
    };
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(answer.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    tokio::time::advance(std::time::Duration::from_millis(2)).await;
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(answer.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    signal.abort();
    assert_eq!(
        answer.await.expect("abort").status,
        maho_ext_api::QuestionStatus::Cancelled
    );
    drop(reply);
}

#[tokio::test]
async fn collapsed_and_expanded_countdowns_read_the_live_capped_deadline() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let live = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
    let source = live.clone();
    let signal = maho_ext_api::AbortSignal::default();
    let answer = ui.question(
        retained_question("display-live", false),
        maho_ext_api::QuestionOptions {
            dialog: maho_ext_api::ExtensionUiDialogOptions {
                signal: Some(signal.clone()),
                timeout_ms: Some(1),
                ..Default::default()
            },
            hard_deadline_at_ms: Some(1),
            get_deadline_at_ms: Some(std::sync::Arc::new(move || {
                source.load(std::sync::atomic::Ordering::Relaxed)
            })),
            ..retained_options()
        },
    );
    assert!(mode.render(80).join("\n").contains("00:00"));
    mode.submit("/answer", Default::default())
        .await
        .expect("expand");
    assert!(mode.render(80).join("\n").contains("00:00"));
    mode.handle_input_at("\x1b", 1);
    mode.render(80);
    signal.abort();
    assert_eq!(
        answer.await.expect("producer abort").status,
        maho_ext_api::QuestionStatus::Cancelled
    );
}

#[tokio::test]
async fn reattached_question_replaces_stale_draft_without_changing_number() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let old = ui.question(retained_question("reattach", false), Default::default());
    let other = ui.question(retained_question("other", false), Default::default());
    mode.render(80);
    drop(old);
    let replacement = ui.question(retained_question("reattach", false), retained_options());
    mode.render(80);
    mode.submit("/answer 1", Default::default())
        .await
        .expect("first position");
    mode.handle_input_at("\x1b[13;5u", 1);
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), replacement)
        .await
        .expect("bounded replacement")
        .expect("replacement");
    assert_eq!(response.answers["item"].selected, ["A"]);
    assert_eq!(response.comment.as_deref(), Some("retained-comment"));
    drop(other);
}

#[tokio::test]
async fn ask_user_tool_card_uses_the_question_renderer_not_a_raw_argument_dump() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.handle_event(&maho_agent::types::AgentEvent::ToolExecutionStart {
        parent_tool_call_id: None,
        tool_call_id: "call-ask".into(),
        tool_name: "ask_user_question".into(),
        args: serde_json::json!({"questions": [{"header": "Pick one"}], "waitForAnswer": true}),
    });
    let text = mode.render(80).join("\n");
    assert!(text.contains("[Pick one]"), "question headers: {text}");
    assert!(text.contains("wait for answer"), "wait mode: {text}");
    assert!(
        !text.contains("\"questions\""),
        "the raw argument dump is replaced: {text}"
    );
}

#[tokio::test]
async fn ask_user_tool_result_summarises_the_answer_details() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.handle_event(&maho_agent::types::AgentEvent::ToolExecutionStart {
        parent_tool_call_id: None,
        tool_call_id: "call-ask".into(),
        tool_name: "ask_user_question".into(),
        args: serde_json::json!({"questions": [{"header": "Pick one"}]}),
    });
    mode.handle_event(&maho_agent::types::AgentEvent::ToolExecutionEnd { parent_tool_call_id: None,
        tool_call_id: "call-ask".into(), tool_name: "ask_user_question".into(),
        result: serde_json::json!({"content": [{"type": "text", "text": "The user responded"}], "details": {"status": "answered", "answers": {"a": "x"}, "unanswered": ["b"]}}),
        is_error: false,
    });
    let text = mode.render(80).join("\n");
    assert!(
        text.contains("answered; 1 answered; 1 unanswered"),
        "result summary: {text}"
    );
    assert!(
        text.contains("The user responded"),
        "result content: {text}"
    );
}

#[tokio::test]
async fn native_tree_copy_keeps_selector_open_and_does_not_prompt() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("hi", Default::default())
        .await
        .expect("seed turn");
    mode.submit("/tree", Default::default())
        .await
        .expect("tree");
    let before = mode.render(80);
    mode.handle_runtime_input("\x18", 0)
        .await
        .expect("copy key");
    assert!(mode.submit_editor().await.expect("copy action").is_none());
    mode.handle_runtime_input("\x1b", 1)
        .await
        .expect("close tree");
    mode.handle_input_at("draft", 2);
    assert_eq!(mode.editor.editor.get_text(), "draft");
    assert!(!before.is_empty());
    assert!(mode.agent_idle);
}

#[tokio::test]
async fn fork_selector_uses_current_user_history_and_cancel_keeps_transcript() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("fork-source", Default::default())
        .await
        .expect("turn");
    mode.submit("/fork", Default::default())
        .await
        .expect("selector");
    assert!(mode.render(80).join("\n").contains("Fork from Message"));
    mode.handle_input_at("\x1b", 0);
    mode.handle_input_at("draft", 1);
    assert_eq!(mode.editor.editor.get_text(), "draft");
}

#[tokio::test]
async fn fork_selection_reopens_user_text_before_selected_message() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("fork-source", Default::default())
        .await
        .expect("turn");
    mode.submit("/fork", Default::default())
        .await
        .expect("selector");
    mode.render(80);
    mode.handle_input_at("\r", 0);
    mode.submit_editor().await.expect("fork");
    assert_eq!(mode.editor.editor.get_text(), "fork-source");
    assert_eq!(mode.footer_snapshot().context_tokens, Some(0.0));
}

#[tokio::test]
async fn clone_keeps_current_leaf_transcript_and_clears_composer() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("clone-source", Default::default())
        .await
        .expect("turn");
    mode.editor.editor.set_text("draft");
    mode.submit("/clone", Default::default())
        .await
        .expect("clone");
    assert!(mode.editor.editor.get_text().is_empty());
    assert!(mode.render(80).join("\n").contains("clone-source"));
}

#[tokio::test]
async fn native_tree_selector_cancel_retains_session_and_releases_composer() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("tree-source", Default::default())
        .await
        .expect("turn");
    mode.submit("/tree", Default::default())
        .await
        .expect("tree");
    mode.render(80);
    mode.handle_input_at("\x1b", 0);
    mode.handle_input_at("draft", 1);
    assert_eq!(mode.editor.editor.get_text(), "draft");
    assert!(mode.render(80).join("\n").contains("tree-source"));
}

#[tokio::test]
async fn fork_selector_defaults_to_latest_user_message() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("earlier-user", Default::default())
        .await
        .expect("first");
    mode.submit("latest-user", Default::default())
        .await
        .expect("second");
    mode.submit("/fork", Default::default())
        .await
        .expect("selector");
    mode.render(80);
    mode.handle_input_at("\r", 0);
    mode.submit_editor().await.expect("fork");
    assert_eq!(mode.editor.editor.get_text(), "latest-user");
    assert!(mode.render(80).join("\n").contains("earlier-user"));
}

#[tokio::test]
async fn model_management_commands_cancel_without_consuming_provider_turn() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    for command in ["/scoped-models", "/favorite-models"] {
        assert_eq!(
            mode.submit(command, Default::default())
                .await
                .expect("selector"),
            maho_core::agent_session::PromptDisposition::Handled
        );
        for width in [40, 80, 120] {
            assert!(mode.render(width).join("\n").contains("faux-1"));
        }
        mode.handle_input_at("\x1b", 0);
        mode.handle_input_at("draft", 1);
        assert_eq!(mode.editor.editor.get_text(), "draft");
        mode.editor.editor.set_text("");
    }
    mode.submit("hi", Default::default()).await.expect("turn");
    assert!(mode.render(80).join("\n").contains("hello"));
}

#[tokio::test]
async fn scoped_models_selector_refreshes_catalogs_while_open() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let (refreshed_tx, refreshed_rx) = std::sync::mpsc::channel();
    maho_interactive::interactive_mode::arm_scoped_refresh_finished(refreshed_tx);
    mode.submit("/scoped-models", Default::default())
        .await
        .expect("selector");
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Refreshing model catalogs…")
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::task::spawn_blocking(move || refreshed_rx.recv()),
    )
    .await
    .expect("bounded catalog refresh")
    .expect("join the catalog refresh")
    .expect("the refresh task finished");
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Model catalogs refreshed."),
        "the refresh outcome replaces the refreshing line"
    );
    mode.handle_input_at("\x1b", 0);
}

#[tokio::test]
async fn scoped_model_selection_persists_and_restores_empty_enabled_set() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("/scoped-models", Default::default())
        .await
        .expect("selector");
    mode.render(80);
    mode.handle_input_at("\x18", 0);
    mode.handle_input_at("\x13", 1);
    mode.handle_input_at("\x1b", 2);
    mode.render(80);
    mode.submit("/scoped-models", Default::default())
        .await
        .expect("reopen");
    let rendered = mode.render(80).join("\n");
    assert!(!rendered.contains('✓'));
    mode.handle_input_at("\x1b", 3);
    mode.handle_input_at("draft", 4);
    assert_eq!(mode.editor.editor.get_text(), "draft");
}

#[tokio::test]
async fn configured_session_shortcut_opens_native_selector() {
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode();
    std::fs::write(
        directory.path().join("keybindings.json"),
        r#"{"app.session.renameCurrent":"ctrl+r"}"#,
    )
    .expect("configuration");
    mode.handle_input_at("\x12", 0);
    mode.render(80);
    mode.handle_input_at("configured-name", 1);
    mode.handle_input_at("\r", 2);
    assert_eq!(
        mode.footer_snapshot().session_name.as_deref(),
        Some("configured-name")
    );
}

#[tokio::test]
async fn trust_command_saves_only_future_project_decision() {
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode();
    mode.submit("/trust", Default::default())
        .await
        .expect("trust selector");
    mode.render(80);
    mode.handle_input_at("\r", 0);
    let store =
        maho_core::trust_manager::ProjectTrustStore::new(&directory.path().to_string_lossy());
    assert_eq!(
        store
            .get(&directory.path().to_string_lossy())
            .expect("saved trust"),
        Some(true)
    );
    mode.handle_input_at("draft", 1);
    assert_eq!(mode.editor.editor.get_text(), "draft");
}

#[tokio::test]
async fn settings_menu_toggles_native_compaction_and_releases_composer() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("/settings", Default::default())
        .await
        .expect("settings");
    for width in [40, 80, 120] {
        mode.render(width);
    }
    mode.handle_input_at("\r", 0);
    mode.handle_input_at("\x1b", 1);
    mode.submit("/settings", Default::default())
        .await
        .expect("reopen");
    let rendered = mode.render(120).join("\n");
    assert!(
        rendered
            .lines()
            .any(|line| line.contains("Auto-compact") && line.contains("false"))
    );
    mode.handle_input_at("\x1b", 2);
    mode.handle_input_at("draft", 3);
    assert_eq!(mode.editor.editor.get_text(), "draft");
}

#[tokio::test]
async fn resume_menu_cancellation_keeps_current_native_transcript() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("resume-source", Default::default())
        .await
        .expect("turn");
    assert_eq!(
        mode.submit("/resume", Default::default())
            .await
            .expect("resume menu"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    for width in [40, 80, 120] {
        mode.render(width);
    }
    mode.handle_input_at("\x1b", 0);
    mode.handle_input_at("draft", 1);
    assert_eq!(mode.editor.editor.get_text(), "draft");
    assert!(mode.render(80).join("\n").contains("resume-source"));
}

#[tokio::test]
async fn image_payloads_follow_submitted_marker_order() {
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode();
    mode.attach_image(maho_ai::types::ImageContent {
        data: "first".into(),
        mime_type: "image/png".into(),
    });
    mode.handle_input_at("\x1b[H", 0);
    mode.attach_image(maho_ai::types::ImageContent {
        data: "second".into(),
        mime_type: "image/png".into(),
    });
    mode.handle_input("\r");
    mode.submit_editor().await.expect("image prompt");
    let path = directory.path().join("images.jsonl");
    mode.submit(&format!("/export {}", path.display()), Default::default())
        .await
        .expect("export");
    let entries: Vec<serde_json::Value> = std::fs::read_to_string(path)
        .expect("exported session")
        .lines()
        .map(|line| serde_json::from_str(line).expect("entry"))
        .collect();
    let user = entries
        .iter()
        .find(|entry| entry["message"]["role"] == "user")
        .expect("user message");
    let images: Vec<_> = user["message"]["content"]
        .as_array()
        .expect("content")
        .iter()
        .filter(|part| part["type"] == "image")
        .map(|part| part["data"].as_str().expect("image data"))
        .collect();
    assert_eq!(images, ["second", "first"]);
}

struct ScreenTerminal {
    writes: String,
    screen: maho_test_support::vterm::VirtualTerminal,
    input: Option<maho_tui::terminal::InputHandler>,
    stopped: bool,
}

#[tokio::test]
async fn faux_screen_hi_matches_pinned_interactive_cells() {
    for (width, fixture) in [
        (40, "senpi-hi-40.cells.json"),
        (80, "senpi-hi-80.cells.json"),
        (120, "senpi-hi.cells.json"),
    ] {
        let (mut mode, _directory) = native_mode_at(Some("/tmp"));
        mode.handle_input_at("hi", 0);
        mode.handle_input_at("\r", 1);
        mode.submit_editor().await.expect("native hi");
        let theme = maho_interactive::theme::Theme::builtin(
            "dark",
            maho_interactive::theme::ColorMode::Truecolor,
        )
        .expect("theme");
        let renderer = maho_interactive::tui_renderer::create_interactive_tui(
            maho_interactive::tui_renderer::InteractiveTuiOptions {
                tui_mode: maho_interactive::tui_renderer::TuiMode::Fullscreen,
                show_hardware_cursor: false,
                bottom_shortcut: String::new(),
            },
            theme,
        );
        let mut mounted =
            maho_interactive::interactive_terminal::InteractiveTerminal::new(mode, renderer);
        let mut terminal = ScreenTerminal {
            writes: String::new(),
            screen: maho_test_support::vterm::VirtualTerminal::new(width, 36),
            input: None,
            stopped: false,
        };
        mounted.start(&mut terminal, false, false);
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/task35-faux")
            .join(fixture);
        let expected: maho_test_support::vterm::Screen =
            serde_json::from_str(&std::fs::read_to_string(fixture).expect("pinned fixture"))
                .expect("pinned cells");
        let actual = terminal.screen.snapshot();
        println!(
            "NATIVE_HI_ANSI_{width}={}",
            serde_json::to_string(&terminal.writes).expect("ANSI evidence")
        );
        mounted.stop(&mut terminal, true).expect("restore terminal");
        assert_footer_divergent_screen_matches(&actual, &expected, TranscriptAnchor::Top);
    }
}
#[derive(Clone, Copy)]
enum TranscriptAnchor {
    Top,
    Bottom,
}
/// Every row matches the pinned senpi screen except the footer, which diverges by design
/// (docs/divergences.md UX-2) and is checked for the v7 layout instead. Its reserved status row
/// moves the transcript and editor rows up by one.
fn assert_footer_divergent_screen_matches(
    actual: &maho_test_support::vterm::Screen,
    expected: &maho_test_support::vterm::Screen,
    anchor: TranscriptAnchor,
) {
    let footer = actual.cells.len() - 2;
    let editor = footer - 3;
    let scrolled = match anchor {
        TranscriptAnchor::Top => {
            assert!(expected.viewport[editor].trim().is_empty());
            0
        }
        TranscriptAnchor::Bottom => 1,
    };
    assert_eq!(
        actual.cells[..editor],
        expected.cells[scrolled..editor + scrolled],
        "native viewport: {:?}",
        actual.viewport
    );
    assert_eq!(
        actual.cells[editor..footer],
        expected.cells[editor + 1..footer + 1],
        "native editor: {:?}",
        actual.viewport
    );
    let row = actual.viewport[footer].trim_end();
    assert!(
        row.starts_with("/tmp ") && row.contains("ctx 0% 4/128K") && row.ends_with("faux-1"),
        "v7 footer row: {row:?}"
    );
    assert!(actual.viewport[footer + 1].trim().is_empty());
}
#[tokio::test]
async fn faux_screen_slash_hotkeys_matches_pinned_cells() {
    let (mut mode, _directory) = native_mode_at(Some("/tmp"));
    mode.handle_input_at("hi", 0);
    mode.handle_input_at("\r", 1);
    mode.submit_editor().await.expect("seed turn");
    mode.handle_input_at("/hotkeys", 2);
    mode.handle_input_at("\r", 3);
    mode.submit_editor().await.expect("hotkeys");
    let theme = maho_interactive::theme::Theme::builtin(
        "dark",
        maho_interactive::theme::ColorMode::Truecolor,
    )
    .expect("theme");
    let renderer = maho_interactive::tui_renderer::create_interactive_tui(
        maho_interactive::tui_renderer::InteractiveTuiOptions {
            tui_mode: maho_interactive::tui_renderer::TuiMode::Fullscreen,
            show_hardware_cursor: false,
            bottom_shortcut: String::new(),
        },
        theme,
    );
    let mut mounted =
        maho_interactive::interactive_terminal::InteractiveTerminal::new(mode, renderer);
    let mut terminal = ScreenTerminal {
        writes: String::new(),
        screen: maho_test_support::vterm::VirtualTerminal::new(120, 36),
        input: None,
        stopped: false,
    };
    mounted.start(&mut terminal, false, false);
    let fixture = if cfg!(target_os = "macos") {
        include_str!("golden/senpi-hotkeys-120-darwin.cells.json")
    } else if cfg!(windows) {
        include_str!("golden/senpi-hotkeys-120-windows.cells.json")
    } else {
        include_str!("golden/senpi-hotkeys-120.cells.json")
    };
    let expected: maho_test_support::vterm::Screen =
        serde_json::from_str(fixture).expect("pinned cells");
    let actual = terminal.screen.snapshot();
    println!(
        "NATIVE_HOTKEYS_ANSI={}",
        serde_json::to_string(&terminal.writes).expect("ANSI evidence")
    );
    mounted.stop(&mut terminal, true).expect("restore terminal");
    assert_footer_divergent_screen_matches(&actual, &expected, TranscriptAnchor::Bottom);
}

impl maho_tui::terminal::Terminal for ScreenTerminal {
    fn start(
        &mut self,
        input: maho_tui::terminal::InputHandler,
        _: maho_tui::terminal::ResizeHandler,
    ) {
        self.input = Some(input);
        self.screen.start();
    }
    fn stop(&mut self) -> Result<(), maho_tui::terminal::TerminalError> {
        self.input = None;
        self.stopped = true;
        self.screen.stop();
        Ok(())
    }
    fn drain_input(&mut self, _: u64, _: u64) {}
    fn write(&mut self, data: &str) {
        self.writes.push_str(data);
        self.screen.write(data);
    }
    fn columns(&self) -> u16 {
        self.screen.columns()
    }
    fn rows(&self) -> u16 {
        self.screen.rows()
    }
    fn kitty_protocol_active(&self) -> bool {
        true
    }
    fn move_by(&mut self, lines: i64) {
        self.screen.move_by(i32::try_from(lines).expect("lines"));
    }
    fn hide_cursor(&mut self) {
        self.screen.hide_cursor();
    }
    fn show_cursor(&mut self) {
        self.screen.show_cursor();
    }
    fn clear_line(&mut self) {
        self.screen.clear_line();
    }
    fn clear_from_cursor(&mut self) {
        self.screen.clear_from_cursor();
    }
    fn clear_screen(&mut self) {
        self.screen.clear_screen();
    }
    fn set_title(&mut self, title: &str) {
        self.screen.set_title(title);
    }
    fn set_progress(&mut self, _: bool) {}
}

#[tokio::test]
async fn mounted_terminal_renders_native_turn_and_restores_terminal_on_stop() {
    for width in [40, 80, 120] {
        let (mut mode, _directory) = native_mode();
        mode.submit("hi", Default::default()).await.expect("turn");
        let theme = maho_interactive::theme::Theme::builtin(
            "dark",
            maho_interactive::theme::ColorMode::Truecolor,
        )
        .expect("theme");
        let renderer = maho_interactive::tui_renderer::create_interactive_tui(
            maho_interactive::tui_renderer::InteractiveTuiOptions {
                tui_mode: maho_interactive::tui_renderer::TuiMode::Fullscreen,
                show_hardware_cursor: false,
                bottom_shortcut: String::new(),
            },
            theme,
        );
        let mut mounted =
            maho_interactive::interactive_terminal::InteractiveTerminal::new(mode, renderer);
        let mut terminal = ScreenTerminal {
            writes: String::new(),
            screen: maho_test_support::vterm::VirtualTerminal::new(width, 36),
            input: None,
            stopped: false,
        };
        mounted.start(&mut terminal, false, false);
        let dimensions = std::sync::Arc::new(std::sync::Mutex::new(None));
        let captured = dimensions.clone();
        {
            use maho_ext_api::ExtensionUi;
            mounted
                .mode
                .borrow()
                .extension_ui
                .set_header_factory(Some(std::sync::Arc::new(move |host, _| {
                    *captured.lock().expect("dimensions") = Some(host.dimensions());
                    Box::new(maho_tui::components::text::Text::new("header"))
                })))
                .expect("header factory");
        }
        mounted.render(&mut terminal);
        assert_eq!(*dimensions.lock().expect("dimensions"), Some((width, 36)));
        terminal.input.as_mut().expect("input")("draft");
        while let Some(input) = mounted.take_input(&mut terminal, 0) {
            mounted.mode.borrow_mut().handle_input_at(&input, 0);
        }
        assert_eq!(mounted.mode.borrow().editor.editor.get_text(), "draft");
        mounted.render(&mut terminal);
        assert!(terminal.screen.viewport().join("\n").contains("hello"));
        assert!(terminal.screen.bracketed_paste());
        mounted.stop(&mut terminal, true).expect("stop");
        assert!(terminal.stopped);
        assert!(!terminal.screen.bracketed_paste());
        assert!(!terminal.screen.cursor_hidden());
    }
}

/// An extension's program status reaches the terminal once, returns after a transcript frame whose
/// prompt marker clears it, and survives a renderer switch.
#[tokio::test]
async fn extension_program_status_reaches_the_terminal_and_survives_frames_and_switches() {
    use maho_ext_api::{ExtensionUi, ProgramStatus, ProgramStatusState};
    use maho_interactive::tui_renderer::{InteractiveTuiOptions, TuiMode, create_interactive_tui};
    use maho_tui::program_status::encode_program_status;
    let renderer = |tui_mode| {
        create_interactive_tui(
            InteractiveTuiOptions {
                tui_mode,
                show_hardware_cursor: false,
                bottom_shortcut: String::new(),
            },
            maho_interactive::theme::Theme::builtin(
                "dark",
                maho_interactive::theme::ColorMode::Truecolor,
            )
            .expect("theme"),
        )
    };
    let app = maho_core::config::app_command();
    let working = ProgramStatus {
        state: ProgramStatusState::Working,
        kind: None,
        message: Some("1 subagent running".into()),
    };
    let report = encode_program_status(Some(&working), Some(&app));
    let (mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let mut mounted = maho_interactive::interactive_terminal::InteractiveTerminal::new(
        mode,
        renderer(TuiMode::Regular),
    );
    let mut terminal = ScreenTerminal {
        writes: String::new(),
        screen: maho_test_support::vterm::VirtualTerminal::new(80, 36),
        input: None,
        stopped: false,
    };
    mounted.start(&mut terminal, false, false);
    mounted.render(&mut terminal);
    assert!(!terminal.writes.contains("\x1b]7501;"));
    ui.set_program_status(Some(working.clone()));
    mounted.render(&mut terminal);
    ui.set_program_status(Some(working));
    mounted.render(&mut terminal);
    assert_eq!(terminal.writes.matches(&report).count(), 1);

    let user: maho_agent::types::AgentMessage = serde_json::from_value(
        serde_json::json!({"role": "user", "content": "hello", "timestamp": 1}),
    )
    .expect("message");
    mounted.mode.borrow_mut().add_history_message(&user);
    mounted.render(&mut terminal);
    let prompt = terminal.writes.rfind("\x1b]133;A").expect("prompt marker");
    assert!(terminal.writes.rfind(&report).expect("report") > prompt);

    let mut next = renderer(TuiMode::Fullscreen);
    next.take_program_status_from(&mut mounted.renderer.borrow_mut());
    let reports = terminal.writes.matches("\x1b]7501;").count();
    ui.set_program_status(None);
    let mut mode = mounted.mode.borrow_mut();
    mode.drain_events();
    mode.write_program_status(&mut next, &mut terminal);
    assert!(
        terminal
            .writes
            .ends_with(&encode_program_status(None, Some(&app)))
    );
    assert_eq!(terminal.writes.matches("\x1b]7501;").count(), reports + 1);
}

#[tokio::test]
async fn extension_actions_expose_theme_catalog_and_live_working_indicator() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let ui = mode.extension_ui.clone();
    assert!(
        ui.get_all_themes()
            .expect("themes")
            .iter()
            .any(|theme| theme.name == "light")
    );
    assert!(
        ui.set_theme(maho_ext_api::ThemeSelection::Name("light".into()))
            .expect("theme result")
            .success
    );
    mode.render(80);
    assert_eq!(ui.theme().name.as_deref(), Some("light"));
    assert_eq!(
        session
            .with_settings_manager(|settings| settings.get_string("theme"))
            .as_deref(),
        Some("light"),
        "an extension theme switch is saved as the global setting"
    );
    ui.set_working_indicator(Some(maho_ext_api::WorkingIndicatorOptions {
        frames: Some(vec!["frame-a".into(), "frame-b".into()]),
        interval_ms: Some(10),
    }))
    .expect("indicator");
    mode.render(80);
    mode.handle_event(&maho_agent::types::AgentEvent::AgentStart);
    assert!(
        mode.working_frame(0.0)
            .is_some_and(|frame| frame == "frame-a")
    );
}

struct CustomChoice {
    done: maho_ext_api::CustomUiDone,
}
impl maho_tui::tui::Component for CustomChoice {
    fn render(&mut self, _: usize) -> Vec<String> {
        vec!["custom-choice".into()]
    }
    fn handle_input(&mut self, _: &str) {
        (self.done)(serde_json::json!({"selected":7}));
    }
    fn has_input_handler(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn custom_factory_completion_restores_editor_and_returns_value() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let ui = mode.extension_ui.clone();
    let factory: maho_ext_api::CustomComponentFactory = std::sync::Arc::new(|_, _, _, done| {
        Box::pin(async move { Ok(Box::new(CustomChoice { done }) as Box<dyn Component>) })
    });
    let result = ui.custom_factory(factory, Default::default());
    // The host drains queued UI requests before deciding whether to rebuild: the mount must ask
    // for the frame that paints the dialog, and a static custom dialog does not hold the cadence.
    mode.drain_events();
    assert!(
        mode.take_frame_rebuild(0.0),
        "the completed builder asks for the frame that mounts its dialog"
    );
    assert!(mode.render(80).join("\n").contains("custom-choice"));
    assert!(
        !mode.take_frame_rebuild(16.0),
        "a static custom dialog does not hold the cadence"
    );
    mode.handle_input_at("select", 0);
    // Taking the completed dialog happens on the next drain and must ask for the frame that
    // restores the editor instead of leaving it to the idle backstop.
    mode.drain_events();
    assert!(
        mode.take_frame_rebuild(32.0),
        "the completed dialog asks for the frame that restores the editor"
    );
    mode.render(80);
    assert!(
        !mode.take_frame_rebuild(48.0),
        "the restored editor is static again"
    );
    assert_eq!(
        result.await.expect("completed factory"),
        serde_json::json!({"selected":7})
    );
    mode.handle_input_at("draft", 1);
    assert_eq!(mode.editor.editor.get_text(), "draft");
}

#[tokio::test]
async fn debug_command_writes_the_rendered_report_to_the_configured_path() {
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode();
    let path = directory.path().join("debug.log");
    mode.set_debug_log_path(Some(path.to_string_lossy().into_owned()));
    mode.submit("/debug", Default::default())
        .await
        .expect("debug command");
    let data = std::fs::read_to_string(&path).expect("debug log");
    assert!(data.contains("Terminal: "), "terminal size line");
    assert!(
        data.contains("=== All rendered lines with visible widths ==="),
        "render dump header"
    );
    assert!(
        data.contains("=== Agent messages (JSONL) ==="),
        "message dump header"
    );
    assert!(
        mode.render(80).join("\n").contains("Debug log written"),
        "status feedback"
    );
}

#[tokio::test]
async fn import_command_confirms_copies_and_switches_to_the_jsonl() {
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode_with_session(None, |cwd| {
        let session_dir = std::path::Path::new(cwd).join("sessions");
        std::fs::create_dir_all(&session_dir).expect("session dir");
        let session_dir = session_dir.to_string_lossy().into_owned();
        maho_core::session_manager::SessionManager::create(cwd, Some(&session_dir), None)
    });
    let source_dir = tempfile::tempdir().expect("source directory");
    let source = source_dir.path().join("imported.jsonl");
    let cwd = directory.path().to_string_lossy().into_owned();
    let header = serde_json::json!({"type":"session","version":3,"id":"imported","timestamp":"2026-10-03T00:00:00.000Z","cwd":cwd});
    let message = serde_json::json!({"type":"message","id":"m1","parentId":null,"timestamp":"2026-10-03T00:00:01.000Z","message":{"role":"user","content":"imported prompt","timestamp":1790985601000i64}});
    std::fs::write(&source, format!("{header}\n{message}\n")).expect("fixture");
    mode.submit(&format!("/import {}", source.display()), Default::default())
        .await
        .expect("confirm dialog");
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Replace current session with"),
        "confirmation prompt"
    );
    mode.handle_input_at("\r", 0);
    mode.submit_editor().await.expect("import command");
    let text = mode.render(80).join("\n");
    assert!(
        text.contains("imported prompt"),
        "imported transcript: {text}"
    );
    assert!(text.contains("Session imported from:"), "import status");
}

#[tokio::test]
async fn import_command_reports_a_missing_file_before_any_session_change() {
    let (mut mode, directory) = native_mode();
    let missing = directory.path().join("absent.jsonl");
    assert_eq!(
        mode.submit(
            &format!("/import {}", missing.display()),
            Default::default()
        )
        .await
        .expect("confirm dialog"),
        maho_core::agent_session::PromptDisposition::Handled
    );
    mode.handle_input_at("\r", 0);
    let error = mode.submit_editor().await.expect_err("missing import file");
    assert_eq!(
        error,
        format!(
            "Failed to import session: File not found: {}",
            missing.display()
        )
    );
}

#[tokio::test]
async fn import_without_arguments_reports_usage() {
    let (mut mode, _directory) = native_mode();
    assert_eq!(
        mode.submit("/import", Default::default())
            .await
            .expect_err("usage"),
        "Usage: /import <path.jsonl>"
    );
}

#[tokio::test]
async fn startup_changelog_notices_show_only_new_entries_and_record_the_seen_version() {
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode();
    let path = directory.path().join("CHANGELOG.md");
    std::fs::write(
        &path,
        "## [0.82.0] - 2026-01-03\nNewest entry\n\n## [0.81.0] - 2026-01-02\nOlder entry\n",
    )
    .expect("changelog");
    let source = |version: &str| maho_core::changelog_source::ChangelogSource {
        id: "engine".into(),
        path: path.to_string_lossy().into_owned(),
        version: Some(version.into()),
        rewrite_links: false,
    };
    // A fresh install records the version without showing anything.
    mode.load_startup_changelog_from(&source("0.81.0"));
    assert!(
        mode.changelog_markdown().is_none(),
        "a fresh install shows no changelog"
    );
    assert_eq!(
        mode.changelog_seen("engine").as_deref(),
        Some("0.81.0"),
        "the first-seen version is recorded"
    );
    // A later build shows only the entries newer than the recorded version.
    mode.load_startup_changelog_from(&source("0.82.0"));
    assert!(
        mode.changelog_markdown()
            .is_some_and(|markdown| markdown.contains("Newest entry")),
        "the newer entry is pending"
    );
    mode.show_startup_notices_if_needed();
    let text = mode.render(80).join("\n");
    assert!(text.contains("What's New"), "heading: {text}");
    assert!(text.contains("Newest entry"), "new entry body: {text}");
    assert!(
        !text.contains("Older entry"),
        "the already-seen entry is hidden: {text}"
    );
    assert_eq!(
        mode.changelog_seen("engine").as_deref(),
        Some("0.82.0"),
        "the newer version is recorded"
    );
    // The notices render once.
    mode.show_startup_notices_if_needed();
    assert_eq!(
        mode.render(80).join("\n").matches("What's New").count(),
        1,
        "startup notices render only once"
    );
}

#[tokio::test]
async fn tree_edit_prefills_assistant_text_and_rejects_other_entries() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode_with_session(None, |cwd| {
        let entries = vec![
            serde_json::json!({"type":"session","version":3,"id":"tree-edit","timestamp":"2026-10-03T00:00:00.000Z","cwd":cwd}),
            serde_json::json!({"type":"message","id":"u1","parentId":null,"timestamp":"2026-10-03T00:00:00.000Z","message":{"role":"user","content":"hello"}}),
            serde_json::json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-10-03T00:00:01.000Z","message":{"role":"assistant","content":[{"type":"text","text":"assistant reply"}],"api":"faux","provider":"faux","model":"faux-1","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},"stopReason":"stop","timestamp":0}}),
        ];
        maho_core::session_manager::SessionManager::in_memory(cwd, None, Some(entries))
    });
    // senpi `editAssistantMessageFromTree`: a non-assistant entry is refused.
    mode.submit(
        &maho_interactive::interactive_mode::internal_command("/tree-edit u1"),
        Default::default(),
    )
    .await
    .expect("command");
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Only assistant responses can be edited here"),
        "non-assistant entries are rejected"
    );
    // An assistant entry opens the editor prefilled with its text.
    mode.submit(
        &maho_interactive::interactive_mode::internal_command("/tree-edit a1"),
        Default::default(),
    )
    .await
    .expect("command");
    assert!(
        mode.render(80).join("\n").contains("assistant reply"),
        "the editor is prefilled with the assistant text"
    );
}

#[tokio::test]
async fn tree_edit_apply_without_a_pending_edit_is_a_noop() {
    let (mut mode, _directory) = native_mode();
    mode.submit(
        &maho_interactive::interactive_mode::internal_command("/tree-edit-apply"),
        Default::default(),
    )
    .await
    .expect("no-op");
}

#[tokio::test]
async fn tree_navigate_without_a_pending_choice_is_a_noop() {
    let (mut mode, _directory) = native_mode();
    mode.submit(
        &maho_interactive::interactive_mode::internal_command("/tree-navigate"),
        Default::default(),
    )
    .await
    .expect("no-op");
}

#[tokio::test]
async fn tree_navigation_prompts_for_a_branch_summary_unless_skipped() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode_with_session(None, |cwd| {
        let entries = vec![
            serde_json::json!({"type":"session","version":3,"id":"tree-nav","timestamp":"2026-10-03T00:00:00.000Z","cwd":cwd}),
            serde_json::json!({"type":"message","id":"u1","parentId":null,"timestamp":"2026-10-03T00:00:00.000Z","message":{"role":"user","content":"hello"}}),
            serde_json::json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-10-03T00:00:01.000Z","message":{"role":"assistant","content":[{"type":"text","text":"reply"}],"api":"faux","provider":"faux","model":"faux-1","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},"stopReason":"stop","timestamp":0}}),
        ];
        maho_core::session_manager::SessionManager::in_memory(cwd, None, Some(entries))
    });
    // senpi `runTreeNavigation(entryId, { promptForSummary: true })`: the summary choice is asked.
    mode.submit(
        &maho_interactive::interactive_mode::internal_command("/tree u1"),
        Default::default(),
    )
    .await
    .expect("command");
    let text = mode.render(80).join("\n");
    assert!(
        text.contains("Summarize branch?"),
        "the branch summary selector mounts: {text}"
    );
    assert!(
        text.contains("Summarize with custom prompt"),
        "the custom option is offered: {text}"
    );
}

#[tokio::test]
async fn startup_changelog_records_without_showing_on_a_fresh_install() {
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode();
    let path = directory.path().join("CHANGELOG.md");
    std::fs::write(&path, "## 0.82.0 - 2026-01-03\nNewest entry\n").expect("changelog");
    let source = maho_core::changelog_source::ChangelogSource {
        id: "engine".into(),
        path: path.to_string_lossy().into_owned(),
        version: Some("0.82.0".into()),
        rewrite_links: false,
    };
    mode.load_startup_changelog_from(&source);
    mode.show_startup_notices_if_needed();
    // With no recorded version the install is fresh: record it, show nothing.
    assert_eq!(mode.changelog_seen("engine").as_deref(), Some("0.82.0"));
    assert!(
        !mode.render(80).join("\n").contains("What's New"),
        "a fresh install shows no notices"
    );
}

#[tokio::test]
async fn startup_header_mounts_the_welcome_content_with_a_tip_and_follows_the_toggle() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.mount_startup_header_at(0);
    let collapsed = mode.render(80).join("\n");
    let app = maho_core::config::app_command();
    assert!(!app.is_empty());
    assert!(
        collapsed.contains(app.as_str()),
        "the welcome logo names the app: {collapsed}"
    );
    assert!(
        collapsed.contains("can explain its own features"),
        "onboarding: {collapsed}"
    );
    assert!(
        collapsed.contains("to show full startup help and loaded resources"),
        "collapsed help: {collapsed}"
    );
    assert!(
        collapsed.contains("Tip:"),
        "the tip sibling renders: {collapsed}"
    );
    assert!(
        !mode.tips_history().is_empty(),
        "the shown tip is recorded in tipsHistory"
    );
    assert!(
        !collapsed.contains("to interrupt"),
        "the expanded instructions stay hidden: {collapsed}"
    );
    mode.set_tools_expanded(true);
    let expanded = mode.render(80).join("\n");
    assert!(
        expanded.contains("to interrupt"),
        "the expansion toggle swaps in the full instructions: {expanded}"
    );
    assert!(
        !expanded.contains("to show full startup help and loaded resources"),
        "the collapsed hint is replaced: {expanded}"
    );
}

#[test]
fn show_tips_setting_hides_and_restores_the_mounted_startup_tip() {
    use maho_interactive::interactive_extension_ui::UiRequest;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.mount_startup_header_at(0);
    let visible = mode.render(80).join("\n");
    assert!(visible.contains("Tip:"), "{visible}");
    let history = mode.tips_history();
    assert!(!history.is_empty(), "the startup tip is recorded");

    mode.handle_ui_request(UiRequest::SettingChanged(
        "tips".into(),
        serde_json::json!(false),
    ));
    let hidden = mode.render(80).join("\n");
    assert!(
        !hidden.contains("Tip:"),
        "hiding tips clears the mounted startup tip: {hidden}"
    );
    assert_eq!(
        mode.tips_history(),
        history,
        "hiding tips keeps the recorded tip history"
    );

    mode.handle_ui_request(UiRequest::SettingChanged(
        "tips".into(),
        serde_json::json!(true),
    ));
    let restored = mode.render(80).join("\n");
    assert!(
        restored.contains("Tip:"),
        "shown tips restore the mounted startup tip: {restored}"
    );
}

#[test]
fn show_tips_setting_hides_a_live_working_tip_without_caching_disabled() {
    use maho_interactive::interactive_extension_ui::UiRequest;
    use maho_tui::tui::Component;
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    // The settings menu stores the value before it tells the screen.
    let set_tips = |mode: &mut maho_interactive::interactive_mode::InteractiveMode, on: bool| {
        session
            .with_settings_manager_mut(|settings| settings.set_tips_enabled(on))
            .expect("store the tips setting");
        mode.handle_ui_request(UiRequest::SettingChanged(
            "tips".into(),
            serde_json::json!(on),
        ));
    };
    set_tips(&mut mode, false);
    mode.handle_event(&maho_agent::types::AgentEvent::AgentStart);
    let hidden = mode.render(80).join("\n");
    assert!(
        !hidden.contains("Tip:"),
        "disabled tips render no working tip: {hidden}"
    );
    assert!(
        mode.tips_history().is_empty(),
        "a disabled working tip is not recorded"
    );

    set_tips(&mut mode, true);
    let shown = mode.render(80).join("\n");
    assert!(
        shown.contains("Tip:"),
        "re-enabled tips resolve for the active turn: {shown}"
    );
    assert_eq!(mode.tips_history().len(), 1);

    set_tips(&mut mode, false);
    let hidden_again = mode.render(80).join("\n");
    assert!(
        !hidden_again.contains("Tip:"),
        "hiding mid-turn does not expose the cached tip: {hidden_again}"
    );
    assert_eq!(
        mode.tips_history().len(),
        1,
        "hiding mid-turn keeps the recorded tip"
    );
}

#[tokio::test]
async fn settings_menu_toggles_tips_and_persists_without_resetting_history() {
    use maho_tui::tui::Component;
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    mode.mount_startup_header_at(0);
    let history = mode.tips_history();
    assert!(!history.is_empty(), "the startup tip is recorded");
    let expected_history = serde_json::to_value(&history).expect("history json");

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        mode.submit("/settings", Default::default())
            .await
            .expect("settings");
        for width in [40, 80, 120] {
            mode.render(width);
        }
        for ch in "tips".chars() {
            mode.handle_input_at(&ch.to_string(), 0);
            mode.render(120);
        }
        // Enter cycles Show tips from true to false and sends SettingChanged.
        mode.handle_input_at("\r", 1);
        mode.drain_events();
        mode.render(120);
    })
    .await
    .expect("settings deadline");
    assert!(
        !session.with_settings_manager(|settings| settings.get_tips_enabled()),
        "the settings toggle persists tips=false"
    );
    mode.handle_input_at("\x1b", 2);
    let hidden = mode.render(80).join("\n");
    assert!(
        !hidden.contains("Tip:"),
        "the live startup tip hides after the settings toggle: {hidden}"
    );
    assert_eq!(
        session.with_settings_manager(|settings| settings.get_value("tipsHistory").cloned()),
        Some(expected_history.clone()),
        "toggling tips leaves tipsHistory untouched"
    );

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        mode.submit("/settings", Default::default())
            .await
            .expect("reopen settings");
        for width in [40, 80, 120] {
            mode.render(width);
        }
        for ch in "tips".chars() {
            mode.handle_input_at(&ch.to_string(), 0);
            mode.render(120);
        }
        // Enter cycles Show tips from false back to true.
        mode.handle_input_at("\r", 3);
        mode.drain_events();
        mode.render(120);
    })
    .await
    .expect("reopen deadline");
    assert!(
        session.with_settings_manager(|settings| settings.get_tips_enabled()),
        "the second toggle persists tips=true"
    );
    mode.handle_input_at("\x1b", 4);
    let restored = mode.render(80).join("\n");
    assert!(
        restored.contains("Tip:"),
        "the startup tip returns after enabling tips: {restored}"
    );
    assert_eq!(
        session.with_settings_manager(|settings| settings.get_value("tipsHistory").cloned()),
        Some(expected_history.clone()),
        "restoring tips preserves the recorded history"
    );
}

#[tokio::test]
async fn extension_header_replaces_the_built_in_header_and_restores_it() {
    use maho_ext_api::ExtensionUi;
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.mount_startup_header_at(0);
    assert!(
        mode.render(80)
            .join("\n")
            .contains("can explain its own features"),
        "the built-in header mounts first"
    );
    let ui = mode.extension_ui.clone();
    ui.set_header_factory(Some(std::sync::Arc::new(|_, _| {
        Box::new(maho_tui::components::text::Text::new("CUSTOM HEADER"))
    })))
    .expect("header factory");
    let with_custom = mode.render(80).join("\n");
    assert!(
        with_custom.contains("CUSTOM HEADER"),
        "the extension header renders: {with_custom}"
    );
    assert!(
        !with_custom.contains("can explain its own features"),
        "the built-in header is replaced: {with_custom}"
    );
    ui.set_header_factory(None).expect("header factory cleared");
    assert!(
        mode.render(80)
            .join("\n")
            .contains("can explain its own features"),
        "the built-in header is restored"
    );
}

#[tokio::test]
async fn replacement_commands_route_through_the_mounted_session_host() {
    use maho_interactive::interactive_session::{
        ForkOutcome, InteractiveSession, ReplacementOutcome, SessionFuture,
    };
    use std::sync::{Arc, Mutex};

    struct SpyHost {
        calls: Arc<Mutex<Vec<String>>>,
    }
    impl InteractiveSession for SpyHost {
        fn session_id(&self) -> Option<String> {
            None
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn cwd(&self) -> String {
            String::new()
        }
        fn is_reconnecting(&self) -> bool {
            false
        }
        fn is_fallback(&self) -> bool {
            false
        }
        fn remote_state(
            &self,
        ) -> Option<maho_interactive::interactive_host_runtime::RemoteSessionState> {
            None
        }
        fn subscribe_session_events(
            &self,
            _listener: maho_interactive::interactive_host_runtime::SessionEventListener,
        ) -> Option<maho_interactive::interactive_host_runtime::SessionSubscription> {
            None
        }
        fn request_remote_history(
            &self,
            _generation: u64,
            _sender: tokio::sync::mpsc::UnboundedSender<(
                u64,
                Result<Vec<serde_json::Value>, String>,
            )>,
        ) {
        }
        fn new_session(
            &self,
            _parent_session: Option<String>,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            let calls = self.calls.clone();
            Box::pin(async move {
                calls.lock().expect("calls").push("new_session".into());
                Ok(ReplacementOutcome::Replaced)
            })
        }
        fn switch_session(
            &self,
            path: String,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            let calls = self.calls.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .expect("calls")
                    .push(format!("switch_session:{path}"));
                Ok(ReplacementOutcome::Replaced)
            })
        }
        fn fork(
            &self,
            entry_id: String,
            include_entry: bool,
        ) -> SessionFuture<'_, Result<ForkOutcome, String>> {
            let calls = self.calls.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .expect("calls")
                    .push(format!("fork:{entry_id}:{include_entry}"));
                Ok(ForkOutcome {
                    outcome: ReplacementOutcome::Replaced,
                    editor_text: Some("selected".into()),
                })
            })
        }
        fn export_html(
            &self,
            output_path: Option<String>,
            theme_name: Option<String>,
        ) -> SessionFuture<'_, Result<Option<String>, String>> {
            let calls = self.calls.clone();
            Box::pin(async move {
                calls.lock().expect("calls").push(format!(
                    "export_html:{}:{}",
                    output_path.as_deref().unwrap_or(""),
                    theme_name.as_deref().unwrap_or("")
                ));
                Ok(output_path)
            })
        }
        fn dispose(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let (mut mode, _directory) = native_mode();
    let calls = Arc::new(Mutex::new(Vec::new()));
    mode.set_session_host(Arc::new(SpyHost {
        calls: calls.clone(),
    }));
    mode.submit("/new", Default::default()).await.expect("new");
    assert_eq!(
        calls.lock().expect("calls").as_slice(),
        ["new_session"],
        "the mounted host receives /new instead of the local session"
    );
    mode.submit(
        &maho_interactive::interactive_mode::internal_command("/fork entry-1"),
        Default::default(),
    )
    .await
    .expect("fork");
    assert_eq!(
        calls.lock().expect("calls").as_slice(),
        ["new_session", "fork:entry-1:false"],
        "the mounted host receives /fork"
    );
    assert_eq!(
        mode.editor.editor.get_text(),
        "selected",
        "the host fork's selected text prefills the editor"
    );
    mode.submit("/export remote.html", Default::default())
        .await
        .expect("remote export");
    assert_eq!(
        calls.lock().expect("calls").last().map(String::as_str),
        Some("export_html:remote.html:dark")
    );
}

#[tokio::test]
async fn mounted_host_session_events_flow_into_the_mode() {
    use maho_interactive::interactive_host_runtime::SessionEventListener;
    use maho_interactive::interactive_session::{
        ForkOutcome, InteractiveSession, ReplacementOutcome, SessionFuture,
    };
    use maho_tui::tui::Component;
    use std::sync::{Arc, Mutex};

    struct BridgeHost {
        listener: Arc<Mutex<Option<SessionEventListener>>>,
    }
    impl InteractiveSession for BridgeHost {
        fn session_id(&self) -> Option<String> {
            None
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn cwd(&self) -> String {
            String::new()
        }
        fn is_reconnecting(&self) -> bool {
            false
        }
        fn is_fallback(&self) -> bool {
            false
        }
        fn remote_state(
            &self,
        ) -> Option<maho_interactive::interactive_host_runtime::RemoteSessionState> {
            None
        }
        fn subscribe_session_events(
            &self,
            listener: SessionEventListener,
        ) -> Option<maho_interactive::interactive_host_runtime::SessionSubscription> {
            *self
                .listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(listener);
            None
        }
        fn request_remote_history(
            &self,
            _generation: u64,
            _sender: tokio::sync::mpsc::UnboundedSender<(
                u64,
                Result<Vec<serde_json::Value>, String>,
            )>,
        ) {
        }
        fn new_session(
            &self,
            _parent_session: Option<String>,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn switch_session(
            &self,
            _session_path: String,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn fork(
            &self,
            _entry_id: String,
            _include_entry: bool,
        ) -> SessionFuture<'_, Result<ForkOutcome, String>> {
            Box::pin(async {
                Ok(ForkOutcome {
                    outcome: ReplacementOutcome::Cancelled,
                    editor_text: None,
                })
            })
        }
        fn dispose(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let (mut mode, _directory) = native_mode();
    let listener = Arc::new(Mutex::new(None));
    mode.set_session_host(Arc::new(BridgeHost {
        listener: listener.clone(),
    }));
    let emit = listener
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .expect("the mode subscribed its event bridge");
    emit(&maho_ext_api::AgentSessionEvent::ContinuationError {
        error_message: "remote-bridge-error".into(),
    });
    assert!(
        mode.render(80).join("\n").contains("remote-bridge-error"),
        "the mounted host's session events drive the mode"
    );
}

#[tokio::test]
async fn manual_compact_runs_without_blocking_the_loop() {
    use maho_interactive::interactive_host_runtime::SessionEventListener;
    use maho_interactive::interactive_session::{
        ForkOutcome, InteractiveSession, ReplacementOutcome, SessionFuture,
    };
    use maho_tui::tui::Component;
    use std::sync::{Arc, Mutex};

    /// A host whose `compact` parks until `gate` is released, like a summarization request in flight.
    struct HeldCompactHost {
        listener: Arc<Mutex<Option<SessionEventListener>>>,
        gate: tokio::sync::watch::Receiver<bool>,
    }
    impl InteractiveSession for HeldCompactHost {
        fn session_id(&self) -> Option<String> {
            None
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn cwd(&self) -> String {
            String::new()
        }
        fn is_reconnecting(&self) -> bool {
            false
        }
        fn is_fallback(&self) -> bool {
            false
        }
        fn remote_state(
            &self,
        ) -> Option<maho_interactive::interactive_host_runtime::RemoteSessionState> {
            None
        }
        fn subscribe_session_events(
            &self,
            listener: SessionEventListener,
        ) -> Option<maho_interactive::interactive_host_runtime::SessionSubscription> {
            *self
                .listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(listener);
            None
        }
        fn request_remote_history(
            &self,
            _generation: u64,
            _sender: tokio::sync::mpsc::UnboundedSender<(
                u64,
                Result<Vec<serde_json::Value>, String>,
            )>,
        ) {
        }
        fn compact(&self, _instructions: Option<String>) -> SessionFuture<'_, Result<(), String>> {
            let mut gate = self.gate.clone();
            Box::pin(async move {
                let _ = gate.wait_for(|released| *released).await;
                Ok(())
            })
        }
        fn new_session(
            &self,
            _parent_session: Option<String>,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn switch_session(
            &self,
            _session_path: String,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn fork(
            &self,
            _entry_id: String,
            _include_entry: bool,
        ) -> SessionFuture<'_, Result<ForkOutcome, String>> {
            Box::pin(async {
                Ok(ForkOutcome {
                    outcome: ReplacementOutcome::Cancelled,
                    editor_text: None,
                })
            })
        }
        fn dispose(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let (mut mode, _directory) = native_mode_with_session(None, |cwd| {
        let mut manager = maho_core::session_manager::SessionManager::in_memory(cwd, None, None);
        manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"first"}],"timestamp":0}));
        manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"second"}],"timestamp":0}));
        manager
    });
    let listener = Arc::new(Mutex::new(None));
    let (release, gate) = tokio::sync::watch::channel(false);
    mode.set_session_host(Arc::new(HeldCompactHost {
        listener: listener.clone(),
        gate,
    }));
    let (wake_tx, mut wake) = tokio::sync::mpsc::unbounded_channel();
    let waker = std::task::Waker::from(Arc::new(TurnWaker { wake: wake_tx }));
    mode.enqueue_submission("/compact", None);
    // The loop step returns while the compaction is held; before the fix it awaited it inline.
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        mode.pump_turn_with(&waker),
    )
    .await
    .expect("/compact must not block the loop step");
    assert!(
        mode.has_pending_compaction(),
        "the compaction is in flight, driven by later loop steps"
    );
    let emit = listener
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .expect("the mode subscribed its event bridge");
    emit(&maho_ext_api::AgentSessionEvent::CompactionStart {
        reason: maho_ext_api::CompactionReason::Manual,
        request_id: None,
    });
    mode.pump_turn_with(&waker).await;
    assert!(
        mode.render(80).join("\n").contains("Compacting context..."),
        "the live frame shows compaction progress while it runs"
    );
    mode.handle_input("typed");
    assert_eq!(
        mode.editor.editor.get_text(),
        "typed",
        "input is still consumed while compaction runs"
    );
    let _ = release.send(true);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            mode.pump_turn_with(&waker).await;
            if !mode.has_pending_compaction() {
                return;
            }
            let _ = wake.recv().await;
        }
    })
    .await
    .expect("the released compaction settles");
}

#[tokio::test]
async fn mounted_host_publishes_authoritative_remote_history_without_local_fallback() {
    use maho_interactive::interactive_host_runtime::{SessionEventListener, SessionSubscription};
    use maho_interactive::interactive_session::{
        ForkOutcome, InteractiveSession, ReplacementOutcome, SessionFuture,
    };
    use maho_tui::tui::Component;
    use std::sync::{Arc, Mutex};

    struct HistoryHost {
        listener: Arc<Mutex<Option<SessionEventListener>>>,
        generation: Arc<Mutex<Option<u64>>>,
        sender: HistorySender,
    }
    impl InteractiveSession for HistoryHost {
        fn session_id(&self) -> Option<String> {
            None
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn cwd(&self) -> String {
            String::new()
        }
        fn is_reconnecting(&self) -> bool {
            false
        }
        fn is_fallback(&self) -> bool {
            false
        }
        fn remote_state(
            &self,
        ) -> Option<maho_interactive::interactive_host_runtime::RemoteSessionState> {
            None
        }
        fn subscribe_session_events(
            &self,
            listener: SessionEventListener,
        ) -> Option<SessionSubscription> {
            *self
                .listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(listener);
            None
        }
        fn request_remote_history(
            &self,
            generation: u64,
            sender: tokio::sync::mpsc::UnboundedSender<(
                u64,
                Result<Vec<serde_json::Value>, String>,
            )>,
        ) {
            *self
                .generation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(generation);
            *self
                .sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sender);
        }
        fn new_session(
            &self,
            _parent_session: Option<String>,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Replaced) })
        }
        fn switch_session(
            &self,
            _session_path: String,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Replaced) })
        }
        fn fork(
            &self,
            _entry_id: String,
            _include_entry: bool,
        ) -> SessionFuture<'_, Result<ForkOutcome, String>> {
            Box::pin(async {
                Ok(ForkOutcome {
                    outcome: ReplacementOutcome::Replaced,
                    editor_text: None,
                })
            })
        }
        fn dispose(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    type HostParts = (
        Arc<HistoryHost>,
        HistorySender,
        Arc<Mutex<Option<u64>>>,
        Arc<Mutex<Option<SessionEventListener>>>,
    );
    fn host() -> HostParts {
        let host = Arc::new(HistoryHost {
            listener: Arc::new(Mutex::new(None)),
            generation: Arc::new(Mutex::new(None)),
            sender: Arc::new(Mutex::new(None)),
        });
        (
            host.clone(),
            host.sender.clone(),
            host.generation.clone(),
            host.listener.clone(),
        )
    }

    let (mut mode, _directory) = native_mode_with_session(None, |cwd| {
        let mut manager = maho_core::session_manager::SessionManager::in_memory(cwd, None, None);
        manager.append_message(serde_json::json!({"role":"user","content":[{"type":"text","text":"local-only"}],"timestamp":0}));
        manager
    });
    let (host, sender, generation, _listener) = host();
    mode.set_session_host(host);
    mode.rebuild_history();
    assert!(
        !mode.render(80).join("\n").contains("local-only"),
        "a mounted host never falls back to the local session"
    );
    let generation = generation
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .expect("the mount requested history");
    sender.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().expect("the mount kept the sender").send((generation, Ok(vec![serde_json::json!({"role":"user","content":[{"type":"text","text":"remote-history"}],"timestamp":0})]))).expect("send history");
    mode.drain_events();
    let rendered = mode.render(80).join("\n");
    eprintln!(
        "RP2_OWNER {}",
        serde_json::json!({"tag": "remote", "argv": maho_support::args_lossy().collect::<Vec<_>>(), "exe": std::env::current_exe().expect("current test executable"), "data": {"generation":generation,"remote":rendered.matches("remote-history").count(),"local":rendered.matches("local-only").count()}})
    );
    assert!(
        rendered.contains("remote-history"),
        "the published snapshot rebuilds the transcript: {rendered}"
    );
    assert!(
        !rendered.contains("local-only"),
        "the local session is not mixed in"
    );
}

#[tokio::test]
async fn stale_history_fetch_completion_is_discarded() {
    use maho_interactive::interactive_host_runtime::{SessionEventListener, SessionSubscription};
    use maho_interactive::interactive_session::{
        ForkOutcome, InteractiveSession, ReplacementOutcome, SessionFuture,
    };
    use maho_tui::tui::Component;
    use std::sync::{Arc, Mutex};

    struct StaleHost {
        generation: Arc<Mutex<Option<u64>>>,
        sender: HistorySender,
    }
    impl InteractiveSession for StaleHost {
        fn session_id(&self) -> Option<String> {
            None
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn cwd(&self) -> String {
            String::new()
        }
        fn is_reconnecting(&self) -> bool {
            false
        }
        fn is_fallback(&self) -> bool {
            false
        }
        fn remote_state(
            &self,
        ) -> Option<maho_interactive::interactive_host_runtime::RemoteSessionState> {
            None
        }
        fn subscribe_session_events(
            &self,
            _listener: SessionEventListener,
        ) -> Option<SessionSubscription> {
            None
        }
        fn request_remote_history(
            &self,
            generation: u64,
            sender: tokio::sync::mpsc::UnboundedSender<(
                u64,
                Result<Vec<serde_json::Value>, String>,
            )>,
        ) {
            *self
                .generation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(generation);
            *self
                .sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sender);
        }
        fn new_session(
            &self,
            _parent_session: Option<String>,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Replaced) })
        }
        fn switch_session(
            &self,
            _session_path: String,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Replaced) })
        }
        fn fork(
            &self,
            _entry_id: String,
            _include_entry: bool,
        ) -> SessionFuture<'_, Result<ForkOutcome, String>> {
            Box::pin(async {
                Ok(ForkOutcome {
                    outcome: ReplacementOutcome::Replaced,
                    editor_text: None,
                })
            })
        }
        fn dispose(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let (mut mode, _directory) = native_mode();
    let generation = Arc::new(Mutex::new(None));
    let sender = Arc::new(Mutex::new(None));
    mode.set_session_host(Arc::new(StaleHost {
        generation: generation.clone(),
        sender: sender.clone(),
    }));
    let first = generation
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .expect("first request");
    mode.submit("/new", Default::default())
        .await
        .expect("replacement");
    let second = generation
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .expect("replacement request");
    assert!(second > first, "a replacement bumps the generation");
    sender.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().expect("sender").send((first, Ok(vec![serde_json::json!({"role":"user","content":[{"type":"text","text":"stale-history"}],"timestamp":0})]))).expect("send stale");
    mode.drain_events();
    assert!(
        !mode.render(80).join("\n").contains("stale-history"),
        "a completion for a superseded generation is discarded"
    );
}

#[tokio::test]
async fn remote_live_event_during_history_fetch_is_still_applied() {
    use maho_interactive::interactive_host_runtime::{SessionEventListener, SessionSubscription};
    use maho_interactive::interactive_session::{
        ForkOutcome, InteractiveSession, ReplacementOutcome, SessionFuture,
    };
    use maho_tui::tui::Component;
    use std::sync::{Arc, Mutex};

    struct LiveHost {
        listener: Arc<Mutex<Option<SessionEventListener>>>,
        generation: Arc<Mutex<Option<u64>>>,
        sender: HistorySender,
    }
    impl InteractiveSession for LiveHost {
        fn session_id(&self) -> Option<String> {
            None
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn cwd(&self) -> String {
            String::new()
        }
        fn is_reconnecting(&self) -> bool {
            false
        }
        fn is_fallback(&self) -> bool {
            false
        }
        fn remote_state(
            &self,
        ) -> Option<maho_interactive::interactive_host_runtime::RemoteSessionState> {
            None
        }
        fn subscribe_session_events(
            &self,
            listener: SessionEventListener,
        ) -> Option<SessionSubscription> {
            *self
                .listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(listener);
            None
        }
        fn request_remote_history(
            &self,
            generation: u64,
            sender: tokio::sync::mpsc::UnboundedSender<(
                u64,
                Result<Vec<serde_json::Value>, String>,
            )>,
        ) {
            *self
                .generation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(generation);
            *self
                .sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sender);
        }
        fn new_session(
            &self,
            _parent_session: Option<String>,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn switch_session(
            &self,
            _session_path: String,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn fork(
            &self,
            _entry_id: String,
            _include_entry: bool,
        ) -> SessionFuture<'_, Result<ForkOutcome, String>> {
            Box::pin(async {
                Ok(ForkOutcome {
                    outcome: ReplacementOutcome::Cancelled,
                    editor_text: None,
                })
            })
        }
        fn dispose(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let (mut mode, _directory) = native_mode();
    let listener = Arc::new(Mutex::new(None));
    let generation = Arc::new(Mutex::new(None));
    let sender = Arc::new(Mutex::new(None));
    mode.set_session_host(Arc::new(LiveHost {
        listener: listener.clone(),
        generation: generation.clone(),
        sender: sender.clone(),
    }));
    let emit = listener
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .expect("bridge subscribed");
    emit(&maho_ext_api::AgentSessionEvent::ContinuationError {
        error_message: "live-during-fetch".into(),
    });
    let generation = generation
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .expect("request");
    sender.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().expect("sender").send((generation, Ok(vec![serde_json::json!({"role":"user","content":[{"type":"text","text":"remote-history"}],"timestamp":0})]))).expect("send history");
    mode.drain_events();
    let rendered = mode.render(80).join("\n");
    assert!(
        rendered.contains("remote-history"),
        "the snapshot is published: {rendered}"
    );
    assert!(
        rendered.contains("live-during-fetch"),
        "a live event buffered during the fetch is applied after the snapshot: {rendered}"
    );
}

#[tokio::test]
async fn mounting_a_host_disables_local_event_delivery() {
    use maho_interactive::interactive_host_runtime::{SessionEventListener, SessionSubscription};
    use maho_interactive::interactive_session::{
        ForkOutcome, InteractiveSession, ReplacementOutcome, SessionFuture,
    };
    use std::sync::Arc;

    struct GateHost;
    impl InteractiveSession for GateHost {
        fn session_id(&self) -> Option<String> {
            None
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn cwd(&self) -> String {
            String::new()
        }
        fn is_reconnecting(&self) -> bool {
            false
        }
        fn is_fallback(&self) -> bool {
            false
        }
        fn remote_state(
            &self,
        ) -> Option<maho_interactive::interactive_host_runtime::RemoteSessionState> {
            None
        }
        fn subscribe_session_events(
            &self,
            _listener: SessionEventListener,
        ) -> Option<SessionSubscription> {
            None
        }
        fn request_remote_history(
            &self,
            _generation: u64,
            _sender: tokio::sync::mpsc::UnboundedSender<(
                u64,
                Result<Vec<serde_json::Value>, String>,
            )>,
        ) {
        }
        fn new_session(
            &self,
            _parent_session: Option<String>,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn switch_session(
            &self,
            _session_path: String,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn fork(
            &self,
            _entry_id: String,
            _include_entry: bool,
        ) -> SessionFuture<'_, Result<ForkOutcome, String>> {
            Box::pin(async {
                Ok(ForkOutcome {
                    outcome: ReplacementOutcome::Cancelled,
                    editor_text: None,
                })
            })
        }
        fn dispose(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let (mut mode, _directory) = native_mode();
    assert!(
        mode.local_events_enabled(),
        "before mounting, the local session drives the view"
    );
    mode.set_session_host(Arc::new(GateHost));
    assert!(
        !mode.local_events_enabled(),
        "a mounted host suppresses local session events"
    );
}

#[tokio::test]
async fn mirrored_remote_state_drives_the_mode_reads() {
    use maho_interactive::interactive_host_runtime::{
        RemoteSessionState, SessionEventListener, SessionSubscription,
    };
    use maho_interactive::interactive_session::{
        ForkOutcome, InteractiveSession, ReplacementOutcome, SessionFuture,
    };
    use maho_tui::tui::Component;
    use std::sync::Arc;

    struct StateHost;
    impl InteractiveSession for StateHost {
        fn session_id(&self) -> Option<String> {
            None
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn cwd(&self) -> String {
            String::new()
        }
        fn is_reconnecting(&self) -> bool {
            false
        }
        fn is_fallback(&self) -> bool {
            false
        }
        fn remote_state(&self) -> Option<RemoteSessionState> {
            Some(RemoteSessionState {
                cwd: Some("/remote/cwd".into()),
                session_name: Some("remote-name".into()),
                is_streaming: true,
                auto_compaction_enabled: true,
                ..Default::default()
            })
        }
        fn subscribe_session_events(
            &self,
            _listener: SessionEventListener,
        ) -> Option<SessionSubscription> {
            None
        }
        fn request_remote_history(
            &self,
            _generation: u64,
            _sender: tokio::sync::mpsc::UnboundedSender<(
                u64,
                Result<Vec<serde_json::Value>, String>,
            )>,
        ) {
        }
        fn new_session(
            &self,
            _parent_session: Option<String>,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn switch_session(
            &self,
            _session_path: String,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn fork(
            &self,
            _entry_id: String,
            _include_entry: bool,
        ) -> SessionFuture<'_, Result<ForkOutcome, String>> {
            Box::pin(async {
                Ok(ForkOutcome {
                    outcome: ReplacementOutcome::Cancelled,
                    editor_text: None,
                })
            })
        }
        fn dispose(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let (mut mode, _directory) = native_mode();
    mode.set_session_host(Arc::new(StateHost));
    mode.submit("/session", Default::default())
        .await
        .expect("session info");
    let rendered = mode.render(80).join("\n");
    assert!(
        rendered.contains("remote-name"),
        "the mirrored session name drives the read: {rendered}"
    );
}

#[tokio::test]
async fn turn_and_session_mutations_route_to_the_mounted_host() {
    use maho_interactive::interactive_host_runtime::{
        RemoteSessionState, SessionEventListener, SessionSubscription,
    };
    use maho_interactive::interactive_session::{
        ForkOutcome, InteractiveSession, ReplacementOutcome, SessionFuture,
    };
    use std::sync::{Arc, Mutex};

    struct RecordingHost {
        calls: Arc<Mutex<Vec<String>>>,
    }
    impl InteractiveSession for RecordingHost {
        fn session_id(&self) -> Option<String> {
            None
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn cwd(&self) -> String {
            String::new()
        }
        fn is_reconnecting(&self) -> bool {
            false
        }
        fn is_fallback(&self) -> bool {
            false
        }
        fn remote_state(&self) -> Option<RemoteSessionState> {
            Some(RemoteSessionState::default())
        }
        fn subscribe_session_events(
            &self,
            _listener: SessionEventListener,
        ) -> Option<SessionSubscription> {
            None
        }
        fn request_remote_history(
            &self,
            _generation: u64,
            _sender: tokio::sync::mpsc::UnboundedSender<(
                u64,
                Result<Vec<serde_json::Value>, String>,
            )>,
        ) {
        }
        fn request_remote_models(
            &self,
            _generation: u64,
            _sender: tokio::sync::mpsc::UnboundedSender<(
                u64,
                Result<Vec<serde_json::Value>, String>,
            )>,
        ) {
        }
        fn request_remote_stats(
            &self,
            _generation: u64,
            _sender: tokio::sync::mpsc::UnboundedSender<(u64, Result<serde_json::Value, String>)>,
        ) {
        }
        fn prompt(
            &self,
            _message: String,
            _options: maho_core::agent_session::PromptOptions,
        ) -> SessionFuture<'_, Result<maho_core::agent_session::PromptDisposition, String>>
        {
            let calls = self.calls.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("prompt".into());
                Ok(maho_core::agent_session::PromptDisposition::Started)
            })
        }
        fn abort(&self) -> SessionFuture<'_, Result<(), String>> {
            let calls = self.calls.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("abort".into());
                Ok(())
            })
        }
        fn steer(&self, _text: String) -> SessionFuture<'_, Result<(), String>> {
            let calls = self.calls.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("steer".into());
                Ok(())
            })
        }
        fn follow_up(&self, _text: String) -> SessionFuture<'_, Result<(), String>> {
            let calls = self.calls.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("follow_up".into());
                Ok(())
            })
        }
        fn compact(&self, _instructions: Option<String>) -> SessionFuture<'_, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn navigate_tree(
            &self,
            _entry_id: String,
            _options: maho_core::agent_session::TreeNavigationOptions,
        ) -> SessionFuture<'_, Result<maho_core::agent_session::AssistantEditResult, String>>
        {
            Box::pin(async { Ok(maho_core::agent_session::AssistantEditResult::default()) })
        }
        fn edit_assistant_message(
            &self,
            _entry_id: String,
            _text: String,
            _options: maho_core::agent_session::TreeNavigationOptions,
        ) -> SessionFuture<'_, Result<maho_core::agent_session::AssistantEditResult, String>>
        {
            Box::pin(async { Ok(maho_core::agent_session::AssistantEditResult::default()) })
        }
        fn reload(&self) -> SessionFuture<'_, Result<maho_ext_api::ReloadVetoDecision, String>> {
            Box::pin(async { Ok(maho_ext_api::ReloadVetoDecision::default()) })
        }
        fn execute_bash(
            &self,
            _command: String,
            _exclude_from_context: bool,
        ) -> SessionFuture<'_, Result<serde_json::Value, String>> {
            Box::pin(async { Ok(serde_json::json!({})) })
        }
        fn set_model(
            &self,
            _provider: String,
            _id: String,
        ) -> SessionFuture<'_, Result<(), String>> {
            let calls = self.calls.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("set_model".into());
                Ok(())
            })
        }
        fn set_session_name(&self, _name: String) -> SessionFuture<'_, Result<(), String>> {
            let calls = self.calls.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("set_session_name".into());
                Ok(())
            })
        }
        fn set_session_thinking_level(
            &self,
            _level: String,
        ) -> SessionFuture<'_, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn cycle_thinking_level(&self) -> SessionFuture<'_, Result<Option<String>, String>> {
            Box::pin(async { Ok(None) })
        }
        fn cycle_model(&self, _forward: bool) -> SessionFuture<'_, Result<Option<String>, String>> {
            Box::pin(async { Ok(None) })
        }
        fn export_jsonl(
            &self,
            _output_path: Option<String>,
        ) -> SessionFuture<'_, Result<Option<String>, String>> {
            Box::pin(async { Ok(None) })
        }
        fn new_session(
            &self,
            _parent_session: Option<String>,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn switch_session(
            &self,
            _session_path: String,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn fork(
            &self,
            _entry_id: String,
            _include_entry: bool,
        ) -> SessionFuture<'_, Result<ForkOutcome, String>> {
            Box::pin(async {
                Ok(ForkOutcome {
                    outcome: ReplacementOutcome::Cancelled,
                    editor_text: None,
                })
            })
        }
        fn dispose(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let (mut mode, _directory) = native_mode();
    let calls = Arc::new(Mutex::new(Vec::new()));
    mode.set_session_host(Arc::new(RecordingHost {
        calls: calls.clone(),
    }));
    mode.submit("hello there", Default::default())
        .await
        .expect("prompt");
    mode.abort().await;
    mode.steer("steer text").await.expect("steer");
    mode.follow_up("follow text").await.expect("follow_up");
    mode.submit("/rename renamed", Default::default())
        .await
        .expect("rename");
    let recorded = calls
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(
        recorded.iter().any(|call| call == "prompt"),
        "prompt routes to the host: {recorded:?}"
    );
    assert!(
        recorded.iter().any(|call| call == "abort"),
        "abort routes to the host: {recorded:?}"
    );
    assert!(
        recorded.iter().any(|call| call == "steer"),
        "steer routes to the host: {recorded:?}"
    );
    assert!(
        recorded.iter().any(|call| call == "follow_up"),
        "follow_up routes to the host: {recorded:?}"
    );
    assert!(
        recorded.iter().any(|call| call == "set_session_name"),
        "/rename routes to the host: {recorded:?}"
    );
}

// ---- task-1 real-loop dispatch (GAP-1) --------------------------------------------------------

/// A waker that hands a token to a channel on every wake, so an event-driven driver re-polls the
/// turn exactly when the in-flight turn or abort future makes progress (no fixed sleeps, no
/// state-polling spin).
struct TurnWaker {
    wake: tokio::sync::mpsc::UnboundedSender<()>,
}
impl std::task::Wake for TurnWaker {
    fn wake(self: std::sync::Arc<Self>) {
        let _ = self.wake.send(());
    }
    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        let _ = self.wake.send(());
    }
}

/// A mode whose faux provider parks on the first streamed chunk until `gate` is released: the turn
/// reaches `AgentStart` and then blocks, so a test can observe the live frame and steer/abort while
/// the turn is genuinely in flight. `entered` flips once the provider is parked, and `wake`/`wake_tx`
/// carry the turn's wakeups to the causal driver.
struct GatedMode {
    mode: maho_interactive::interactive_mode::InteractiveMode,
    session: std::sync::Arc<maho_core::agent_session::AgentSession>,
    gate: tokio::sync::watch::Sender<bool>,
    wake: tokio::sync::mpsc::UnboundedReceiver<()>,
    wake_tx: tokio::sync::mpsc::UnboundedSender<()>,
    entered: std::sync::Arc<std::sync::atomic::AtomicBool>,
    _directory: tempfile::TempDir,
}

fn gated_native_mode() -> GatedMode {
    gated_native_mode_with(|cwd| {
        maho_core::session_manager::SessionManager::in_memory(cwd, None, None)
    })
}

/// `gated_native_mode` over the session `session_manager` opens.
fn gated_native_mode_with(
    session_manager: impl FnOnce(&str) -> maho_core::session_manager::SessionManager,
) -> GatedMode {
    use maho_ai::providers::faux::{
        FauxAssistantMessageOptions, RegisterFauxProviderOptions, faux_assistant_message,
        faux_provider, faux_streams,
    };
    use maho_core::agent_session::{AgentSession, AgentSessionConfig};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    let directory = tempfile::tempdir().expect("directory");
    let cwd = directory.path().to_string_lossy().into_owned();
    let (gate, gate_rx) = tokio::sync::watch::channel(false);
    let entered = Arc::new(AtomicBool::new(false));
    let (wake_tx, wake) = tokio::sync::mpsc::unbounded_channel();
    let hook_entered = entered.clone();
    let hook_gate = gate_rx.clone();
    let hook_wake = wake_tx.clone();
    let provider = faux_provider(RegisterFauxProviderOptions {
        api: Some("faux".into()),
        tokens_per_second: Some(0.0),
        scheduler_hook: Some(Arc::new(move || {
            let entered = hook_entered.clone();
            let mut rx = hook_gate.clone();
            let wake = hook_wake.clone();
            Box::pin(async move {
                entered.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = wake.send(());
                let _ = rx.wait_for(|released| *released).await;
            })
        })),
        ..Default::default()
    })
    .expect("valid faux provider");
    let model = provider.get_model(Some("faux-1")).expect("model");
    provider.set_responses(vec![
        faux_assistant_message(
            "hello",
            FauxAssistantMessageOptions {
                timestamp: Some(0),
                ..Default::default()
            },
        )
        .into(),
        faux_assistant_message(
            "steered-reply",
            FauxAssistantMessageOptions {
                timestamp: Some(0),
                ..Default::default()
            },
        )
        .into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let stream_fn: maho_agent::types::StreamFn = Arc::new(move |model, context, options| {
        let mut context = context.clone();
        context.system_prompt = context.system_prompt.filter(|prompt| !prompt.is_empty());
        streams.stream_simple(model, &context, options.map(|options| options.simple))
    });
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(directory.path().join("models.json")),
            auth_path: Some(directory.path().join("auth.json")),
            providers: Some(vec![provider.provider.clone()]),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let session = Arc::new(
        AgentSession::new(AgentSessionConfig {
            agent: maho_agent::Agent::new(maho_agent::AgentOptions {
                initial_state: Some(maho_agent::agent::PartialAgentState {
                    model: Some(model),
                    ..Default::default()
                }),
                stream_fn: Some(stream_fn),
                ..Default::default()
            }),
            session_manager: session_manager(&cwd),
            settings_manager: maho_core::settings_manager::SettingsManager::from_storage(
                Box::new(maho_core::settings_manager::InMemorySettingsStorage::default()),
                false,
            ),
            cwd: cwd.clone(),
            agent_dir: Some(cwd),
            fallback_now: Some(Arc::new(|| 0.0)),
            retry_random: Some(Arc::new(|| 0.5)),
            scoped_models: Vec::new(),
            favorite_models: Vec::new(),
            flag_values: Default::default(),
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
            auto_title_sessions: Some(false),
        })
        .expect("session"),
    );
    let mode = maho_interactive::interactive_mode::InteractiveMode::new(
        session.clone(),
        maho_interactive::theme::Theme::builtin(
            "dark",
            maho_interactive::theme::ColorMode::Truecolor,
        )
        .expect("theme"),
        std::rc::Rc::new(EditorHost),
    );
    GatedMode {
        mode,
        session,
        gate,
        wake,
        wake_tx,
        entered,
        _directory: directory,
    }
}

/// Capture the session's exact event stream while the mode drives the turn.
fn capture_session_events(
    session: &std::sync::Arc<maho_core::agent_session::AgentSession>,
) -> (
    std::sync::Arc<std::sync::Mutex<Vec<maho_ext_api::AgentSessionEvent>>>,
    maho_core::agent_session::AgentSessionSubscription,
) {
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = events.clone();
    let subscription = session.subscribe(std::sync::Arc::new(move |event| {
        sink.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.clone())
    }));
    (events, subscription)
}

fn is_terminal_session_event(event: &maho_ext_api::AgentSessionEvent) -> bool {
    matches!(
        event,
        maho_ext_api::AgentSessionEvent::AgentSettled
            | maho_ext_api::AgentSessionEvent::AgentIdle
            | maho_ext_api::AgentSessionEvent::SessionAbort { .. }
    ) || matches!(
        event,
        maho_ext_api::AgentSessionEvent::AgentEnd { .. }
            | maho_ext_api::AgentSessionEvent::Agent(
                maho_agent::types::AgentEvent::AgentEnd { .. }
            )
    )
}

fn abort_count(events: &std::sync::Mutex<Vec<maho_ext_api::AgentSessionEvent>>) -> usize {
    events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|event| matches!(event, maho_ext_api::AgentSessionEvent::SessionAbort { .. }))
        .count()
}

fn has_settled(events: &std::sync::Mutex<Vec<maho_ext_api::AgentSessionEvent>>) -> bool {
    events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|event| matches!(event, maho_ext_api::AgentSessionEvent::AgentSettled))
}

fn has_agent_start(events: &std::sync::Mutex<Vec<maho_ext_api::AgentSessionEvent>>) -> bool {
    events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|event| {
            matches!(
                event,
                maho_ext_api::AgentSessionEvent::Agent(maho_agent::types::AgentEvent::AgentStart)
            )
        })
}

/// The causal waker over `gated`'s wake channel.
fn turn_waker(gated: &GatedMode) -> std::task::Waker {
    std::task::Waker::from(std::sync::Arc::new(TurnWaker {
        wake: gated.wake_tx.clone(),
    }))
}

/// Drive the production loop causally: poll once, then re-poll only when the in-flight turn or
/// abort future wakes (each wake is one token on `gated.wake`), until `predicate` holds. Bounded; a
/// hang fails rather than passing by luck. The caller subscribes to the session event stream before
/// the trigger, so the terminal event is captured, never inferred from polling mode state.
async fn pump_until(gated: &mut GatedMode, predicate: impl Fn(&GatedMode) -> bool) {
    let waker = turn_waker(gated);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            gated.mode.pump_turn_with(&waker).await;
            // The production loop polls a newly started turn only after paint.
            gated.mode.poll_after_paint(&waker);
            if predicate(gated) {
                return;
            }
            let _ = gated.wake.recv().await;
        }
    })
    .await
    .expect("the loop reaches the expected state before the bounded timeout");
}

#[tokio::test]
async fn real_loop_renders_live_frame_before_held_delta_then_completes() {
    use maho_tui::tui::Component;
    let mut gated = gated_native_mode();
    let (events, _subscription) = capture_session_events(&gated.session);
    gated.mode.handle_input("hi");
    gated.mode.handle_input("\r");
    pump_until(&mut gated, |gated| {
        gated.entered.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    assert!(
        gated.mode.has_pending_turn(),
        "the entered prompt starts a turn"
    );
    assert!(!gated.mode.agent_idle, "the turn is in flight");
    assert!(
        gated.mode.working_frame(0.0).is_some(),
        "the live frame shows the working row while the provider holds"
    );
    assert!(
        has_agent_start(&events),
        "the provider-held run started before the delta"
    );
    let frame = gated.mode.render(80).join("\n");
    assert!(
        !frame.contains("hello"),
        "no reply before the held delta is released: {frame}"
    );
    let _ = gated.gate.send(true);
    pump_until(&mut gated, |gated| !gated.mode.has_pending_turn()).await;
    assert!(gated.mode.agent_idle, "the turn reaches its terminal event");
    assert!(
        gated.mode.working_frame(0.0).is_none(),
        "the working row is cleared"
    );
    let frame = gated.mode.render(80).join("\n");
    assert!(
        frame.contains("hello"),
        "the reply is rendered after the delta: {frame}"
    );
    let captured = events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(
        captured.last().is_some_and(is_terminal_session_event),
        "exact terminal event: {captured:?}"
    );
    assert!(has_settled(&events), "the run settled: {captured:?}");
    assert_eq!(abort_count(&events), 0, "a completed turn is not an abort");
}

#[tokio::test]
async fn real_loop_keeps_keyword_glow_until_the_keyword_turn_ends() {
    use maho_tui::tui::Component;
    maho_interactive::components::neon_border::register_glow_keywords(&["spk"]);
    let mut gated = gated_native_mode();
    let heavy_borders = |gated: &mut GatedMode| {
        gated
            .mode
            .render(80)
            .iter()
            .filter(|line| maho_tui::utils::strip_terminal_sequences(line).starts_with('━'))
            .count()
    };
    gated.mode.handle_input("spk hi");
    assert_eq!(
        heavy_borders(&mut gated),
        2,
        "typing a glow keyword lights the editor border"
    );
    gated.mode.handle_input("\r");
    pump_until(&mut gated, |gated| {
        gated.entered.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    assert!(
        gated.mode.editor.editor.get_text().is_empty(),
        "the submitted draft left the editor"
    );
    assert_eq!(
        heavy_borders(&mut gated),
        2,
        "the glow stays while the keyword turn runs"
    );
    let _ = gated.gate.send(true);
    pump_until(&mut gated, |gated| !gated.mode.has_pending_turn()).await;
    assert_eq!(heavy_borders(&mut gated), 0, "the glow ends with the turn");
}

#[tokio::test]
async fn real_loop_abort_while_provider_held_clears_busy_and_returns_usable_editor() {
    use maho_tui::tui::Component;
    let mut gated = gated_native_mode();
    let (events, _subscription) = capture_session_events(&gated.session);
    gated.mode.handle_input("hi");
    gated.mode.handle_input("\r");
    pump_until(&mut gated, |gated| {
        gated.entered.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    assert!(gated.mode.has_pending_turn());
    // The pinned interrupt key (`app.interrupt`) requests the abort; it must not block the loop. The
    // provider gate stays held, so the abort itself must tear the held stream down.
    gated
        .mode
        .handle_runtime_input("\x1b", 0)
        .await
        .expect("interrupt");
    assert!(
        gated.mode.has_pending_turn(),
        "the abort is requested, not awaited inline"
    );
    pump_until(&mut gated, |gated| !gated.mode.has_pending_turn()).await;
    assert!(
        gated.mode.agent_idle,
        "abort clears the busy state without the provider succeeding"
    );
    assert!(
        gated.mode.working_frame(0.0).is_none(),
        "the working row is cleared"
    );
    let frame = gated.mode.render(80).join("\n");
    assert!(
        !frame.contains("hello"),
        "the abort beat the held delta: {frame}"
    );
    let captured = events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(
        captured.last().is_some_and(is_terminal_session_event),
        "exact terminal event: {captured:?}"
    );
    assert!(
        has_settled(&events),
        "the aborted run settles: {captured:?}"
    );
    let provider_succeeded = gated
        .session
        .messages()
        .iter()
        .filter_map(|message| message.as_assistant())
        .any(|message| message.stop_reason == maho_ai::types::StopReason::Stop);
    assert!(
        !provider_succeeded,
        "the held provider never completed a successful reply"
    );
    gated.mode.handle_input("next");
    assert_eq!(
        gated.mode.editor.editor.get_text(),
        "next",
        "the editor accepts input again"
    );
}

#[tokio::test]
async fn real_loop_steer_while_provider_held_queues_without_replacing_the_turn() {
    use maho_tui::tui::Component;
    let mut gated = gated_native_mode();
    gated.mode.handle_input("hi");
    gated.mode.handle_input("\r");
    pump_until(&mut gated, |gated| {
        gated.entered.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    assert!(gated.mode.has_pending_turn());
    // Type a follow-up and submit it while the turn is held: it must queue, not replace the turn.
    gated.mode.handle_input("steer-now");
    gated.mode.handle_input("\r");
    let waker = turn_waker(&gated);
    gated.mode.pump_turn_with(&waker).await;
    // The enqueue is parked until after paint, then applied in order.
    gated.mode.poll_after_paint(&waker);
    assert!(
        gated.mode.has_pending_turn(),
        "the steer is queued into the running turn"
    );
    assert!(!gated.mode.agent_idle, "the running turn is not replaced");
    let _ = gated.gate.send(true);
    pump_until(&mut gated, |gated| !gated.mode.has_pending_turn()).await;
    assert!(gated.mode.agent_idle);
    let frame = gated.mode.render(80).join("\n");
    assert!(
        frame.contains("steered-reply"),
        "the queued steer ran after the held turn: {frame}"
    );
}

/// A submission that only queues must paint the pending row and no sent bubble: the optimistic echo
/// is withdrawn while the message waits, and the canonical card appears only once its turn runs.
#[tokio::test]
async fn real_loop_queued_submission_renders_only_as_a_pending_row() {
    use maho_tui::tui::Component;
    let mut gated = gated_native_mode();
    gated.mode.handle_input("hi");
    gated.mode.handle_input("\r");
    pump_until(&mut gated, |gated| {
        gated.entered.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    assert!(
        gated.mode.has_pending_turn(),
        "the first prompt is streaming"
    );
    // Submit a second message while the turn is in flight: it must queue, not echo as sent.
    gated.mode.handle_input("queued-now");
    gated.mode.handle_input("\r");
    let waker = turn_waker(&gated);
    gated.mode.pump_turn_with(&waker).await;
    gated.mode.poll_after_paint(&waker);
    let frame = gated.mode.render(80).join("\n");
    assert!(
        frame.contains("Steering: queued-now"),
        "the queued message renders as a pending steering row: {frame}"
    );
    let plain = maho_tui::utils::strip_terminal_sequences(&frame);
    assert!(
        !plain.lines().any(|line| line.trim() == "queued-now"),
        "the queued message must not paint a sent user bubble: {plain}"
    );
    let _ = gated.gate.send(true);
    pump_until(&mut gated, |gated| !gated.mode.has_pending_turn()).await;
    assert!(gated.mode.agent_idle);
    let frame = gated.mode.render(80).join("\n");
    assert!(
        !frame.contains("Steering: queued-now"),
        "the delivered message leaves the pending rows: {frame}"
    );
    assert!(
        frame.contains("steered-reply"),
        "the queued steer produced its own reply: {frame}"
    );
    let plain = maho_tui::utils::strip_terminal_sequences(&frame);
    assert!(
        plain.lines().any(|line| line.trim() == "queued-now"),
        "the delivered message now paints its canonical user bubble: {plain}"
    );
}

/// A mounted host that is mid-stream owns the turn, so `pending_turn` is empty and the mode starts
/// a prompt future of its own. The host answers `Queued`: the optimistic echo `start_turn` painted
/// must be withdrawn, leaving only the pending `Steering:` row until the message actually runs.
#[tokio::test]
async fn mounted_streaming_host_queued_submission_renders_only_as_a_pending_row() {
    use maho_interactive::interactive_host_runtime::{
        RemoteSessionState, SessionEventListener, SessionSubscription,
    };
    use maho_interactive::interactive_session::{
        ForkOutcome, InteractiveSession, ReplacementOutcome, SessionFuture,
    };
    use maho_tui::tui::Component;
    use std::sync::Arc;

    struct StreamingQueuedHost;
    impl InteractiveSession for StreamingQueuedHost {
        fn session_id(&self) -> Option<String> {
            None
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn cwd(&self) -> String {
            String::new()
        }
        fn is_reconnecting(&self) -> bool {
            false
        }
        fn is_fallback(&self) -> bool {
            false
        }
        fn remote_state(&self) -> Option<RemoteSessionState> {
            Some(RemoteSessionState {
                is_streaming: true,
                steering: vec!["queued-now".into()],
                ..Default::default()
            })
        }
        fn prompt(
            &self,
            _message: String,
            _options: maho_core::agent_session::PromptOptions,
        ) -> SessionFuture<'_, Result<maho_core::agent_session::PromptDisposition, String>>
        {
            Box::pin(async { Ok(maho_core::agent_session::PromptDisposition::Queued) })
        }
        fn subscribe_session_events(
            &self,
            _listener: SessionEventListener,
        ) -> Option<SessionSubscription> {
            None
        }
        fn request_remote_history(
            &self,
            _generation: u64,
            _sender: tokio::sync::mpsc::UnboundedSender<(
                u64,
                Result<Vec<serde_json::Value>, String>,
            )>,
        ) {
        }
        fn new_session(
            &self,
            _parent_session: Option<String>,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn switch_session(
            &self,
            _session_path: String,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn fork(
            &self,
            _entry_id: String,
            _include_entry: bool,
        ) -> SessionFuture<'_, Result<ForkOutcome, String>> {
            Box::pin(async {
                Ok(ForkOutcome {
                    outcome: ReplacementOutcome::Cancelled,
                    editor_text: None,
                })
            })
        }
        fn dispose(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let (mut mode, _directory) = native_mode();
    assert!(
        !mode.has_pending_turn(),
        "the mounted host, not the mode, owns the in-flight turn"
    );
    mode.set_session_host(Arc::new(StreamingQueuedHost));
    mode.handle_input("queued-now");
    mode.handle_input("\r");
    let waker = std::task::Waker::noop();
    mode.pump_turn_with(waker).await;
    mode.poll_after_paint(waker);
    assert!(
        !mode.has_pending_turn(),
        "the queued prompt settled without starting a turn"
    );
    let frame = mode.render(80).join("\n");
    assert!(
        frame.contains("Steering: queued-now"),
        "the queued message renders as a pending steering row: {frame}"
    );
    let plain = maho_tui::utils::strip_terminal_sequences(&frame);
    assert!(
        !plain.lines().any(|line| line.trim() == "queued-now"),
        "the queued message must not paint a sent user bubble: {plain}"
    );
    assert!(mode.agent_idle, "a queued submission leaves the agent idle");
}

#[tokio::test]
async fn real_loop_pumps_startup_initial_prompt_without_freezing_the_first_frame() {
    use maho_tui::tui::Component;
    let mut gated = gated_native_mode();
    let (events, _subscription) = capture_session_events(&gated.session);
    // The production entry enqueues the startup prompt instead of awaiting it before the loop.
    gated.mode.enqueue_submission("startup-hi", None);
    pump_until(&mut gated, |gated| {
        gated.entered.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    assert!(
        gated.mode.has_pending_turn(),
        "the startup prompt starts a turn inside the loop"
    );
    assert!(
        gated.mode.working_frame(0.0).is_some(),
        "the first frame renders while the startup turn is held"
    );
    assert!(
        !gated.mode.render(80).join("\n").contains("hello"),
        "no reply before the held delta"
    );
    let _ = gated.gate.send(true);
    pump_until(&mut gated, |gated| !gated.mode.has_pending_turn()).await;
    assert!(gated.mode.agent_idle);
    assert!(
        gated.mode.render(80).join("\n").contains("hello"),
        "the startup reply renders after the delta"
    );
    let captured = events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(
        captured.last().is_some_and(is_terminal_session_event),
        "exact terminal event: {captured:?}"
    );
}

#[tokio::test]
async fn resume_picker_rename_is_written_after_paint_not_inline() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().to_string_lossy().into_owned();
    let mut manager = maho_core::session_manager::SessionManager::create(&dir, Some(&dir), None);
    manager.append_message(serde_json::json!({
        "role": "user",
        "content": "hi",
        "timestamp": 1
    }));
    manager.append_message(serde_json::json!({
        "role": "assistant",
        "content": [],
        "provider": "p",
        "model": "m",
        "timestamp": 2
    }));
    let path = manager.session_file().expect("session file").to_owned();
    drop(manager);

    let (mut mode, _directory) = native_mode();
    mode.rename_session_for_test(&path, Some("renamed"));
    let before = std::fs::read_to_string(&path).expect("read session before paint");
    assert!(!before.contains("session_info"));
    assert!(!mode.has_parked_action_for_test());

    let (wake_tx, mut wake) = tokio::sync::mpsc::unbounded_channel();
    let waker = std::task::Waker::from(std::sync::Arc::new(TurnWaker { wake: wake_tx }));
    loop {
        mode.poll_after_paint(&waker);
        if !mode.has_parked_action_for_test() {
            break;
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), wake.recv())
            .await
            .expect("parked rename settles within 10s")
            .expect("parked rename wakes the frame");
    }

    let after = std::fs::read_to_string(&path).expect("read session after paint");
    let has_rename = after.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .is_some_and(|entry| {
                entry["type"].as_str() == Some("session_info")
                    && entry["name"].as_str() == Some("renamed")
            })
    });
    assert!(has_rename, "session_info rename entry written: {after}");
}

#[tokio::test]
async fn resume_picker_rename_of_a_missing_file_is_silent() {
    use maho_tui::tui::Component;
    let tmp = tempfile::tempdir().expect("tempdir");
    let missing = tmp
        .path()
        .join("missing.jsonl")
        .to_string_lossy()
        .into_owned();
    let (mut mode, _directory) = native_mode();
    mode.rename_session_for_test(&missing, Some("nope"));

    let (wake_tx, mut wake) = tokio::sync::mpsc::unbounded_channel();
    let waker = std::task::Waker::from(std::sync::Arc::new(TurnWaker { wake: wake_tx }));
    loop {
        mode.poll_after_paint(&waker);
        if !mode.has_parked_action_for_test() {
            break;
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), wake.recv())
            .await
            .expect("parked missing rename settles within 10s")
            .expect("parked missing rename wakes the frame");
    }

    let frame = mode.render(80).join("\n");
    assert!(!frame.contains("nope"));
}

#[tokio::test]
async fn double_escape_on_empty_editor_opens_tree_within_the_window() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    let opened =
        |frame: String| frame.contains("Session Tree") || frame.contains("No entries in session");
    mode.handle_input_at("\x1b", 1000);
    assert!(
        !opened(mode.render(80).join("\n")),
        "a single escape only arms the window"
    );
    mode.handle_input_at("\x1b", 1499);
    // /tree loads the session tree in spawn_blocking; the selector mounts when the parked load settles.
    assert!(
        !opened(mode.render(80).join("\n")),
        "the tree load is parked, not run inline"
    );
    let (wake_tx, mut wake) = tokio::sync::mpsc::unbounded_channel();
    let waker = std::task::Waker::from(std::sync::Arc::new(TurnWaker { wake: wake_tx }));
    loop {
        mode.poll_after_paint(&waker);
        if opened(mode.render(80).join("\n")) {
            break;
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), wake.recv())
            .await
            .expect(
                "the second escape inside 500ms runs /tree and the parked load settles within 10s",
            )
            .expect("the parked tree load wakes the frame");
    }
}

#[test]
fn escape_clears_a_bash_mode_draft() {
    let (mut mode, _directory) = native_mode();
    mode.editor.editor.set_text("!ls");
    mode.handle_input_at("\x1b", 0);
    assert!(mode.editor.editor.get_text().is_empty());
}

#[tokio::test]
async fn alt_enter_when_idle_submits_like_enter() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.handle_input("hi");
    mode.handle_runtime_input(if cfg!(windows) { "\x11" } else { "\x1b\r" }, 0)
        .await
        .expect("follow-up key");
    assert!(
        mode.editor.editor.get_text().is_empty(),
        "the draft is cleared"
    );
    assert_eq!(
        mode.submit_editor().await.expect("submit"),
        Some(maho_core::agent_session::PromptDisposition::Started)
    );
    assert!(mode.render(80).join("\n").contains("hello"));
}

#[tokio::test]
async fn alt_enter_while_streaming_queues_a_follow_up() {
    use maho_tui::tui::Component;
    let mut gated = gated_native_mode();
    gated.mode.handle_input("hi");
    gated.mode.handle_input("\r");
    pump_until(&mut gated, |gated| {
        gated.entered.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    gated.mode.handle_input("later");
    gated
        .mode
        .handle_runtime_input(if cfg!(windows) { "\x11" } else { "\x1b\r" }, 0)
        .await
        .expect("follow-up key");
    assert!(
        gated.mode.editor.editor.get_text().is_empty(),
        "the draft is cleared"
    );
    // The enqueue is parked so the cleared editor can paint before `prompt` runs.
    gated.mode.poll_after_paint(std::task::Waker::noop());
    assert_eq!(gated.session.get_follow_up_messages(), ["later"]);
    let _ = gated.gate.send(true);
    pump_until(&mut gated, |gated| !gated.mode.has_pending_turn()).await;
}

/// senpi#3549: input typed while a turn runs names the session it was typed into, under an id of its own.
#[tokio::test]
async fn typed_inputs_carry_an_id_of_the_session_they_were_typed_into() {
    use maho_tui::tui::Component;
    let mut gated = gated_native_mode();
    gated.mode.handle_input("hi");
    gated.mode.handle_input("\r");
    pump_until(&mut gated, |gated| {
        gated.entered.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    gated.mode.handle_input("steer");
    gated.mode.handle_input("\r");
    pump_until(&mut gated, |gated| {
        gated.session.get_queued_inputs().len() == 1
    })
    .await;
    gated.mode.handle_input("later");
    gated
        .mode
        .handle_runtime_input(if cfg!(windows) { "\x11" } else { "\x1b\r" }, 0)
        .await
        .expect("follow-up key");
    pump_until(&mut gated, |gated| {
        gated.session.get_queued_inputs().len() == 2
    })
    .await;
    let prefix = format!(
        "{}{}:",
        maho_core::pending_input_session::TUI_INPUT_ID_PREFIX,
        gated.session.session_id()
    );
    let ids: Vec<String> = gated
        .session
        .get_queued_inputs()
        .into_iter()
        .map(|input| input.client_message_id.expect("a typed input has an id"))
        .collect();
    assert!(ids.iter().all(|id| id.starts_with(&prefix)), "{ids:?}");
    assert_ne!(ids[0], ids[1]);
}

/// The transition a closed session's journal holds for a typed input: refused, or queued with an attachment, of which
/// the journal keeps only a fingerprint, so a reopen fails it.
fn typed_input_transition(
    cursor: u64,
    client_message_id: &str,
    text: &str,
    mode: maho_core::pending_input_types::PendingInputMode,
    refused: bool,
) -> serde_json::Value {
    use maho_core::pending_input_types::{
        DeliveryCertainty, PendingInput, PendingInputFailure, PendingInputHandle, PendingInputPhase,
    };
    serde_json::to_value(maho_core::pending_input_store::PendingInputJournalRecord {
        kind: maho_core::pending_input_store::PENDING_INPUT_TRANSITION.into(),
        cursor,
        input: PendingInput {
            client_message_id: client_message_id.into(),
            fingerprint: client_message_id.into(),
            handle: PendingInputHandle {
                lifetime_id: "closed".into(),
                queued_id: format!("q_{cursor}"),
            },
            revision: 1,
            has_edits: false,
            text: text.into(),
            attachments: if refused {
                Vec::new()
            } else {
                vec!["image".into()]
            },
            requested_mode: mode,
            phase: if refused {
                PendingInputPhase::Failed
            } else {
                PendingInputPhase::Queued
            },
            failure: refused.then(|| PendingInputFailure {
                delivery: DeliveryCertainty::NotDelivered,
                reason: "refused".into(),
                code: None,
                attempt: None,
            }),
            removed_by: None,
            delivered_by: None,
            attempt: None,
            attempt_count: 0,
            superseded: Vec::new(),
            operations: Default::default(),
        },
        result: None,
        batch: None,
    })
    .expect("transition")
}

/// The session `reopened` over the journal `transitions`.
fn reopened_session(
    cwd: &str,
    transitions: Vec<serde_json::Value>,
) -> maho_core::session_manager::SessionManager {
    let mut manager = maho_core::session_manager::SessionManager::in_memory(
        cwd,
        Some(maho_core::session_manager::NewSessionOptions {
            id: Some("reopened".into()),
            ..Default::default()
        }),
        None,
    );
    for transition in transitions {
        manager.append_custom(
            maho_core::pending_input_store::PENDING_INPUT_TRANSITION,
            Some(transition),
        );
    }
    manager
}

/// The recorded inputs of `session` once its journal is open.
async fn recorded_inputs(
    session: &maho_core::agent_session::AgentSession,
) -> Vec<maho_core::pending_input_projection::PendingInputProjection> {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        session.get_pending_inputs(&[]),
    )
    .await
    .expect("the journal opens before the bounded timeout")
    .expect("the journal opens")
    .inputs
}

/// The waiting-message lines of `frame`, statuses included, up to the dequeue hint.
fn pending_lines(frame: &[String]) -> Vec<String> {
    maho_tui::utils::strip_terminal_sequences(&frame.join("\n"))
        .lines()
        .map(|line| line.trim().to_owned())
        .skip_while(|line| !line.starts_with("Steering: ") && !line.starts_with("Follow-up: "))
        .take_while(|line| !line.starts_with('↳'))
        .collect()
}

/// senpi#3549: a reopened session lists the typed inputs it cannot send again with the engine's own text and status,
/// steering first; neighbours with one status share its line, and another session's input is not listed.
#[tokio::test]
async fn a_reopened_session_lists_its_failed_inputs_with_their_status() {
    use maho_core::pending_input_types::PendingInputMode::{FollowUp, Steer};
    use maho_tui::tui::Component;
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| {
            reopened_session(
                cwd,
                vec![
                    typed_input_transition(1, "tui:reopened:a", "first", FollowUp, false),
                    typed_input_transition(2, "tui:reopened:b", "second", FollowUp, false),
                    typed_input_transition(3, "tui:reopened:c", "third", Steer, true),
                    typed_input_transition(4, "tui:original:d", "fourth", FollowUp, true),
                ],
            )
        },
        "faux",
        "faux-1",
        false,
    );
    let recorded = recorded_inputs(&session).await;
    let status_of = |text: &str| {
        recorded
            .iter()
            .find(|input| input.text == text)
            .map(|input| input.status_text.clone())
            .expect("recorded input")
    };
    assert_ne!(status_of("third"), status_of("second"));
    assert_eq!(
        pending_lines(&mode.render(80)),
        [
            "Steering: third".to_owned(),
            status_of("third"),
            "Follow-up: first".to_owned(),
            "Follow-up: second".to_owned(),
            status_of("second"),
        ]
    );
}

/// senpi#3549: an input the engine records that also waits in the queue is one row, with the recorded text and status.
#[tokio::test]
async fn a_recorded_input_that_is_queued_is_listed_once() {
    use maho_tui::tui::Component;
    let mut gated = gated_native_mode();
    gated.mode.handle_input("hi");
    gated.mode.handle_input("\r");
    pump_until(&mut gated, |gated| {
        gated.entered.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        gated.session.prompt(
            "queued",
            maho_core::agent_session::PromptOptions {
                streaming_behavior: Some(maho_ext_api::StreamingBehavior::FollowUp),
                client_message_id: Some(maho_core::pending_input_session::tui_input_id(
                    &gated.session.session_id(),
                )),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("queueing does not wait for the running turn")
    .expect("queued");
    assert_eq!(gated.session.get_queued_inputs().len(), 1);
    let recorded = recorded_inputs(&gated.session).await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        pending_lines(&gated.mode.render(80)),
        [
            "Follow-up: queued".to_owned(),
            recorded[0].status_text.clone(),
        ]
    );
}

#[tokio::test]
async fn suspend_and_external_editor_keys_request_a_terminal_hand_off() {
    use maho_interactive::interactive_mode::TerminalRequest;
    let (mut mode, _directory) = native_mode();
    mode.handle_runtime_input("\x07", 0).await.expect("ctrl+g");
    assert_eq!(
        mode.take_terminal_request(),
        Some(TerminalRequest::ExternalEditor)
    );
    mode.handle_runtime_input("\x1a", 1).await.expect("ctrl+z");
    assert_eq!(
        mode.take_terminal_request(),
        if cfg!(windows) {
            None
        } else {
            Some(TerminalRequest::Suspend)
        }
    );
    assert_eq!(
        mode.take_terminal_request(),
        None,
        "a request is consumed once"
    );
}

#[tokio::test]
async fn configured_resume_shortcut_opens_session_selector() {
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode();
    std::fs::write(
        directory.path().join("keybindings.json"),
        r#"{"app.session.resume":"ctrl+k"}"#,
    )
    .expect("configuration");
    let input = "\x0b";
    let before = mode.render(80).join("\n").matches("Resume Session").count();
    mode.handle_input_at(input, 0);
    let paint = mode.render(80).join("\n");
    eprintln!(
        "RP2_OWNER {}",
        serde_json::json!({"tag": "picker", "argv": maho_support::args_lossy().collect::<Vec<_>>(), "exe": std::env::current_exe().expect("current test executable"), "data": {"input":input.as_bytes(),"before":before,"after":paint.matches("Resume Session").count(),"binding":std::fs::read_to_string(directory.path().join("keybindings.json")).expect("read binding")}})
    );
    assert!(paint.contains("Resume Session"));
}

#[test]
fn settings_theme_preview_swaps_the_live_theme_without_persisting_it() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let before = session.with_settings_manager(|settings| settings.get_string("theme"));
    mode.handle_ui_request(
        maho_interactive::interactive_extension_ui::UiRequest::ThemePreview("light".into()),
    );
    assert_eq!(mode.active_theme().name, "light");
    assert_eq!(
        session.with_settings_manager(|settings| settings.get_string("theme")),
        before
    );
}

#[tokio::test]
async fn theme_switch_recolors_existing_transcript_and_keeps_the_status_line() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.submit("before-switch", Default::default())
        .await
        .expect("turn");
    mode.set_tools_expanded(true);
    let light =
        maho_interactive::theme::Theme::builtin("light", mode.active_theme().get_color_mode())
            .expect("light theme");
    let light_bg = light.get_bg_ansi(maho_interactive::theme::ThemeBg::UserMessageBg);
    let dark_bg = mode
        .active_theme()
        .get_bg_ansi(maho_interactive::theme::ThemeBg::UserMessageBg);
    assert_ne!(
        light_bg, dark_bg,
        "the builtin themes differ in the user message background"
    );
    let rendered = mode.render(80).join("\n");
    assert!(
        rendered.contains(&dark_bg) && !rendered.contains(&light_bg),
        "{rendered:?}"
    );
    mode.handle_ui_request(
        maho_interactive::interactive_extension_ui::UiRequest::SettingChanged(
            "theme".into(),
            serde_json::json!("light"),
        ),
    );
    let rendered = mode.render(80).join("\n");
    assert!(rendered.contains("before-switch"), "{rendered}");
    assert!(
        rendered.contains(&light_bg),
        "the message rendered before the switch uses the new theme: {rendered:?}"
    );
    assert!(
        !rendered.contains(&dark_bg),
        "no stale dark background remains: {rendered:?}"
    );
    assert!(
        rendered.contains("Tool output: expanded"),
        "the status line survives the switch: {rendered}"
    );
}

#[test]
fn committed_theme_changes_redraw_all_but_previews_do_not() {
    use maho_interactive::interactive_extension_ui::{UiRequest, extension_theme};
    use std::rc::Rc;
    let host = Rc::new(RedrawTrackingHost::default());
    let (mut mode, _directory) = native_mode_with_editor_host(host.clone());

    mode.handle_ui_request(UiRequest::ThemePreview("light".into()));
    assert_eq!(mode.active_theme().name, "light");
    assert_eq!(
        host.full_redraw_requests(),
        0,
        "preview repaints without clearing the screen"
    );

    host.reset();
    mode.handle_ui_request(UiRequest::SettingChanged(
        "theme".into(),
        serde_json::json!("dark"),
    ));
    assert_eq!(mode.active_theme().name, "dark");
    assert_eq!(host.full_redraw_requests(), 1);
    assert_eq!(host.invalidate_requests(), 1);
    assert!(host.render_requests() >= 1);

    host.reset();
    mode.handle_ui_request(UiRequest::ThemeName("light".into()));
    assert_eq!(mode.active_theme().name, "light");
    assert_eq!(host.full_redraw_requests(), 1);
    assert_eq!(host.invalidate_requests(), 1);

    host.reset();
    let light =
        maho_interactive::theme::Theme::builtin("light", mode.active_theme().get_color_mode())
            .expect("light theme");
    mode.handle_ui_request(UiRequest::ThemeInstance(extension_theme(&light)));
    assert_eq!(host.full_redraw_requests(), 1);
    assert_eq!(host.invalidate_requests(), 1);
}

#[test]
fn terminal_light_dark_switch_repaints_in_full_once_colors_settle() {
    use std::rc::Rc;
    let host = Rc::new(RedrawTrackingHost::default());
    let (mut mode, _directory) = native_mode_with_editor_host(host.clone());
    let theme = maho_interactive::theme::Theme::builtin(
        "dark",
        maho_interactive::theme::ColorMode::Truecolor,
    )
    .expect("theme");
    let mut ui = maho_interactive::tui_renderer::create_interactive_tui(
        maho_interactive::tui_renderer::InteractiveTuiOptions {
            tui_mode: maho_interactive::tui_renderer::TuiMode::Regular,
            show_hardware_cursor: false,
            bottom_shortcut: String::new(),
        },
        theme,
    );
    let mut terminal = ScreenTerminal {
        writes: String::new(),
        screen: maho_test_support::vterm::VirtualTerminal::new(120, 36),
        input: None,
        stopped: false,
    };
    mode.bind_terminal_theme(&mut ui, Some("dark".into()));
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    assert!(
        terminal.writes.contains("\x1b[?2031h"),
        "applying a theme enables color-scheme notifications: {:?}",
        terminal.writes
    );

    host.reset();
    terminal.writes.clear();
    ui.base_mut().handle_terminal_input("\x1b[?997;2n", false);
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    assert!(
        terminal.writes.contains("\x1b]11;?"),
        "a light/dark report queries terminal colors: {:?}",
        terminal.writes
    );
    assert_eq!(
        host.full_redraw_requests(),
        0,
        "the repaint waits for the color query to settle"
    );

    ui.base_mut().handle_terminal_input("\x1b[?0c", false);
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    assert_eq!(
        mode.active_theme().name,
        "dark",
        "a fixed theme stays selected"
    );
    assert_eq!(
        host.full_redraw_requests(),
        1,
        "settled appearance repaints once in full, even with unchanged colors"
    );
    assert_eq!(host.invalidate_requests(), 1);
    assert!(host.render_requests() >= 1);
}

#[test]
fn live_light_dark_switch_switches_theme_pair_and_repaints_once_colors_settle() {
    use std::rc::Rc;
    let host = Rc::new(RedrawTrackingHost::default());
    let (mut mode, _directory) = native_mode_with_editor_host(host.clone());
    let theme = maho_interactive::theme::Theme::builtin(
        "dark",
        maho_interactive::theme::ColorMode::Truecolor,
    )
    .expect("theme");
    let mut ui = maho_interactive::tui_renderer::create_interactive_tui(
        maho_interactive::tui_renderer::InteractiveTuiOptions {
            tui_mode: maho_interactive::tui_renderer::TuiMode::Regular,
            show_hardware_cursor: false,
            bottom_shortcut: String::new(),
        },
        theme,
    );
    let mut terminal = ScreenTerminal {
        writes: String::new(),
        screen: maho_test_support::vterm::VirtualTerminal::new(120, 36),
        input: None,
        stopped: false,
    };
    mode.bind_terminal_theme(&mut ui, Some("light/dark".into()));
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    ui.base_mut().handle_terminal_input("\x1b[?997;1n", false);
    ui.base_mut().handle_terminal_input("\x1b[?0c", false);
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    assert_eq!(mode.active_theme().name, "dark");
    // The answer to the detection's own DSR 996 is not an appearance change.
    assert_eq!(
        terminal.writes.matches("\x1b]11;?").count(),
        1,
        "startup queries the colors once: {:?}",
        terminal.writes
    );
    ui.base_mut().handle_terminal_input("\x1b[?0c", false);
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    assert_eq!(
        host.full_redraw_requests(),
        0,
        "startup detection does not clear the screen"
    );

    host.reset();
    terminal.writes.clear();
    ui.base_mut().handle_terminal_input("\x1b[?997;2n", false);
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    assert_eq!(
        mode.active_theme().name,
        "light",
        "the theme pair switches to its light variant"
    );
    assert!(
        terminal.writes.contains("\x1b]11;?"),
        "the switch re-queries terminal colors: {:?}",
        terminal.writes
    );
    assert_eq!(
        host.full_redraw_requests(),
        0,
        "the repaint waits for the color query to settle"
    );

    ui.base_mut()
        .handle_terminal_input("\x1b]10;rgb:0000/0000/0000\x07", false);
    ui.base_mut()
        .handle_terminal_input("\x1b]11;rgb:ffff/ffff/ffff\x07", false);
    ui.base_mut().handle_terminal_input("\x1b[?0c", false);
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    assert_eq!(
        host.full_redraw_requests(),
        1,
        "settled colors repaint once in full"
    );
    assert_eq!(host.invalidate_requests(), 1);
}

/// A renderer and its terminal for the terminal-theme tests.
fn theme_surface() -> (
    maho_interactive::tui_renderer::InteractiveTui,
    ScreenTerminal,
) {
    let theme = maho_interactive::theme::Theme::builtin(
        "dark",
        maho_interactive::theme::ColorMode::Truecolor,
    )
    .expect("theme");
    let ui = maho_interactive::tui_renderer::create_interactive_tui(
        maho_interactive::tui_renderer::InteractiveTuiOptions {
            tui_mode: maho_interactive::tui_renderer::TuiMode::Regular,
            show_hardware_cursor: false,
            bottom_shortcut: String::new(),
        },
        theme,
    );
    let terminal = ScreenTerminal {
        writes: String::new(),
        screen: maho_test_support::vterm::VirtualTerminal::new(120, 36),
        input: None,
        stopped: false,
    };
    (ui, terminal)
}

#[test]
fn renderer_rebind_restores_scheme_notifications_and_the_pending_color_query() {
    use std::rc::Rc;
    let host = Rc::new(RedrawTrackingHost::default());
    let (mut mode, _directory) = native_mode_with_editor_host(host.clone());
    let (mut ui, mut terminal) = theme_surface();
    mode.bind_terminal_theme(&mut ui, Some("dark".into()));
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    // A light/dark switch whose color query the old renderer never answers.
    ui.base_mut().handle_terminal_input("\x1b[?997;2n", false);
    mode.poll_terminal_theme(&mut ui, &mut terminal);

    let (mut next, mut next_terminal) = theme_surface();
    mode.rebind_terminal_theme(&mut next, &mut next_terminal);
    assert!(
        next_terminal.writes.contains("\x1b[?2031h"),
        "the new renderer turns color-scheme notifications on: {:?}",
        next_terminal.writes
    );
    assert!(
        next_terminal.writes.contains("\x1b]11;?"),
        "the unanswered color query is asked again: {:?}",
        next_terminal.writes
    );

    host.reset();
    next.base_mut().handle_terminal_input("\x1b[?0c", false);
    mode.poll_terminal_theme(&mut next, &mut next_terminal);
    assert_eq!(
        host.full_redraw_requests(),
        1,
        "the repaint owed to the old renderer's query still happens"
    );

    next_terminal.writes.clear();
    next.base_mut().handle_terminal_input("\x1b[?997;1n", false);
    mode.poll_terminal_theme(&mut next, &mut next_terminal);
    assert!(
        next_terminal.writes.contains("\x1b]11;?"),
        "live reports reach the mode through the new renderer: {:?}",
        next_terminal.writes
    );
}

#[test]
fn fixed_theme_remembers_a_live_scheme_switch_for_a_later_theme_pair() {
    let (mut mode, directory) = native_mode();
    let (mut ui, mut terminal) = theme_surface();
    mode.bind_terminal_theme(&mut ui, Some("dark".into()));
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    // This terminal reports the switch but no background color.
    ui.base_mut().handle_terminal_input("\x1b[?997;2n", false);
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    assert_eq!(
        mode.active_theme().name,
        "dark",
        "a fixed theme stays selected"
    );
    assert_eq!(
        maho_interactive::theme::terminal_theme_cache::read_terminal_theme_hint(directory.path()),
        Some(maho_interactive::theme::TerminalTheme::Light)
    );
    mode.handle_ui_request(
        maho_interactive::interactive_extension_ui::UiRequest::SettingChanged(
            "theme".into(),
            serde_json::json!("light/dark"),
        ),
    );
    assert_eq!(
        mode.active_theme().name,
        "light",
        "the pair applies the appearance reported while the theme was fixed"
    );
}

#[test]
fn an_unanswered_scheme_query_does_not_swallow_the_first_live_switch() {
    let (mut mode, _directory) = native_mode();
    let (mut ui, mut terminal) = theme_surface();
    mode.bind_terminal_theme(&mut ui, Some("light/dark".into()));
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    // Neither detection query is answered: expire both.
    ui.base_mut().poll_terminal_queries(u64::MAX);
    mode.poll_terminal_theme(&mut ui, &mut terminal);

    terminal.writes.clear();
    ui.base_mut().handle_terminal_input("\x1b[?997;2n", false);
    mode.poll_terminal_theme(&mut ui, &mut terminal);
    assert_eq!(mode.active_theme().name, "light");
    assert!(
        terminal.writes.contains("\x1b]11;?"),
        "the switch re-queries terminal colors: {:?}",
        terminal.writes
    );
}

#[tokio::test]
async fn redraw_command_repaints_through_the_mode_custom_ui_host() {
    use maho_tui::tui::Component;
    use std::{rc::Rc, sync::Arc};
    let host = Rc::new(RedrawTrackingHost::default());
    let (mut mode, _directory, session) = native_mode_with_session_provider_responses_and_host(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
        Vec::new(),
        host.clone(),
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::from_static(
            vec![Box::new(maho_ext_builtin_loose::redraws::Redraws {
                full_redraws: Arc::new(|host| host.full_redraws()),
            })],
            session.extension_context(mode.extension_ui.clone()),
        ))
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(10), mode.bind_extensions())
        .await
        .expect("bind deadline");
    mode.drain_events();
    host.reset();

    // The host loop's path: it polls the command and builds the custom UI it asks for.
    mode.enqueue_submission("/redraw", None);
    mode.pump_turn().await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while mode.has_pending_turn() {
            mode.poll_after_paint(std::task::Waker::noop());
            mode.drain_events();
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("/redraw deadline");

    assert_eq!(host.invalidate_requests(), 1);
    assert_eq!(host.full_redraw_requests(), 1);
    // The borrowed custom UI is gone, so the editor is on screen and takes input again.
    mode.handle_input_at("draft", 1);
    assert_eq!(mode.editor.editor.get_text(), "draft");
    assert!(mode.render(80).join("\n").contains("draft"));
}

#[test]
fn unloadable_theme_setting_falls_back_to_system_and_shows_an_error() {
    use maho_tui::tui::Component;
    let (mut mode, _directory, _session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    mode.handle_ui_request(
        maho_interactive::interactive_extension_ui::UiRequest::SettingChanged(
            "theme".into(),
            serde_json::json!("no-such-theme"),
        ),
    );
    assert_eq!(
        mode.active_theme().name,
        maho_interactive::theme::system_theme::SYSTEM_THEME_NAME
    );
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Failed to load theme \"no-such-theme\"")
    );
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Fell back to the system theme.")
    );
}

#[test]
fn tui_mode_change_is_saved_only_when_the_host_accepts_it() {
    use maho_interactive::tui_renderer::TuiMode;
    use maho_tui::tui::Component;
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let request = || {
        maho_interactive::interactive_extension_ui::UiRequest::TerminalSetting(
            "tuiMode".into(),
            serde_json::json!("fullscreen"),
        )
    };
    mode.handle_ui_request(request());
    assert_eq!(
        mode.pending_terminal_setting(TuiMode::Regular)
            .map(|(next, _)| next),
        Some(TuiMode::Fullscreen)
    );
    mode.reject_terminal_setting(TuiMode::Regular);
    assert_eq!(
        session.with_settings_manager(|settings| settings.get_string("tuiMode")),
        None
    );
    assert!(
        mode.render(80)
            .join("\n")
            .contains("Close active overlays before changing TUI mode")
    );
    mode.handle_ui_request(request());
    assert!(mode.commit_terminal_setting());
    assert_eq!(
        session
            .with_settings_manager(|settings| settings.get_string("tuiMode"))
            .as_deref(),
        Some("fullscreen")
    );
    assert!(mode.render(80).join("\n").contains("TUI mode: fullscreen"));
}

/// Poll `fut` exactly once with a noop waker. A `Pending` result means the UI entry awaited slow work.
fn poll_once<T>(
    fut: &mut std::pin::Pin<&mut impl std::future::Future<Output = T>>,
) -> std::task::Poll<T> {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    fut.as_mut().poll(&mut context)
}

/// Host whose prompt, set_model, and cycle_model pend forever once polled. `entered` flips only when
/// that future is actually polled, so a UI entry that parks the call leaves it false.
struct NeverReadyHost {
    entered: std::sync::Arc<std::sync::atomic::AtomicBool>,
    polls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    models: Vec<serde_json::Value>,
    listener: std::sync::Arc<
        std::sync::Mutex<Option<maho_interactive::interactive_host_runtime::SessionEventListener>>,
    >,
}

impl maho_interactive::interactive_session::InteractiveSession for NeverReadyHost {
    fn session_id(&self) -> Option<String> {
        None
    }
    fn session_file(&self) -> Option<String> {
        None
    }
    fn cwd(&self) -> String {
        String::new()
    }
    fn is_reconnecting(&self) -> bool {
        false
    }
    fn is_fallback(&self) -> bool {
        false
    }
    fn remote_state(
        &self,
    ) -> Option<maho_interactive::interactive_host_runtime::RemoteSessionState> {
        None
    }
    fn subscribe_session_events(
        &self,
        listener: maho_interactive::interactive_host_runtime::SessionEventListener,
    ) -> Option<maho_interactive::interactive_host_runtime::SessionSubscription> {
        *self
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(listener);
        None
    }
    fn request_remote_history(
        &self,
        _generation: u64,
        _sender: tokio::sync::mpsc::UnboundedSender<(u64, Result<Vec<serde_json::Value>, String>)>,
    ) {
    }
    fn request_remote_models(
        &self,
        generation: u64,
        sender: tokio::sync::mpsc::UnboundedSender<(u64, Result<Vec<serde_json::Value>, String>)>,
    ) {
        let _ = sender.send((generation, Ok(self.models.clone())));
    }
    fn prompt(
        &self,
        _message: String,
        _options: maho_core::agent_session::PromptOptions,
    ) -> maho_interactive::interactive_session::SessionFuture<
        '_,
        Result<maho_core::agent_session::PromptDisposition, String>,
    > {
        let entered = self.entered.clone();
        let polls = self.polls.clone();
        Box::pin(async move {
            entered.store(true, std::sync::atomic::Ordering::SeqCst);
            polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
            Ok(maho_core::agent_session::PromptDisposition::Started)
        })
    }
    fn set_model(
        &self,
        _provider: String,
        _id: String,
    ) -> maho_interactive::interactive_session::SessionFuture<'_, Result<(), String>> {
        let entered = self.entered.clone();
        Box::pin(async move {
            entered.store(true, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
            Ok(())
        })
    }
    fn cycle_model(
        &self,
        _forward: bool,
    ) -> maho_interactive::interactive_session::SessionFuture<'_, Result<Option<String>, String>>
    {
        let entered = self.entered.clone();
        Box::pin(async move {
            entered.store(true, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
            Ok(Some("cycled".into()))
        })
    }
    fn new_session(
        &self,
        _parent_session: Option<String>,
    ) -> maho_interactive::interactive_session::SessionFuture<
        '_,
        Result<maho_interactive::interactive_session::ReplacementOutcome, String>,
    > {
        Box::pin(async { Ok(maho_interactive::interactive_session::ReplacementOutcome::Cancelled) })
    }
    fn switch_session(
        &self,
        _session_path: String,
    ) -> maho_interactive::interactive_session::SessionFuture<
        '_,
        Result<maho_interactive::interactive_session::ReplacementOutcome, String>,
    > {
        Box::pin(async { Ok(maho_interactive::interactive_session::ReplacementOutcome::Cancelled) })
    }
    fn fork(
        &self,
        _entry_id: String,
        _include_entry: bool,
    ) -> maho_interactive::interactive_session::SessionFuture<
        '_,
        Result<maho_interactive::interactive_session::ForkOutcome, String>,
    > {
        Box::pin(async {
            Ok(maho_interactive::interactive_session::ForkOutcome {
                outcome: maho_interactive::interactive_session::ReplacementOutcome::Cancelled,
                editor_text: None,
            })
        })
    }
    fn execute_bash(
        &self,
        _command: String,
        _exclude_from_context: bool,
    ) -> maho_interactive::interactive_session::SessionFuture<'_, Result<serde_json::Value, String>>
    {
        let entered = self.entered.clone();
        Box::pin(async move {
            entered.store(true, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
            Ok(serde_json::json!({"exitCode": 0}))
        })
    }
    fn navigate_tree(
        &self,
        _entry_id: String,
        _options: maho_core::agent_session::TreeNavigationOptions,
    ) -> maho_interactive::interactive_session::SessionFuture<
        '_,
        Result<maho_core::agent_session::AssistantEditResult, String>,
    > {
        let entered = self.entered.clone();
        Box::pin(async move {
            entered.store(true, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
            Ok(maho_core::agent_session::AssistantEditResult::default())
        })
    }
    fn dispose(&self) -> maho_interactive::interactive_session::SessionFuture<'_, ()> {
        Box::pin(async {})
    }
}

fn never_ready_mode() -> (
    maho_interactive::interactive_mode::InteractiveMode,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tempfile::TempDir,
) {
    let (mode, directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let model = serde_json::to_value(session.model()).expect("model json");
    let mut mode = mode;
    mode.set_session_host(std::sync::Arc::new(NeverReadyHost {
        entered: entered.clone(),
        polls: polls.clone(),
        models: vec![model],
        listener: std::sync::Arc::new(std::sync::Mutex::new(None)),
    }));
    mode.drain_events();
    (mode, entered, polls, directory)
}

#[tokio::test]
#[allow(clippy::unused_async)]
async fn r2_new_turn_paints_echo_and_working_before_the_first_poll() {
    use maho_tui::tui::Component;
    let (mut mode, entered, _polls, _directory) = never_ready_mode();
    mode.enqueue_submission("echo-me", None);
    let first = {
        let mut step = std::pin::pin!(mode.pump_turn_with(std::task::Waker::noop()));
        poll_once(&mut step)
    };
    assert!(
        first.is_ready(),
        "pump_turn must not poll the new turn before paint"
    );
    assert!(
        !entered.load(std::sync::atomic::Ordering::SeqCst),
        "the prompt future is still parked"
    );
    let frame = mode.render(80).join("\n");
    assert!(
        frame.contains("echo-me"),
        "the user echo paints before the first poll: {frame}"
    );
    assert!(
        mode.working_frame(0.0).is_some(),
        "the working row paints before the first poll"
    );
}

#[tokio::test]
#[allow(clippy::unused_async)]
async fn r5_model_confirm_paints_provisional_status_before_set_model() {
    use maho_tui::tui::Component;
    let (mut mode, entered, _polls, _directory) = never_ready_mode();
    mode.enqueue_submission(
        &maho_interactive::interactive_mode::internal_command("/model-select faux/faux-1"),
        None,
    );
    let first = {
        let mut step = std::pin::pin!(mode.dispatch_submission());
        poll_once(&mut step)
    };
    assert!(first.is_ready(), "model confirm must not await set_model");
    assert!(
        !entered.load(std::sync::atomic::Ordering::SeqCst),
        "set_model is parked"
    );
    let frame = mode.render(80).join("\n");
    assert!(
        frame.contains("Model: faux-1"),
        "provisional Model status paints before set_model: {frame}"
    );
}

#[tokio::test]
async fn model_switch_appends_status_without_rewriting_transcript_rows() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    // A prior status row above the editor, then the picker the user picks from.
    mode.set_tools_expanded(true);
    mode.submit("before-switch-status", Default::default())
        .await
        .expect("turn seeds the transcript");
    let after_turn = mode.render(80).join("\n");
    assert!(
        after_turn.contains("Tool output: expanded"),
        "prior status row painted: {after_turn}"
    );
    mode.submit("/model", Default::default())
        .await
        .expect("selector");
    let picker_frame = strip_ansi(&mode.render(80).join("\n"));
    assert!(
        picker_frame.contains("before-switch-status"),
        "the picker frame keeps the earlier rows: {picker_frame}"
    );
    // Picking a model reports `Model: faux-1`: with the row-263 fix it appends a fresh row
    // instead of rewriting the pre-picker status row in place (which would replay the scrollback).
    mode.submit("/model faux-1", Default::default())
        .await
        .expect("model switch");
    let frame = strip_ansi(&mode.render(80).join("\n"));
    assert!(
        frame.contains("Tool output: expanded"),
        "the pre-picker status row survives the switch: {frame}"
    );
    assert!(
        frame.contains("Model: faux-1"),
        "the switch reports the new model: {frame}"
    );
    assert_eq!(
        frame.matches("Model: faux-1").count(),
        1,
        "the model status appears once, not replayed: {frame}"
    );
    assert_eq!(
        frame.matches("before-switch-status").count(),
        1,
        "the earlier transcript row is not replayed: {frame}"
    );
}

fn strip_ansi(text: &str) -> String {
    maho_tools::ansi::strip_ansi(text)
}

#[tokio::test]
#[allow(clippy::unused_async)]
async fn r5b_cycle_key_paints_provisional_status_before_cycle() {
    use maho_tui::tui::Component;
    let (mut mode, entered, _polls, _directory) = never_ready_mode();
    let first = {
        let mut step = std::pin::pin!(mode.handle_filtered_runtime_input("\x10", 0));
        poll_once(&mut step)
    };
    assert!(first.is_ready(), "cycle must not await host_cycle_model");
    assert!(
        !entered.load(std::sync::atomic::Ordering::SeqCst),
        "cycle_model is parked"
    );
    let frame = mode.render(80).join("\n");
    assert!(
        frame.contains("Model:"),
        "provisional Model status paints before the cycle: {frame}"
    );
}

#[tokio::test]
#[allow(clippy::unused_async)]
async fn r8_follow_up_while_a_turn_runs_parks_the_enqueue() {
    let (mut mode, entered, polls, _directory) = never_ready_mode();
    mode.enqueue_submission("first", None);
    let first = {
        let mut step = std::pin::pin!(mode.dispatch_submission());
        poll_once(&mut step)
    };
    assert!(first.is_ready(), "starting the turn does not await it");
    assert!(
        mode.has_pending_turn(),
        "the first prompt is parked as the turn"
    );
    mode.enqueue_submission("second", None);
    let second = {
        let mut step = std::pin::pin!(mode.dispatch_submission());
        poll_once(&mut step)
    };
    assert!(second.is_ready(), "a second Enter must not await prompt");
    mode.enqueue_submission("third", None);
    let third = {
        let mut step = std::pin::pin!(mode.dispatch_submission());
        poll_once(&mut step)
    };
    assert!(
        third.is_ready(),
        "a later Enter must not await prompt either"
    );
    assert!(
        !entered.load(std::sync::atomic::Ordering::SeqCst),
        "neither prompt was polled before paint"
    );
    assert_eq!(
        polls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing is polled before paint"
    );
    mode.poll_after_paint(std::task::Waker::noop());
    // The in-flight turn and the first parked enqueue are polled; the later enqueue waits.
    assert_eq!(
        polls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "park order: the later enqueue is not polled while the earlier one is pending"
    );
}

#[tokio::test]
async fn r4_default_model_write_is_not_on_the_ui_task_before_paint() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    // The selector lists only models with configured auth; without a key it is empty and Enter selects nothing.
    session
        .model_registry()
        .auth_storage
        .set_runtime_api_key("faux", "test-key");
    let open = {
        let mut step = std::pin::pin!(mode.handle_filtered_runtime_input("\x0c", 0));
        poll_once(&mut step)
    };
    assert!(
        open.is_ready(),
        "opening the selector does not write settings"
    );
    let confirm = {
        let mut step = std::pin::pin!(mode.handle_filtered_runtime_input("\r", 1));
        poll_once(&mut step)
    };
    assert!(
        confirm.is_ready(),
        "confirm must return before the settings write"
    );
    let written = session.with_settings_manager(|settings| settings.get_string("defaultModel"));
    assert!(
        written.is_none(),
        "defaultModel is not written before paint: {written:?}"
    );
    let (wake_tx, mut wake) = tokio::sync::mpsc::unbounded_channel();
    let waker = std::task::Waker::from(std::sync::Arc::new(TurnWaker { wake: wake_tx }));
    let mut wakes = 0usize;
    loop {
        mode.poll_after_paint(&waker);
        let model = session.with_settings_manager(|settings| settings.get_string("defaultModel"));
        if model.as_deref() == Some("faux-1") {
            break;
        }
        wakes += 1;
        assert!(wakes < 8, "the parked settings write did not settle");
        tokio::time::timeout(std::time::Duration::from_secs(10), wake.recv())
            .await
            .expect("the parked settings write must wake the frame within 10s")
            .expect("the parked settings write wakes the frame");
    }
    assert_eq!(
        session
            .with_settings_manager(|settings| settings.get_string("defaultProvider"))
            .as_deref(),
        Some("faux")
    );
    assert_eq!(
        session
            .with_settings_manager(|settings| settings.get_string("defaultModel"))
            .as_deref(),
        Some("faux-1")
    );
}

#[tokio::test]
async fn shown_tips_are_read_at_once_and_committed_by_the_parked_writer() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let mut expected = mode.tips_history();
    let stored =
        || session.with_settings_manager(|settings| settings.get_value("tipsHistory").cloned());
    let initial_stored = stored();
    mode.record_shown_tip_for_test("queued-tip-a", 10);
    mode.record_shown_tip_for_test("queued-tip-b", 20);
    expected.insert("queued-tip-a".to_owned(), 10);
    expected.insert("queued-tip-b".to_owned(), 20);
    assert_eq!(
        mode.tips_history(),
        expected,
        "the second record builds on the first before either is written"
    );
    assert_eq!(
        stored(),
        initial_stored,
        "neither tip write runs before the paint"
    );
    let (wake_tx, mut wake) = tokio::sync::mpsc::unbounded_channel();
    let waker = std::task::Waker::from(std::sync::Arc::new(TurnWaker { wake: wake_tx }));
    let mut wakes = 0usize;
    let mut mid_state_checks = 0usize;
    loop {
        mode.poll_after_paint(&waker);
        if !mode.has_parked_action_for_test() {
            break;
        }
        // Mid-state: the first write has settled (its wake is the only one seen so far) while
        // the second is still parked, so the generation guard must keep the newest record.
        assert_eq!(
            mode.tips_history(),
            expected,
            "a settled earlier write keeps the newest queued record"
        );
        mid_state_checks += 1;
        wakes += 1;
        assert!(wakes < 8, "the parked tip writes did not settle");
        tokio::time::timeout(std::time::Duration::from_secs(10), wake.recv())
            .await
            .expect("a parked tip write must wake the frame within 10s")
            .expect("a parked tip write wakes the frame");
    }
    assert!(
        mid_state_checks > 0,
        "the loop observes the parked writes before they settle"
    );
    assert_eq!(
        stored(),
        Some(serde_json::to_value(&expected).expect("tipsHistory value")),
        "the settings hold what the parked writes left"
    );
    assert_eq!(
        mode.tips_history(),
        expected,
        "after the write settles the settings value is read"
    );
    let replaced: std::collections::HashMap<String, u64> =
        [("released-tip".to_owned(), 30)].into_iter().collect();
    session
        .with_settings_manager_mut(|settings| {
            settings.set(
                maho_core::settings_manager::SettingsScope::Global,
                &[(
                    "tipsHistory".to_owned(),
                    serde_json::to_value(&replaced).expect("tipsHistory value"),
                )]
                .into_iter()
                .collect(),
            )
        })
        .expect("direct tipsHistory write");
    assert_eq!(
        mode.tips_history(),
        replaced,
        "the queued record is released once its write settled"
    );
}

#[tokio::test]
async fn r1_matching_renderer_revision_does_not_await_the_snapshot() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    mode.enqueue_submission("/rename kept-name", None);
    let install = {
        let mut step = std::pin::pin!(mode.dispatch_submission());
        poll_once(&mut step)
    };
    assert!(
        install.is_ready(),
        "submitting parks the snapshot instead of awaiting it"
    );
    mode.poll_after_paint(std::task::Waker::noop());
    assert!(
        !mode.has_parked_action_for_test(),
        "the uncontended snapshot settles after paint"
    );
    // Hold the real runner lock. The old path awaited `tool_renderers_snapshot` (the runner lock) on
    // every submission, so it would be Pending here; a matching revision must not touch it.
    let guard = session.hold_extension_runner_lock_for_test().await;
    mode.enqueue_submission("hi-again", None);
    let again = {
        let mut step = std::pin::pin!(mode.dispatch_submission());
        poll_once(&mut step)
    };
    assert!(
        again.is_ready(),
        "a matching revision must not await the runner-lock snapshot"
    );
    assert!(
        !mode.has_parked_action_for_test(),
        "a matching revision does not park another snapshot"
    );
    let mut snapshot = std::pin::pin!(session.tool_renderers_snapshot());
    assert!(
        poll_once(&mut snapshot).is_pending(),
        "the real snapshot is Pending while the runner lock is held"
    );
    drop(guard);
}

/// Provider whose catalog refresh never resolves. `entered` flips only when `refresh_models` is polled.
struct StalledCatalog {
    entered: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl maho_ai::models::Provider for StalledCatalog {
    fn id(&self) -> &str {
        "stalled-catalog"
    }
    fn name(&self) -> &str {
        "stalled-catalog"
    }
    fn get_models(&self) -> Vec<maho_ai::types::Model> {
        Vec::new()
    }
    fn supports_refresh(&self) -> bool {
        true
    }
    fn refresh_models<'a>(
        &'a self,
        _context: maho_ai::models::RefreshModelsContext,
    ) -> maho_ai::types::BoxFuture<'a, Result<(), maho_ai::models::ModelsError>> {
        let entered = self.entered.clone();
        Box::pin(async move {
            entered.store(true, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
            Ok(())
        })
    }
    fn stream(
        &self,
        _model: &maho_ai::types::Model,
        _context: &maho_ai::types::Context,
        _options: Option<maho_ai::types::StreamOptions>,
    ) -> maho_ai::types::AssistantMessageEventStream {
        maho_ai::types::AssistantMessageEventStream::assistant()
    }
    fn stream_simple(
        &self,
        _model: &maho_ai::types::Model,
        _context: &maho_ai::types::Context,
        _options: Option<maho_ai::types::SimpleStreamOptions>,
    ) -> maho_ai::types::AssistantMessageEventStream {
        maho_ai::types::AssistantMessageEventStream::assistant()
    }
}

fn mode_with_stalled_catalog(
    entered: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (
    maho_interactive::interactive_mode::InteractiveMode,
    tempfile::TempDir,
) {
    use maho_ai::models::Provider;
    use maho_ai::providers::faux::{
        FauxAssistantMessageOptions, FauxModelDefinition, RegisterFauxProviderOptions,
        faux_assistant_message, faux_provider, faux_streams,
    };
    use maho_core::agent_session::{AgentSession, AgentSessionConfig};
    use std::sync::Arc;
    let directory = tempfile::tempdir().expect("directory");
    let cwd = directory.path().to_string_lossy().into_owned();
    let provider = faux_provider(RegisterFauxProviderOptions {
        api: Some("faux".into()),
        provider: Some("faux".into()),
        models: Some(vec![FauxModelDefinition {
            id: "faux-1".into(),
            ..Default::default()
        }]),
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    let model = provider.get_model(Some("faux-1")).expect("model");
    provider.set_responses(vec![
        faux_assistant_message(
            "hello",
            FauxAssistantMessageOptions {
                timestamp: Some(0),
                ..Default::default()
            },
        )
        .into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let stream_fn: maho_agent::types::StreamFn = Arc::new(move |model, context, options| {
        let mut context = context.clone();
        context.system_prompt = context.system_prompt.filter(|prompt| !prompt.is_empty());
        streams.stream_simple(model, &context, options.map(|options| options.simple))
    });
    let stalled: Arc<dyn Provider> = Arc::new(StalledCatalog { entered });
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(directory.path().join("models.json")),
            auth_path: Some(directory.path().join("auth.json")),
            providers: Some(vec![provider.provider.clone(), stalled]),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let session = AgentSession::new(AgentSessionConfig {
        agent: maho_agent::Agent::new(maho_agent::AgentOptions {
            initial_state: Some(maho_agent::agent::PartialAgentState {
                model: Some(model),
                ..Default::default()
            }),
            stream_fn: Some(stream_fn),
            ..Default::default()
        }),
        session_manager: maho_core::session_manager::SessionManager::in_memory(&cwd, None, None),
        settings_manager: maho_core::settings_manager::SettingsManager::from_storage(
            Box::new(maho_core::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: cwd.clone(),
        agent_dir: Some(cwd),
        fallback_now: Some(Arc::new(|| 0.0)),
        retry_random: Some(Arc::new(|| 0.5)),
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: Default::default(),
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
        auto_title_sessions: Some(false),
    })
    .expect("session");
    let mode = maho_interactive::interactive_mode::InteractiveMode::new(
        Arc::new(session),
        maho_interactive::theme::Theme::builtin(
            "dark",
            maho_interactive::theme::ColorMode::Truecolor,
        )
        .expect("theme"),
        std::rc::Rc::new(EditorHost),
    );
    (mode, directory)
}

#[tokio::test]
#[allow(clippy::unused_async)]
async fn r6_model_cache_miss_paints_the_selector_before_catalog_refresh() {
    use maho_tui::tui::Component;
    let entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (mut mode, _directory) = mode_with_stalled_catalog(entered.clone());
    mode.enqueue_submission("/model no-such-model", None);
    let first = {
        let mut step = std::pin::pin!(mode.dispatch_submission());
        poll_once(&mut step)
    };
    assert!(
        first.is_ready(),
        "/model miss must not await the catalog refresh"
    );
    assert!(
        !entered.load(std::sync::atomic::Ordering::SeqCst),
        "the provider refresh has not been polled"
    );
    let rendered = mode.render(80).join("\n");
    assert!(
        rendered.contains("Refreshing model catalogs…"),
        "the refresh status paints immediately: {rendered}"
    );
    let plain = maho_tools::ansi::strip_ansi(&rendered);
    assert!(
        plain.contains("> no-such-model"),
        "the cached selector paints before the refresh: {plain}"
    );
}

fn poll_dispatch(
    mode: &mut maho_interactive::interactive_mode::InteractiveMode,
) -> std::task::Poll<Result<Option<maho_core::agent_session::PromptDisposition>, String>> {
    let mut step = std::pin::pin!(mode.dispatch_submission());
    poll_once(&mut step)
}

#[tokio::test]
#[allow(clippy::unused_async)]
async fn r9_new_session_parks_the_replacement() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let before = session.session_id();
    mode.enqueue_submission("/new", None);
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "/new must not await new_session"
    );
    assert_eq!(session.session_id(), before, "the replacement has not run");
    assert!(
        mode.has_parked_action_for_test(),
        "new_session stays parked until after paint"
    );
}

#[tokio::test]
#[allow(clippy::unused_async)]
async fn r10_tree_navigate_parks_the_host_call() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    session
        .with_settings_manager_mut(|settings| {
            settings.set(
                maho_core::settings_manager::SettingsScope::Global,
                &[(
                    "branchSummary".into(),
                    serde_json::json!({"skipPrompt": true}),
                )]
                .into_iter()
                .collect(),
            )
        })
        .expect("skip prompt");
    let entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let model = serde_json::to_value(session.model()).expect("model json");
    mode.set_session_host(std::sync::Arc::new(NeverReadyHost {
        entered: entered.clone(),
        polls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        models: vec![model],
        listener: std::sync::Arc::new(std::sync::Mutex::new(None)),
    }));
    mode.drain_events();
    mode.enqueue_submission(
        &maho_interactive::interactive_mode::internal_command("/tree not-the-leaf"),
        None,
    );
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "tree navigate must return before navigate_tree"
    );
    assert!(
        !entered.load(std::sync::atomic::Ordering::SeqCst),
        "navigate_tree is parked, not polled"
    );
}

#[tokio::test]
#[allow(clippy::unused_async)]
async fn r11_paste_and_tree_copy_park_the_clipboard() {
    use maho_tui::tui::Component;
    // The regression is the side effect a8ac6196 has already applied when the dispatch poll returns:
    // an immediately-ready copy has already shown its status, and a paste that returned text has
    // already landed in the editor. The fake clipboard answers at once.
    let (mut mode, _directory) = native_mode();
    mode.set_clipboard_for_test(std::sync::Arc::new(FakeClipboard::default()));
    mode.enqueue_submission(
        &maho_interactive::interactive_mode::internal_command("/paste-clipboard"),
        None,
    );
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "paste must not await the clipboard"
    );
    assert!(
        mode.editor.editor.get_text().is_empty(),
        "the paste is not applied before paint"
    );

    let (mut mode, _directory) = native_mode();
    mode.set_clipboard_for_test(std::sync::Arc::new(FakeClipboard::default()));
    mode.queue_tree_copy_for_test(Some("copied-row".into()));
    mode.enqueue_submission("after-copy", None);
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "tree-copy drain must not await the clipboard"
    );
    assert!(mode.has_parked_action_for_test(), "the copy stays parked");
    assert!(
        !mode.has_pending_turn(),
        "the queued submission waits until the copy settles"
    );
    let rendered = mode.render(80).join("\n");
    assert!(
        !rendered.contains("Copied selected message"),
        "the copy status is not applied before paint: {rendered}"
    );
    assert!(
        !rendered.contains("after-copy"),
        "the queued prompt has not started: {rendered}"
    );
}

const TINY_PNG: [u8; 70] = [
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// A clipboard holding a bitmap, text and maybe copied files, on Linux behind WSL's PowerShell.
#[derive(Default)]
struct FakeClipboard {
    files: Option<Vec<String>>,
    image_error: bool,
    terminal: bool,
    image_path: std::sync::Mutex<Option<String>>,
}
impl maho_core::utils::clipboard_command::ClipboardIo for FakeClipboard {
    fn run_command<'a>(
        &'a self,
        command: &'a str,
        args: &'a [&'a str],
        _options: maho_core::utils::clipboard_command::ClipboardCommandOptions<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Vec<u8>>> + Send + 'a>> {
        let mut image_path = self.image_path.lock().expect("image path");
        let answer = match command {
            "wslpath" => {
                *image_path = args.last().map(|path| (*path).to_owned());
                Some(b"C:\\clip.png\n".to_vec())
            }
            "powershell.exe" if !self.image_error && args[2].contains("GetImage()") => {
                let path = image_path.as_ref().expect("wslpath runs first");
                std::fs::write(path, TINY_PNG).expect("write the bitmap");
                Some(b"ok\n".to_vec())
            }
            _ => None,
        };
        Box::pin(async move { answer })
    }
    fn native_image(&self) -> Option<Result<Option<Vec<u8>>, String>> {
        Some(if self.image_error {
            Err("unsupported bitmap".into())
        } else {
            Ok(Some(TINY_PNG.to_vec()))
        })
    }
    fn native_text(&self) -> Option<Result<Option<String>, String>> {
        Some(Ok(Some("copied text".into())))
    }
    fn native_file_paths(&self) -> Option<Result<Option<Vec<String>>, String>> {
        Some(Ok(self.files.clone()))
    }
    fn set_native_text(&self, _text: &str) -> Option<Result<(), String>> {
        None
    }
    fn has_terminal(&self) -> bool {
        self.terminal
    }
    fn deliver_osc52(&self, sequence: &str) -> Option<String> {
        Some(sequence.to_owned())
    }
    fn is_wsl(&self, _env: &std::collections::BTreeMap<String, String>) -> bool {
        true
    }
}

/// Paints until no parked work is left.
async fn settle_parked(mode: &mut maho_interactive::interactive_mode::InteractiveMode) {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        std::future::poll_fn(|context| {
            mode.poll_after_paint(context.waker());
            if mode.has_parked_action_for_test() {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(())
            }
        }),
    )
    .await
    .expect("the parked work settles");
}

/// The editor text and the screen after pasting `clipboard` at the end of `draft`.
async fn paste_into(draft: &str, clipboard: FakeClipboard) -> (String, String) {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.set_clipboard_for_test(std::sync::Arc::new(clipboard));
    mode.editor.editor.set_text(draft);
    mode.handle_clipboard_paste().await;
    settle_parked(&mut mode).await;
    let screen = maho_tools::ansi::strip_ansi(&mode.render(160).join("\n"));
    (mode.editor.editor.get_text(), screen)
}

#[tokio::test]
async fn a_paste_reads_the_image_through_the_shared_clipboard() {
    // On Linux only WSL's PowerShell has the bitmap here; elsewhere the native helper does.
    let (text, _) = paste_into("", FakeClipboard::default()).await;
    assert_eq!(text, "[Image #1]");
}

#[tokio::test]
async fn an_unreadable_image_does_not_hide_the_copied_text() {
    let clipboard = FakeClipboard {
        image_error: true,
        ..Default::default()
    };
    assert_eq!(paste_into("", clipboard).await.0, "copied text");
}

#[tokio::test]
async fn copied_files_are_pasted_as_paths_and_one_image_is_attached() {
    let directory = tempfile::tempdir().expect("directory");
    let image = directory.path().join("shot one.png");
    std::fs::write(&image, TINY_PNG).expect("write image");
    let broken = directory.path().join("broken.png");
    std::fs::write(&broken, b"not an image").expect("write broken image");
    let [image, broken] = [image, broken].map(|path| path.display().to_string());
    for (draft, files, expected) in [
        (
            "",
            vec!["/tmp/a.png", "/tmp/My Photos/b.png"],
            "/tmp/a.png\n/tmp/My Photos/b.png",
        ),
        (
            "!ls",
            vec!["/tmp/a.png", "/tmp/My Photos/b.png"],
            "!ls /tmp/a.png '/tmp/My Photos/b.png'",
        ),
        ("see", vec!["/tmp/notes.txt"], "see /tmp/notes.txt"),
        ("see ", vec![image.as_str()], "see [Image #1]"),
        ("", vec![broken.as_str()], broken.as_str()),
    ] {
        let clipboard = FakeClipboard {
            files: Some(files.into_iter().map(str::to_owned).collect()),
            ..Default::default()
        };
        assert_eq!(paste_into(draft, clipboard).await.0, expected);
    }
}

#[tokio::test]
async fn copied_files_with_control_characters_are_refused() {
    let clipboard = FakeClipboard {
        files: Some(vec!["/tmp/a\u{1b}]0;x\u{7}.png".into()]),
        ..Default::default()
    };
    let (text, screen) = paste_into("", clipboard).await;
    assert_eq!(text, "");
    assert!(
        screen.contains("Clipboard paste failed: Clipboard file path contains control characters"),
        "{screen}"
    );
}

#[tokio::test]
async fn an_unconfirmed_copy_is_not_reported_as_copied() {
    use maho_tui::tui::Component;
    for (terminal, expected) in [
        (true, "Sent to the terminal clipboard; if paste is empty"),
        (false, "Clipboard unavailable: "),
    ] {
        let (mut mode, _directory) = native_mode();
        mode.set_clipboard_for_test(std::sync::Arc::new(FakeClipboard {
            terminal,
            ..Default::default()
        }));
        mode.queue_tree_copy_for_test(Some("copied row".into()));
        assert!(poll_dispatch(&mut mode).is_ready());
        settle_parked(&mut mode).await;
        let mut written = ScreenTerminal {
            writes: String::new(),
            screen: maho_test_support::vterm::VirtualTerminal::new(80, 24),
            input: None,
            stopped: false,
        };
        mode.flush_terminal_writes(&mut written);
        let screen = maho_tools::ansi::strip_ansi(&mode.render(200).join("\n"));
        assert!(screen.contains(expected), "{screen}");
        assert!(!screen.contains("Copied selected message"), "{screen}");
        let sequence = maho_core::utils::clipboard::osc52_sequence("copied row").expect("small");
        assert_eq!(written.writes.contains(&sequence), terminal);
    }
}

#[tokio::test]
async fn pasted_image_path_attaches_the_image() {
    // A terminal that saves the clipboard bitmap to a file pastes its shell-quoted path.
    let (mut mode, directory) = native_mode();
    let image = directory.path().join("clip board.png");
    std::fs::write(&image, TINY_PNG).expect("write image");
    let pasted = format!("\x1b[200~'{}' \x1b[201~", image.display());
    mode.handle_runtime_input(&pasted, 0).await.expect("paste");
    assert!(mode.has_parked_action_for_test(), "the file read is parked");
    settle_parked(&mut mode).await;
    assert_eq!(mode.editor.editor.get_text(), "[Image #1]");
}

#[tokio::test]
#[allow(clippy::unused_async)]
async fn r12_keybindings_routes_through_external_editor() {
    let (mut mode, directory) = native_mode();
    mode.arm_keybindings_editor_for_test("this-editor-must-not-launch".into());
    mode.enqueue_submission("/keybindings", None);
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "/keybindings must not await the editor"
    );
    assert_eq!(
        mode.take_terminal_request(),
        Some(maho_interactive::interactive_mode::TerminalRequest::ExternalEditor)
    );
    assert!(
        !directory.path().join("keybindings.json").exists(),
        "the editor is not launched before the terminal stops"
    );
}

#[tokio::test]
#[allow(clippy::unused_async)]
async fn r13_command_tails_park_before_paint() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.enqueue_submission("/reload", None);
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "/reload must not await the veto"
    );
    assert!(
        mode.render(120)
            .join("\n")
            .contains("Reloading keybindings"),
        "the reload box paints before the veto"
    );
    assert!(
        matches!(poll_dispatch(&mut mode), std::task::Poll::Ready(Ok(None))),
        "/reload-run is not queued until the veto settles"
    );

    let (mut mode, directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let path = directory.path().join("out.jsonl");
    mode.enqueue_submission(&format!("/export {}", path.display()), None);
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "/export must not write before paint"
    );
    assert!(!path.exists(), "the export file is not written yet");
    assert!(mode.has_parked_action_for_test());

    mode.enqueue_submission("/rename parked-name", None);
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "/rename must not await set_session_name"
    );
    assert!(
        session.session_name().is_none(),
        "the name is not set before paint"
    );

    // `list_credentials` returns immediately. a8ac6196 has already shown the empty-list status
    // when the dispatch poll returns; the parked list has not.
    let (mut mode, _directory) = native_mode();
    mode.enqueue_submission("/logout", None);
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "/logout must not await the credential list"
    );
    let logged_out = mode.render(80).join("\n");
    assert!(
        !logged_out.contains("No stored credentials"),
        "the list result is not applied yet: {logged_out}"
    );
    assert!(mode.has_parked_action_for_test());

    // `gh auth status` cannot be substituted. If it is still running, a8ac6196's dispatch poll is
    // Pending; if it has already returned, the auth or gist line is already on screen.
    let (mut mode, _directory) = native_mode();
    mode.enqueue_submission("/share", None);
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "/share must not await gh auth"
    );
    let rendered = mode.render(80).join("\n");
    assert!(
        !rendered.contains("Creating gist"),
        "the loader waits for auth and export: {rendered}"
    );
    assert!(
        !rendered.contains("GitHub CLI"),
        "auth has not finished: {rendered}"
    );
    assert!(mode.has_parked_action_for_test());

    let (mut mode, entered, _polls, _directory) = never_ready_mode();
    mode.enqueue_submission("!echo parked", None);
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "host ! must not await execute_bash"
    );
    assert!(
        !entered.load(std::sync::atomic::Ordering::SeqCst),
        "execute_bash is parked"
    );
}

#[tokio::test]
#[allow(clippy::unused_async)]
async fn r16_tree_and_fork_open_mount_on_a_later_frame() {
    use maho_tui::tui::Component;
    let (mut mode, _directory) = native_mode();
    mode.enqueue_submission("/tree", None);
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "/tree must not walk the session on the UI task"
    );
    let rendered = mode.render(80).join("\n");
    assert!(
        !rendered.contains("Session Tree"),
        "the selector is not mounted yet: {rendered}"
    );
    assert!(
        !rendered.contains("No entries in session"),
        "the walk has not finished"
    );
    assert!(mode.has_parked_action_for_test());

    let (mut mode, _directory) = native_mode();
    mode.enqueue_submission("/fork", None);
    assert!(
        poll_dispatch(&mut mode).is_ready(),
        "/fork must not walk the session on the UI task"
    );
    let rendered = mode.render(80).join("\n");
    assert!(
        !rendered.contains("Fork from Message"),
        "the selector is not mounted yet: {rendered}"
    );
    assert!(!rendered.contains("No messages to fork from"));
    assert!(mode.has_parked_action_for_test());
}

#[tokio::test]
async fn consent_selector_mounts_before_login_dialog_and_cancel_skips_login() {
    use maho_tui::tui::Component;
    let (mut mode, directory) = native_mode_with_provider(None, "github-copilot", "faux-1", false);
    mode.enqueue_submission(
        &maho_interactive::interactive_mode::internal_command(
            "/login-provider github-copilot api_key",
        ),
        None,
    );
    assert_eq!(
        mode.dispatch_submission().await.expect("login"),
        Some(maho_core::agent_session::PromptDisposition::Handled)
    );
    let rendered = mode.render(100).join("\n");
    assert!(rendered.contains("Account risk"), "{rendered}");
    assert!(
        rendered.contains("I understand the risk - continue"),
        "{rendered}"
    );
    assert!(
        !rendered.to_lowercase().contains("enter api key") && !rendered.contains("Paste"),
        "login dialog must not mount before consent: {rendered}"
    );
    mode.enqueue_submission(
        &maho_interactive::interactive_mode::internal_command("/login-consent-cancel"),
        None,
    );
    assert_eq!(
        mode.dispatch_submission().await.expect("cancel"),
        Some(maho_core::agent_session::PromptDisposition::Handled)
    );
    assert!(!directory.path().join("settings.json").exists());
}

#[tokio::test]
async fn consent_continue_records_consent_then_queues_the_login() {
    use maho_tui::tui::Component;
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "github-copilot",
        "faux-1",
        false,
    );
    assert!(
        !session.with_settings_manager(|s| maho_core::provider_consent::consent_recorded(
            s,
            "github-copilot"
        ))
    );
    mode.enqueue_submission(
        &maho_interactive::interactive_mode::internal_command(
            "/login-consent github-copilot api_key",
        ),
        None,
    );
    assert_eq!(
        mode.dispatch_submission().await.expect("continue"),
        Some(maho_core::agent_session::PromptDisposition::Handled)
    );
    assert!(
        session.with_settings_manager(|s| maho_core::provider_consent::consent_recorded(
            s,
            "github-copilot"
        ))
    );
    // The resumed `/login-provider` no longer shows the selector.
    assert_eq!(
        mode.dispatch_submission().await.expect("resume"),
        Some(maho_core::agent_session::PromptDisposition::Handled)
    );
    assert!(!mode.render(100).join("\n").contains("Account risk"));
}

/// A Stop holds the session, and the same `/resume` then resumes it instead of opening the
/// picker. The footer and the command list both have to say so: the footer because it is the
/// only hint on screen, and the command list because it is what `/` completion shows.
#[tokio::test]
async fn a_stop_updates_the_pause_footer_and_the_resume_hint() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    assert!(!session.paused(), "a fresh session is not held");
    assert_eq!(
        maho_interactive::pause_footer::resume_command_target(
            &maho_interactive::pause_footer::PauseView::of_session(&session),
        ),
        maho_interactive::pause_footer::ResumeCommandTarget::SessionPicker,
        "with nothing held, /resume opens the session picker"
    );

    session.stop().await;
    assert!(session.paused(), "Stop holds the session");
    assert_eq!(
        maho_interactive::pause_footer::resume_command_target(
            &maho_interactive::pause_footer::PauseView::of_session(&session),
        ),
        maho_interactive::pause_footer::ResumeCommandTarget::ResumeSession,
        "a held session makes /resume resume it here"
    );

    // The event drives the footer; the hint must match the state it lands in.
    mode.handle_session_event(&maho_ext_api::AgentSessionEvent::SessionPaused {
        pause_seq: session.pause_seq(),
        kind: "session_hold".into(),
        at: String::new(),
        notice_count: session.paused_notice_count(),
        persisted: false,
    });
    let statuses = mode
        .extension_ui
        .statuses
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(
        statuses
            .get(maho_interactive::pause_footer::PAUSE_STATUS_KEY)
            .map(String::as_str),
        Some("Paused · 0 updates held · type to continue, /resume to resume"),
        "the footer names /resume as the way out"
    );
}

/// A `/name` that no command resolves must not run a model turn: the refusal stops the working row
/// that the submit painted, returns the text to the editor, and a second submit sends it as a
/// message. senpi's `_rejectUnknownCommand` + `reportUnknownCommandRejection`.
#[tokio::test]
async fn an_unknown_command_is_refused_instead_of_running_a_turn() {
    use maho_tui::tui::Component;
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    mode.enqueue_submission("/agreement", None);
    assert_eq!(
        mode.dispatch_submission().await.expect("dispatch"),
        Some(maho_core::agent_session::PromptDisposition::Started),
        "the submission is taken and a turn is painted"
    );
    assert!(
        mode.working_frame(0.0).is_some(),
        "the submit paints the working row"
    );
    let waker = std::task::Waker::noop();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            mode.poll_after_paint(waker);
            if !mode.has_pending_turn() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the refused turn settles");

    assert!(
        mode.working_frame(0.0).is_none(),
        "the working row stops instead of spinning forever"
    );
    let rendered = mode.render(80).join("\n");
    assert!(
        rendered.contains("Unknown command /agreement"),
        "the refusal is shown: {rendered}"
    );
    assert!(
        rendered.contains("again sends it as a message"),
        "the confirm hint is shown: {rendered}"
    );
    assert_eq!(
        mode.editor.editor.get_text(),
        "/agreement",
        "the refused text returns to the editor"
    );
    assert!(
        session
            .messages()
            .iter()
            .all(|message| message.role() != "user"),
        "the refused command never reached the model"
    );

    // The second submit of the same text is the confirmation: it goes through as a message.
    mode.enqueue_submission("/agreement", None);
    assert_eq!(
        mode.dispatch_submission().await.expect("confirm"),
        Some(maho_core::agent_session::PromptDisposition::Started)
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            mode.poll_after_paint(waker);
            if !mode.has_pending_turn() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the confirmed message settles");
    assert!(
        session
            .messages()
            .iter()
            .any(|message| message.role() == "user"),
        "the confirmed text reached the model as a message"
    );
}

/// A command-shaped message queued while compaction runs is refused by the prompt path, not by the
/// editor: the transfer consumes the rejection so it cannot block the queue, and the mode reports it
/// (editor text, warning, confirm arming) once the transfer ends. senpi's `deliverFirstPrompt`
/// rejection branch plus `reportUnknownCommandRejection` when `flushCompactionQueue` settles.
#[tokio::test]
async fn a_queued_unknown_command_is_reported_when_compaction_ends() {
    use maho_interactive::interactive_host_runtime::{
        RemoteSessionState, SessionEventListener, SessionSubscription,
    };
    use maho_interactive::interactive_session::{
        ForkOutcome, InteractiveSession, ReplacementOutcome, SessionFuture,
    };
    use maho_tui::tui::Component;
    use std::sync::{Arc, Mutex};

    /// A host that reports itself compacting (so submits queue) and refuses the command-shaped
    /// prompt the flush delivers, the way a remote session's own catalog refuses it.
    struct RefusingHost {
        listener: Arc<Mutex<Option<SessionEventListener>>>,
        prompted: Arc<Mutex<Vec<String>>>,
    }
    impl InteractiveSession for RefusingHost {
        fn session_id(&self) -> Option<String> {
            None
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn cwd(&self) -> String {
            String::new()
        }
        fn is_reconnecting(&self) -> bool {
            false
        }
        fn is_fallback(&self) -> bool {
            false
        }
        fn remote_state(&self) -> Option<RemoteSessionState> {
            Some(RemoteSessionState {
                is_compacting: true,
                ..Default::default()
            })
        }
        fn subscribe_session_events(
            &self,
            listener: SessionEventListener,
        ) -> Option<SessionSubscription> {
            *self
                .listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(listener);
            None
        }
        fn request_remote_history(
            &self,
            _generation: u64,
            _sender: tokio::sync::mpsc::UnboundedSender<(
                u64,
                Result<Vec<serde_json::Value>, String>,
            )>,
        ) {
        }
        fn prompt(
            &self,
            message: String,
            _options: maho_core::agent_session::PromptOptions,
        ) -> SessionFuture<'_, Result<maho_core::agent_session::PromptDisposition, String>>
        {
            self.prompted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message);
            // A remote session refuses with its own catalog message, which this process cannot
            // reproduce; the mode must still recognize it by shape.
            Box::pin(async { Err("Unknown command /agreement.".to_owned()) })
        }
        fn new_session(
            &self,
            _parent_session: Option<String>,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn switch_session(
            &self,
            _session_path: String,
        ) -> SessionFuture<'_, Result<ReplacementOutcome, String>> {
            Box::pin(async { Ok(ReplacementOutcome::Cancelled) })
        }
        fn fork(
            &self,
            _entry_id: String,
            _include_entry: bool,
        ) -> SessionFuture<'_, Result<ForkOutcome, String>> {
            Box::pin(async {
                Ok(ForkOutcome {
                    outcome: ReplacementOutcome::Cancelled,
                    editor_text: None,
                })
            })
        }
        fn dispose(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let listener = Arc::new(Mutex::new(None));
    let prompted = Arc::new(Mutex::new(Vec::new()));
    mode.set_session_host(Arc::new(RefusingHost {
        listener: listener.clone(),
        prompted: prompted.clone(),
    }));

    // The typed text sits in the editor when the submit is taken.
    mode.editor.editor.set_text("/agreement");
    // Compaction runs, so the command-shaped message cannot start a turn and is queued instead.
    mode.enqueue_submission("/agreement", None);
    assert_eq!(
        mode.dispatch_submission().await.expect("dispatch"),
        Some(maho_core::agent_session::PromptDisposition::Handled),
        "a submit during compaction is queued, not run"
    );
    assert!(
        !mode.has_pending_turn(),
        "nothing was painted as a running turn"
    );
    assert_eq!(
        mode.editor.editor.get_text(),
        "",
        "queueing clears the editor"
    );

    let emit = listener
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .expect("the mode subscribed its event bridge");
    emit(&maho_ext_api::AgentSessionEvent::CompactionEnd {
        reason: maho_ext_api::CompactionReason::Manual,
        result: None,
        aborted: false,
        will_retry: false,
        accepted: Some(true),
        rejection_cause: None,
        error_message: None,
        request_id: None,
    });

    // The flush delivers the queued message; the refusal must surface as editor feedback, not as a
    // silent drop and not as a failed queued prompt.
    let waker = std::task::Waker::noop();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            mode.poll_after_paint(waker);
            if mode.editor.editor.get_text() == "/agreement" {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the queued refusal is reported when the transfer ends");

    let sent = prompted
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(
        sent,
        vec!["/agreement".to_owned()],
        "the queued message reached the host, not a local turn"
    );
    let rendered = mode.render(80).join("\n");
    assert!(
        rendered.contains("Unknown command /agreement"),
        "the refusal is shown: {rendered}"
    );
    assert!(
        rendered.contains("again sends it as a message"),
        "the confirm hint is shown: {rendered}"
    );
    assert!(
        !rendered.contains("Failed to send queued message"),
        "the refusal is not reported as a delivery failure: {rendered}"
    );
    assert!(
        session
            .messages()
            .iter()
            .all(|message| message.role() != "user"),
        "the refused command never reached the session"
    );
}

#[tokio::test]
async fn send_during_settle_is_queued_as_pending_then_runs_as_its_own_turn() {
    use maho_ai::providers::faux::{FauxAssistantMessageOptions, faux_assistant_message};
    use maho_tui::tui::Component;
    use maho_tui::utils::strip_terminal_sequences;
    use std::sync::{Arc, Mutex};

    let message_texts = |session: &Arc<maho_core::agent_session::AgentSession>, role: &str| {
        session
            .messages()
            .into_iter()
            .filter_map(|message| {
                let value = serde_json::to_value(message).ok()?;
                if value["role"].as_str() != Some(role) {
                    return None;
                }
                if let Some(text) = value["content"].as_str() {
                    return Some(text.to_owned());
                }
                let joined = value["content"]
                    .as_array()?
                    .iter()
                    .filter_map(|block| {
                        (block["type"].as_str() == Some("text"))
                            .then(|| block["text"].as_str())
                            .flatten()
                    })
                    .collect::<Vec<_>>()
                    .join("");
                Some(joined)
            })
            .collect::<Vec<String>>()
    };
    let has_line = |lines: &[String], target: &str| {
        lines
            .iter()
            .any(|line| strip_terminal_sequences(line).trim() == target)
    };

    let responses = ["first reply", "second reply", "third reply"]
        .into_iter()
        .map(|text| {
            faux_assistant_message(
                text,
                FauxAssistantMessageOptions {
                    timestamp: Some(0),
                    ..Default::default()
                },
            )
            .into()
        })
        .collect();
    let (mut mode, _directory, session) = native_mode_with_session_provider_and_responses(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
        responses,
    );

    let entered = Arc::new(tokio::sync::Notify::new());
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let gate = Arc::new(Mutex::new(Some((entered.clone(), release_rx))));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:held-agent-settled>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::AgentSettled,
        vec![Arc::new(move |_event, _| {
            let slot = gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            Box::pin(async move {
                if let Some((entered, release_rx)) = slot {
                    entered.notify_one();
                    release_rx.await.expect("settle release");
                }
                Ok(maho_ext_api::EventResult::None)
            })
        })],
    );
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::new(
            vec![extension],
            Default::default(),
            Default::default(),
            session.extension_context(mode.extension_ui.clone()),
        ))
        .await;

    let (events, _sub) = capture_session_events(&session);
    let turn_start_user_counts = |events: &Mutex<Vec<maho_ext_api::AgentSessionEvent>>| {
        let mut users = 0usize;
        let mut starts = Vec::new();
        for event in events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            match event {
                maho_ext_api::AgentSessionEvent::Agent(
                    maho_agent::types::AgentEvent::AgentStart,
                ) => starts.push(users),
                maho_ext_api::AgentSessionEvent::Agent(
                    maho_agent::types::AgentEvent::MessageEnd { message },
                ) if message.role() == "user" => users += 1,
                _ => {}
            }
        }
        starts
    };
    let idle_count = |events: &Mutex<Vec<maho_ext_api::AgentSessionEvent>>| {
        events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|event| matches!(event, maho_ext_api::AgentSessionEvent::AgentIdle))
            .count()
    };

    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    mode.handle_input("first");
    mode.handle_input("\r");
    mode.pump_turn().await;

    let waker = std::task::Waker::noop();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut settled_entered = false;
        loop {
            mode.poll_after_paint(waker);
            mode.drain_events();
            if !settled_entered && futures::poll!(entered_wait.as_mut()).is_ready() {
                settled_entered = true;
            }
            if settled_entered && mode.agent_idle {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first turn reached agent_settled and agent_idle");

    mode.handle_input("second");
    mode.handle_input("\r");
    mode.handle_input("third");
    mode.handle_input("\r");
    mode.pump_turn().await;
    mode.pump_turn().await;
    mode.poll_after_paint(waker);

    assert_eq!(message_texts(&session, "user"), vec!["first"]);
    assert_eq!(turn_start_user_counts(&events), vec![0]);
    let (doc, dock) = mode.render_split(80);
    assert!(!has_line(&doc, "second"));
    assert!(!has_line(&doc, "third"));
    let pending = strip_terminal_sequences(&dock.join("\n"));
    let second_pos = pending.find("Follow-up: second").expect("second pending");
    let third_pos = pending.find("Follow-up: third").expect("third pending");
    assert!(second_pos < third_pos);
    assert_eq!(mode.restore_queued_messages(false), 0);
    let (_, dock_after_dequeue) = mode.render_split(80);
    assert!(strip_terminal_sequences(&dock_after_dequeue.join("\n")).contains("Follow-up: second"));

    release_tx.send(()).expect("release settle");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            mode.pump_turn().await;
            mode.poll_after_paint(waker);
            if idle_count(&events) == 3 && !mode.has_pending_turn() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all three turns settled");

    assert_eq!(
        message_texts(&session, "user"),
        vec!["first", "second", "third"]
    );
    assert_eq!(
        message_texts(&session, "assistant"),
        vec!["first reply", "second reply", "third reply"]
    );
    assert_eq!(turn_start_user_counts(&events), vec![0, 1, 2]);
    let (final_doc, final_dock) = mode.render_split(80);
    let final_pending = strip_terminal_sequences(&final_dock.join("\n"));
    assert!(!final_pending.contains("Follow-up: second"));
    assert!(!final_pending.contains("Follow-up: third"));
    assert!(has_line(&final_doc, "second"));
    assert!(has_line(&final_doc, "third"));
}

/// A mode whose first turn is over on screen but still held in `agent_settled`, with "second" typed
/// into that window.
async fn mode_with_a_prompt_typed_while_settling() -> (
    maho_interactive::interactive_mode::InteractiveMode,
    tempfile::TempDir,
    std::sync::Arc<maho_core::agent_session::AgentSession>,
    tokio::sync::oneshot::Sender<()>,
) {
    use maho_tui::utils::strip_terminal_sequences;
    use std::sync::{Arc, Mutex};
    let (mut mode, directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let gate = Arc::new(Mutex::new(Some((entered.clone(), release_rx))));
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:held-agent-settled>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::AgentSettled,
        vec![Arc::new(move |_event, _| {
            let slot = gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            Box::pin(async move {
                if let Some((entered, release_rx)) = slot {
                    entered.notify_one();
                    release_rx.await.expect("settle release");
                }
                Ok(maho_ext_api::EventResult::None)
            })
        })],
    );
    let mut runner = maho_ext_host::ExtensionRunner::new(
        vec![extension],
        Default::default(),
        Default::default(),
        session.extension_context(mode.extension_ui.clone()),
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

    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    mode.enqueue_submission("first", None);
    mode.pump_turn().await;
    let waker = std::task::Waker::noop();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut settled_entered = false;
        loop {
            mode.poll_after_paint(waker);
            mode.drain_events();
            settled_entered |= futures::poll!(entered_wait.as_mut()).is_ready();
            if settled_entered && mode.agent_idle {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first turn reached agent_settled and agent_idle");
    mode.enqueue_submission("second", None);
    mode.pump_turn().await;
    let (_, dock) = mode.render_split(80);
    assert!(strip_terminal_sequences(&dock.join("\n")).contains("Follow-up: second"));
    (mode, directory, session, release_tx)
}

#[tokio::test]
async fn escape_returns_a_prompt_typed_while_settling_to_the_editor() {
    let (mut mode, _directory, session, release) = mode_with_a_prompt_typed_while_settling().await;
    mode.handle_input_at("\x1b", 1);
    assert_eq!(mode.editor.editor.get_text(), "second");
    // The abort may already have dropped the held handler, so a closed receiver is fine.
    let _ = release.send(());
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while mode.has_pending_turn() {
            mode.pump_turn().await;
            mode.poll_after_paint(std::task::Waker::noop());
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the interrupted turn ends");
    mode.pump_turn().await;
    assert!(
        !mode.has_pending_turn(),
        "the interrupted prompt does not start a turn"
    );
    assert_eq!(
        session
            .messages()
            .iter()
            .filter(|message| message.role() == "user")
            .count(),
        1
    );
}

#[tokio::test]
async fn new_session_does_not_run_a_prompt_typed_while_the_old_one_settled() {
    let (mut mode, _directory, session, release) = mode_with_a_prompt_typed_while_settling().await;
    let before_id = session.session_id();
    mode.enqueue_submission("/new", None);
    mode.pump_turn().await;
    // The replacement may already have dropped the held handler, so a closed receiver is fine.
    let _ = release.send(());
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while session.session_id() == before_id
            || mode.has_pending_turn()
            || mode.has_parked_action_for_test()
        {
            mode.pump_turn().await;
            mode.poll_after_paint(std::task::Waker::noop());
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the session is replaced");
    mode.pump_turn().await;
    assert!(!mode.has_pending_turn());
    assert!(session.messages().is_empty());
    assert_eq!(mode.editor.editor.get_text(), "second");
}

#[tokio::test]
async fn escape_cancels_working_prompt_during_before_agent_start_and_clears_working_row() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let entered_hook = entered.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:hung-before-start-interactive>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![std::sync::Arc::new(move |_event, _| {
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
            session.extension_context(mode.extension_ui.clone()),
        ))
        .await;

    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    mode.enqueue_submission("hello world", None);
    mode.pump_turn().await;
    assert!(mode.has_pending_turn(), "turn is in flight");
    assert!(
        mode.working_frame(100.0).is_some(),
        "Working.. row is painted immediately"
    );

    let waker = std::task::Waker::noop();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            mode.poll_after_paint(waker);
            if futures::poll!(entered_wait.as_mut()).is_ready() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("prompt reached before_agent_start");

    // User presses ESC while `Working..` is visible during pre-agent preparation.
    mode.handle_filtered_runtime_input("\x1b", 200)
        .await
        .expect("escape input");
    // Repeated ESC must not drop the in-flight abort future either.
    mode.handle_filtered_runtime_input("\x1b", 210)
        .await
        .expect("second escape input");

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            mode.poll_after_paint(waker);
            if !mode.has_pending_turn() && mode.working_frame(300.0).is_none() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ESC must cancel pre-agent preparation and clear Working..");
    assert!(
        session.messages().is_empty(),
        "cancelled prompt must never start a model turn"
    );
}

#[tokio::test]
async fn new_session_during_working_prompt_with_parked_steer_replaces_session_and_clears_working() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let entered_hook = entered.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:hung-before-start-new-interactive>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![std::sync::Arc::new(move |_event, _| {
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
        session.extension_context(mode.extension_ui.clone()),
    );
    runner.set_runtime_factory(std::sync::Arc::new(move |context| {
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
    mode.enqueue_submission("first prompt", None);
    mode.pump_turn().await;
    let waker = std::task::Waker::noop();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            mode.poll_after_paint(waker);
            if futures::poll!(entered_wait.as_mut()).is_ready() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first prompt entered preparation");

    // Submit a second message while Working.. (parks a `park_prompt_enqueue`), then `/new`.
    mode.enqueue_submission("second steer message", None);
    mode.pump_turn().await;
    mode.enqueue_submission("/new", None);
    mode.pump_turn().await;

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            mode.poll_after_paint(waker);
            if session.session_id() != before_id
                && !mode.has_pending_turn()
                && !mode.has_parked_action_for_test()
                && mode.working_frame(400.0).is_none()
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("/new must not hang behind parked steer or pre-agent prompt and must clear Working..");
    assert!(
        session.messages().is_empty(),
        "stale steer message must not leak into the new session"
    );
}

#[tokio::test]
async fn escape_restores_unpolled_parked_prompt_enqueue_to_editor() {
    let (mut mode, _directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let entered_hook = entered.clone();
    let mut extension = maho_ext_api::LoadedExtension::new(
        "<inline:hung-before-start-restore>",
        session.cwd().into(),
        Default::default(),
    );
    extension.handlers.insert(
        maho_ext_api::EventKind::BeforeAgentStart,
        vec![std::sync::Arc::new(move |_event, _| {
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
            session.extension_context(mode.extension_ui.clone()),
        ))
        .await;

    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    mode.enqueue_submission("first", None);
    mode.pump_turn().await;
    let waker = std::task::Waker::noop();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            mode.poll_after_paint(waker);
            if futures::poll!(entered_wait.as_mut()).is_ready() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first prompt entered preparation");

    // Queue a second submission (parked, not yet painted/polled), then press ESC before paint.
    mode.enqueue_submission("queued before escape", None);
    mode.pump_turn().await;
    assert!(mode.has_parked_action_for_test());

    mode.handle_filtered_runtime_input("\x1b", 250)
        .await
        .expect("escape");
    assert_eq!(
        mode.editor.editor.get_text(),
        "queued before escape",
        "unpolled parked prompt must be restored to editor on ESC instead of firing after abort"
    );
    assert!(
        !mode.has_parked_action_for_test(),
        "restored parked prompt enqueue must be removed from parked_actions"
    );
}

/// senpi `e4a8434643`: a session trusted only implicitly re-checks its folder on /reload. `saved` seeds trust.json:
/// `None` no decision, `Some(Ok(trusted))` a saved decision, `Some(Err(text))` an unreadable file. Returns the
/// session's trust after the reload and the rendered screen.
async fn reload_with_implicit_trust(saved: Option<Result<bool, &str>>) -> (bool, String) {
    use maho_tui::tui::Component;
    let (mode, directory, session) = native_mode_with_session_and_provider_retaining_session(
        None,
        |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
        "faux",
        "faux-1",
        false,
    );
    drop(mode);
    let cwd = directory.path().to_string_lossy().into_owned();
    let config = directory.path().join(maho_core::config::config_dir_name());
    std::fs::create_dir_all(&config).expect("project config dir");
    std::fs::write(config.join("settings.json"), "{}").expect("trust-requiring project file");
    match saved {
        None => {}
        Some(Ok(trusted)) => maho_core::trust_manager::ProjectTrustStore::new(&cwd)
            .set(&cwd, Some(trusted))
            .expect("saved decision"),
        Some(Err(text)) => {
            std::fs::write(directory.path().join("trust.json"), text).expect("unreadable store");
        }
    }
    session.with_settings_manager_mut(|settings| settings.set_project_trusted(true));
    let mut mode = maho_interactive::interactive_mode::InteractiveMode::new_with_options(
        session.clone(),
        maho_interactive::theme::Theme::builtin(
            "dark",
            maho_interactive::theme::ColorMode::Truecolor,
        )
        .expect("theme"),
        std::rc::Rc::new(EditorHost),
        maho_interactive::interactive_mode::InteractiveModeOptions {
            auto_trust_on_reload_cwd: Some(cwd),
            ..Default::default()
        },
    );
    mode.submit("/reload", Default::default())
        .await
        .expect("reload");
    mode.submit_editor().await.expect("queued reload");
    (
        session.with_settings_manager(
            maho_core::settings_manager::SettingsManager::is_project_trusted,
        ),
        mode.render(120).join("\n"),
    )
}

#[tokio::test]
async fn reload_withdraws_an_implicit_trust_and_asks_when_no_decision_is_saved() {
    let (trusted, rendered) = reload_with_implicit_trust(None).await;
    assert!(!trusted);
    assert!(
        rendered.contains("Project trust"),
        "the /trust selector asks: {rendered}"
    );
}

#[tokio::test]
async fn reload_applies_a_saved_do_not_trust_without_asking() {
    let (trusted, rendered) = reload_with_implicit_trust(Some(Ok(false))).await;
    assert!(!trusted);
    assert!(!rendered.contains("Project trust"), "{rendered}");
}

#[tokio::test]
async fn reload_keeps_the_trust_a_saved_decision_grants() {
    let (trusted, rendered) = reload_with_implicit_trust(Some(Ok(true))).await;
    assert!(trusted);
    assert!(!rendered.contains("Project trust"), "{rendered}");
}

#[tokio::test]
async fn reload_withdraws_the_trust_and_warns_when_the_saved_decision_is_unreadable() {
    let (trusted, rendered) = reload_with_implicit_trust(Some(Err("{not json"))).await;
    assert!(!trusted);
    assert!(rendered.contains("Project trust withdrawn"), "{rendered}");
}
