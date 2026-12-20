#[path = "native_question/context.rs"]
mod context;

use maho_ai::providers::faux::{
    FauxAssistantMessageOptions, RegisterFauxProviderOptions, faux_assistant_message,
    faux_provider, faux_streams, faux_tool_call,
};
use maho_core::agent_session::{
    AgentSession, AgentSessionConfig, ExtensionBindings, PromptOptions,
};
use maho_ext_api::*;
use maho_ext_ask_user::AskUser;
use maho_ext_host::{
    ExtensionRunner,
    loader::{NativeExtensionFactory, load_extensions},
};
use serde_json::{Map, Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// The `wait` tool holds the running turn until the test releases it, so the ask-user answer is
/// delivered while the session is streaming (a steer).
struct WaitTool {
    waiting: tokio::sync::mpsc::UnboundedSender<()>,
    release: Arc<tokio::sync::Notify>,
}
impl Extension for WaitTool {
    fn register(&self, api: &mut ExtensionApi) {
        let waiting = self.waiting.clone();
        let release = self.release.clone();
        api.register_tool(ToolDefinition::new(
            "wait",
            "Hold the running turn until the answer is queued",
            json!({"type": "object", "properties": {}}),
            Arc::new(move |_| {
                let waiting = waiting.clone();
                let release = release.clone();
                Box::pin(async move {
                    let _ = waiting.send(());
                    let _ =
                        tokio::time::timeout(std::time::Duration::from_secs(5), release.notified())
                            .await;
                    Ok(ToolResult {
                        content: vec![ToolContent::Text {
                            text: "released".into(),
                            audience: None,
                        }],
                        details: None,
                        structured_content: None,
                        is_error: None,
                    })
                })
            }),
        ));
    }
}

fn message_text(message: &Value) -> String {
    let content = &message["content"];
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    content
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

async fn scenario(steer: bool) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let root = tempfile::tempdir()?;
    let project = root.path();
    let cwd = project.to_string_lossy().into_owned();
    let session_dir = project.join("sessions");
    let session_dir = session_dir.to_string_lossy().into_owned();
    let provider = faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(0.0),
        ..Default::default()
    })?;
    let model = provider
        .get_model(Some("faux-1"))
        .ok_or("Missing faux model")?;
    let streams = faux_streams(provider.core.clone());
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(project.join("models.json")),
            auth_path: Some(project.join("auth.json")),
            providers: Some(vec![provider.provider.clone()]),
            ..Default::default()
        },
    )?;
    let mut responses: Vec<maho_ai::providers::faux::FauxResponseStep> = vec![
        faux_assistant_message(
            faux_tool_call(
                "ask_user_question",
                json!({
                    "questions": [{
                        "header": "Name",
                        "question": "Which name?",
                        "multiSelect": false,
                        "options": [
                            {"label": "A", "description": "First"},
                            {"label": "B", "description": "Second"}
                        ]
                    }],
                    "waitForAnswer": false,
                })
                .as_object()
                .ok_or("ask arguments")?
                .clone(),
                Some("ask-call"),
            ),
            FauxAssistantMessageOptions {
                stop_reason: Some(maho_ai::types::StopReason::ToolUse),
                timestamp: Some(0),
                ..Default::default()
            },
        )
        .into(),
    ];
    if steer {
        responses.push(
            faux_assistant_message(
                faux_tool_call("wait", Map::new(), Some("wait-call")),
                FauxAssistantMessageOptions {
                    stop_reason: Some(maho_ai::types::StopReason::ToolUse),
                    timestamp: Some(0),
                    ..Default::default()
                },
            )
            .into(),
        );
    }
    for text in [
        "question accepted",
        "answer received",
        "ordinary text received",
    ] {
        responses.push(
            faux_assistant_message(
                text,
                FauxAssistantMessageOptions {
                    timestamp: Some(0),
                    ..Default::default()
                },
            )
            .into(),
        );
    }
    provider.set_responses(responses);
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
        session_manager: maho_core::session_manager::SessionManager::create(
            &cwd,
            Some(&session_dir),
            None,
        ),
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
    })?;
    let (opened, mut opened_rx) = tokio::sync::mpsc::unbounded_channel();
    let (responses, response_rx) = tokio::sync::watch::channel::<Option<QuestionResponse>>(None);
    let ui = Arc::new(context::DecisionUi {
        opened,
        responses: response_rx,
        notices: Default::default(),
    });
    let (waiting, mut waiting_rx) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let loaded = load_extensions(
        vec![
            NativeExtensionFactory {
                path: "<ask-user-native>".into(),
                source_info: SourceInfo::default(),
                extension: Box::new(AskUser),
            },
            NativeExtensionFactory {
                path: "<wait-tool>".into(),
                source_info: SourceInfo::default(),
                extension: Box::new(WaitTool {
                    waiting,
                    release: release.clone(),
                }),
            },
        ],
        project,
        ExtensionSessionProfile::default(),
    );
    if !loaded.errors.is_empty() {
        return Err(format!("Factory errors: {:?}", loaded.errors).into());
    }
    let mut event_context = context::create(&session, ui.clone());
    let actions = session.extension_context_actions();
    event_context.mode = ExtensionMode::Rpc;
    event_context.is_idle_fn = Arc::new(move || actions.is_idle());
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
            mode: Some(ExtensionMode::Rpc),
            ..Default::default()
        })
        .await;
    let active = session.get_active_tool_names();
    for tool in ["ask_user_question", "wait"] {
        if !active.iter().any(|name| name.as_str() == tool) {
            return Err(format!("missing active tool {tool}: {active:?}").into());
        }
    }
    let (queued, mut queued_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (delivered, mut delivered_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let (idle, mut idle_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let answering = Arc::new(AtomicBool::new(false));
    let answering_for_events = answering.clone();
    let _subscription = session.subscribe(Arc::new(move |event| match event {
        AgentSessionEvent::AgentIdle => {
            if answering_for_events.load(Ordering::SeqCst) {
                let _ = idle.send(());
            }
        }
        AgentSessionEvent::QueueUpdate { steering, .. } if !steering.is_empty() => {
            let _ = queued.send(());
        }
        AgentSessionEvent::EntryAppended { entry } => {
            let message = &entry.data["message"];
            if entry.kind == "message"
                && message["role"] == "user"
                && message_text(message).starts_with("[Answer to question ")
            {
                let _ = delivered.send(entry.data.clone());
            }
        }
        _ => {}
    }));
    let outcome: Result<(), Box<dyn std::error::Error + Send + Sync>> = async {
        let mut run = {
            let session = session.clone();
            tokio::spawn(async move { session.prompt("start", PromptOptions::default()).await })
        };
        let request = tokio::time::timeout(std::time::Duration::from_secs(5), opened_rx.recv())
            .await?
            .ok_or("UI did not open")?;
        if steer {
            tokio::time::timeout(std::time::Duration::from_secs(5), waiting_rx.recv())
                .await?
                .ok_or("wait tool did not start")?;
        } else {
            (&mut run).await??;
            session.wait_for_idle().await;
            if session.is_streaming() {
                return Err("session still streaming after the first turn".into());
            }
        }
        answering.store(true, Ordering::SeqCst);
        responses.send_replace(Some(QuestionResponse {
            status: QuestionStatus::Answered,
            answers: [(
                request.questions[0].id.clone(),
                QuestionAnswer {
                    selected: vec!["A".into()],
                    text: None,
                },
            )]
            .into(),
            comment: None,
            unanswered: vec![],
            auto_resolved_after_ms: None,
            cancel_origin: None,
            resolved_by: None,
        }));
        if steer {
            tokio::time::timeout(std::time::Duration::from_secs(5), queued_rx.recv())
                .await?
                .ok_or("answer was not queued as steering")?;
            release.notify_one();
        }
        let rpc_entry =
            tokio::time::timeout(std::time::Duration::from_secs(5), delivered_rx.recv())
                .await?
                .ok_or("delivered answer entry was not appended")?;
        if steer {
            (&mut run).await??;
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), idle_rx.recv())
            .await?
            .ok_or("session never went idle after the answer")?;
        session.wait_for_idle().await;
        let frame = message_text(&rpc_entry["message"]);
        // A user can type the exact same frame; that message must remain unmarked.
        session.prompt(&frame, PromptOptions::default()).await?;
        session.wait_for_idle().await;
        let session_file = session
            .session_file()
            .ok_or("expected a persisted session")?;
        let content = std::fs::read_to_string(&session_file)?;
        let entries = content
            .trim()
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<Value>, _>>()?;
        let frames = entries
            .iter()
            .copied()
            .filter(|entry| {
                entry["type"] == "message"
                    && entry["message"]["role"] == "user"
                    && message_text(&entry["message"]) == frame
            })
            .collect::<Vec<_>>();
        if frames.len() != 2 {
            return Err(format!("expected two persisted frames, got {}", frames.len()).into());
        }
        if *frames[0] != rpc_entry {
            return Err(format!(
                "persisted frame differs from the RPC entry: rpc={rpc_entry} file={}",
                frames[0]
            )
            .into());
        }
        let expected = json!({"origin": "ask-user-answer", "requestId": request.request_id});
        if frames[0]["message"].get("details") != Some(&expected) {
            return Err(format!(
                "answer frame details: {:?}, expected {expected}",
                frames[0]["message"].get("details")
            )
            .into());
        }
        if frames[1]["message"].get("details").is_some() {
            return Err(format!("typed frame gained details: {}", frames[1]["message"]).into());
        }
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    }
    .await;
    session.emit_session_shutdown(SessionReason::Quit).await;
    session.dispose().await;
    let _ = root.close();
    outcome
}

#[tokio::test]
async fn answer_origin_persists_for_follow_up_delivery_only() {
    scenario(false).await.expect("answer origin");
}

#[tokio::test]
async fn answer_origin_persists_for_steer_delivery_only() {
    scenario(true).await.expect("answer origin");
}
