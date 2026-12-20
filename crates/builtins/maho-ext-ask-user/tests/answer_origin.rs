//! Port of senpi `test/suite/ask-user-answer-origin.test.ts` (senpi#3888): the stored message and the
//! entry event, not frame-shaped prose, identify an engine answer.

#[path = "native_question/context.rs"]
mod context;

use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
use maho_core::agent_session::{
    AgentSession, AgentSessionConfig, ExecuteToolOptions, ExtensionBindings, PromptOptions,
};
use maho_ext_api::*;
use maho_ext_ask_user::{
    AskUser,
    registry::{get_pending_questions, unregister_pending_question},
};
use maho_ext_host::{
    ExtensionRunner,
    loader::{NativeExtensionFactory, load_extensions},
};
use serde_json::{Value, json};
use std::sync::Arc;

fn user_entry_text(entry: &Value) -> Option<String> {
    let message = &entry["message"];
    if message["role"] != "user" {
        return None;
    }
    match &message["content"] {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join(""),
        ),
        _ => None,
    }
}

fn session_user_entries(session: &AgentSession, prefix: &str) -> Vec<Value> {
    session
        .with_session_manager(|manager| manager.entries())
        .into_iter()
        .filter(|entry| entry["type"] == "message")
        .filter(|entry| user_entry_text(entry).is_some_and(|text| text.starts_with(prefix)))
        .collect();
}

#[tokio::test]
async fn async_answer_origin_details_persist_only_on_the_engine_delivery() {
    let root = tempfile::tempdir().expect("root");
    let project = root.path();
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("faux provider");
    let model = provider.get_model(Some("faux-1")).expect("faux model");
    provider.core.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("answer received", Default::default())
            .into(),
        maho_ai::providers::faux::faux_assistant_message(
            "ordinary text received",
            Default::default(),
        )
        .into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(project.join("models.json")),
            auth_path: Some(project.join("auth.json")),
            providers: Some(vec![provider.provider.clone()]),
            ..Default::default()
        },
    )
    .expect("runtime");
    let cwd = project.to_string_lossy().into_owned();
    let session = AgentSession::new(AgentSessionConfig {
        agent: maho_agent::Agent::new(maho_agent::AgentOptions {
            initial_state: Some(maho_agent::agent::PartialAgentState {
                model: Some(model),
                ..Default::default()
            }),
            stream_fn: Some(Arc::new(move |model, context, options| {
                streams.stream_simple(model, context, options.map(|options| options.simple))
            })),
            ..Default::default()
        }),
        session_manager: maho_core::session_manager::SessionManager::in_memory(&cwd, None, None),
        settings_manager: maho_core::settings_manager::SettingsManager::from_storage(
            Box::new(maho_core::settings_manager::InMemorySettingsStorage::default()),
            true,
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
    let loaded = load_extensions(
        vec![NativeExtensionFactory {
            path: "<ask-user-native>".into(),
            source_info: SourceInfo::default(),
            extension: Box::new(AskUser),
        }],
        project,
        ExtensionSessionProfile::default(),
    );
    assert!(
        loaded.errors.is_empty(),
        "factory errors: {:?}",
        loaded.errors
    );
    let (opened, mut opened_rx) = tokio::sync::mpsc::unbounded_channel();
    let (responses, response_rx) = tokio::sync::watch::channel(None);
    let ui = Arc::new(context::DecisionUi {
        opened,
        responses: response_rx,
        notices: Default::default(),
    });
    let mut event_context = context::create(&session, ui.clone());
    event_context.mode = ExtensionMode::Tui;
    let runner = ExtensionRunner::new(
        loaded.extensions,
        loaded.runtime,
        loaded.events,
        event_context,
    );
    session.set_extension_runner(runner).await;
    session
        .bind_extensions(ExtensionBindings {
            ui_context: Some(ui.clone() as Arc<dyn ExtensionUi>),
            mode: Some(ExtensionMode::Tui),
            ..Default::default()
        })
        .await;
    let (delivered_tx, mut delivered_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let _subscription = session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::EntryAppended { entry } = event
            && entry.kind == "message"
            && entry.data["message"]["role"] == "user"
        {
            let _ = delivered_tx.send(entry.data.clone());
        }
    }));
    let tool = session
        .get_active_tool_names()
        .into_iter()
        .find(|name| ["request_user_input", "ask_user_question"].contains(&name.as_str()))
        .expect("an active question tool");
    let args = if tool == "ask_user_question" {
        json!({"waitForAnswer":false,"questions":[{"header":"Choice","question":"Pick?","multiSelect":false,"options":[{"label":"A","description":"First"},{"label":"B","description":"Second"}]}]})
    } else {
        json!({"wait_for_answer":false,"questions":[{"id":"choice","header":"Choice","question":"Pick?","options":[{"label":"A","description":"First"},{"label":"B","description":"Second"}]}]})
    };
    let result = session
        .execute_tool(&tool, args, ExecuteToolOptions::default())
        .await
        .expect("the question is accepted");
    assert_eq!(result.details["accepted"], true, "{result:?}");
    let request = tokio::time::timeout(std::time::Duration::from_secs(5), opened_rx.recv())
        .await
        .expect("the question UI opens")
        .expect("the question UI opens");
    responses.send_replace(Some(QuestionResponse {
        status: QuestionStatus::Answered,
        answers: [(
            request.questions[0].id.clone(),
            QuestionAnswer {
                selected: vec![],
                text: Some("alpha".into()),
            },
        )]
        .into(),
        comment: None,
        unanswered: vec![],
        auto_resolved_after_ms: None,
        cancel_origin: None,
        resolved_by: None,
    }));
    let delivered = tokio::time::timeout(std::time::Duration::from_secs(5), delivered_rx.recv())
        .await
        .expect("the answer is delivered")
        .expect("the answer is delivered");
    let frame = user_entry_text(&delivered).expect("the delivered frame is user text");
    assert!(
        frame.starts_with("[Answer to question "),
        "unexpected frame: {frame}"
    );
    let expected_details = json!({"origin": "ask-user-answer", "requestId": request.request_id});
    assert_eq!(delivered["message"]["details"], expected_details);
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("the answer turn settles");
    // A user can type the exact same frame; that message must remain unmarked.
    session
        .prompt(&frame, PromptOptions::default())
        .await
        .expect("the typed frame is an ordinary prompt");
    tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_idle())
        .await
        .expect("the typed turn settles");
    let frames = session_user_entries(&session, "[Answer to question ");
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(frames[0], delivered);
    assert_eq!(frames[0]["message"]["details"], expected_details);
    assert!(frames[1]["message"].get("details").is_none(), "{frames:?}");
    for entry in get_pending_questions(&session.session_id()) {
        unregister_pending_question(&session.session_id(), &entry.request.request_id);
    }
    session.emit_session_shutdown(SessionReason::Quit).await;
    session.dispose().await;
}
