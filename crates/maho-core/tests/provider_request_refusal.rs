//! senpi#8465 (omo#10378): an extension that holds provider calls to a policy refuses one at the final dispatch
//! point, the `before_provider_request` hook every turn, retry and in-session fallback goes through. The providers
//! run the real Chat Completions adapter over a stubbed socket, so the hook fires where it does in production; only
//! the network is stubbed.

use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const USAGE_LIMIT: &str = "You've hit your session limit · resets 3pm";

const SETTINGS: &str = r#"{
    "retry": {
        "enabled": true,
        "baseDelayMs": 1,
        "maxRetries": 0,
        "modelFallback": true,
        "fallbackChains": {"faux-refusal/primary": ["faux-spare/spare"]}
    },
    "defaultThinkingLevel": "off",
    "compaction": {"enabled": true, "keepRecentTokens": 1, "reserveTokens": 0}
}"#;

#[derive(Default)]
struct Policy {
    refused: Vec<String>,
    throw_plain_error: bool,
    bundled_refusal: bool,
    seen_providers: Vec<String>,
}

struct Harness {
    session: maho_core::agent_session::AgentSession,
    policy: Arc<Mutex<Policy>>,
    answered: Arc<Mutex<Vec<String>>>,
    accept: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

fn completion_chunk(delta: serde_json::Value, finish_reason: Option<&str>) -> String {
    format!(
        "data: {}\n\n",
        serde_json::json!({
            "id": "c1",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        })
    )
}

fn completion_stream(text: &str) -> String {
    let mut body = completion_chunk(
        serde_json::json!({"role": "assistant", "content": text}),
        None,
    );
    body.push_str(&completion_chunk(serde_json::json!({}), Some("stop")));
    body.push_str("data: [DONE]\n\n");
    body
}

fn stub_network(
    listener: tokio::net::TcpListener,
    primary_fails: bool,
    answered: Arc<Mutex<Vec<String>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok((mut connection, _)) = listener.accept().await {
            let answered = answered.clone();
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let mut chunk = [0u8; 4096];
                let (request_line, body) = loop {
                    let count = connection.read(&mut chunk).await.expect("read");
                    if count == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&chunk[..count]);
                    if let Some(end) = bytes.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
                        let length = head
                            .lines()
                            .find_map(|line| {
                                line.split_once(':')
                                    .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                                    .map(|(_, value)| {
                                        value.trim().parse::<usize>().expect("length")
                                    })
                            })
                            .unwrap_or(0);
                        if bytes.len() >= end + 4 + length {
                            break (
                                head.lines().next().unwrap_or_default().to_owned(),
                                bytes[end + 4..end + 4 + length].to_vec(),
                            );
                        }
                    }
                };
                let provider = if request_line.contains("/refusal/") {
                    "faux-refusal"
                } else {
                    "faux-spare"
                };
                let payload: serde_json::Value =
                    serde_json::from_slice(&body).expect("request JSON");
                let model = payload["model"].as_str().unwrap_or_default().to_owned();
                answered
                    .lock()
                    .expect("answered")
                    .push(format!("{provider}/{model}"));
                let (status, content_type, response_body) =
                    if primary_fails && provider == "faux-refusal" {
                        (
                            "429 Too Many Requests",
                            "application/json",
                            serde_json::json!({
                                "error": {"message": USAGE_LIMIT, "type": "rate_limit_error"}
                            })
                            .to_string(),
                        )
                    } else {
                        (
                            "200 OK",
                            "text/event-stream",
                            completion_stream(&format!("answered by {model}")),
                        )
                    };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len()
                );
                connection
                    .write_all(response.as_bytes())
                    .await
                    .expect("response");
            });
        }
    })
}

fn model_config(
    provider: &str,
    base_url: &str,
    model_id: &str,
) -> maho_core::provider_composer::ProviderConfigInput {
    maho_core::provider_composer::ProviderConfigInput {
        config: maho_core::model_config_schema::ModelsJsonProvider {
            api: Some("openai-completions".into()),
            base_url: Some(base_url.to_owned()),
            api_key: Some(maho_core::config_reference_resolver::ConfigValue::String(
                "test-key".into(),
            )),
            models: Some(vec![maho_core::model_config_schema::ModelsJsonModel {
                id: model_id.into(),
                name: Some(provider.into()),
                reasoning: Some(false),
                input: Some(vec![maho_ai::types::InputModality::Text]),
                cost: Some(maho_ai::types::ModelCost {
                    input: 0.0,
                    output: 0.0,
                    ..Default::default()
                }),
                context_window: Some(128_000.0),
                max_tokens: Some(4_096.0),
                ..Default::default()
            }]),
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn session_with_policy(primary_fails: bool) -> Harness {
    maho_ai::api_registry::register_builtin_api_provider(
        "openai-completions",
        maho_ai::api::openai_completions_lazy::open_ai_completions_api(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = listener.local_addr().expect("address");
    let dir = tempfile::tempdir().expect("isolated SDK");
    let cwd = dir.path().to_string_lossy().into_owned();
    let mut runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            providers: Some(Vec::new()),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    runtime
        .register_provider(
            "faux-refusal",
            model_config(
                "faux-refusal",
                &format!("http://{address}/refusal/v1"),
                "primary",
            ),
        )
        .expect("primary provider");
    runtime
        .register_provider(
            "faux-spare",
            model_config("faux-spare", &format!("http://{address}/spare/v1"), "spare"),
        )
        .expect("spare provider");
    let answered = Arc::new(Mutex::new(Vec::new()));
    let accept = stub_network(listener, primary_fails, answered.clone());
    let policy = Arc::new(Mutex::new(Policy::default()));
    let handler_policy = policy.clone();
    let factory = maho_ext_host::loader::NativeAsyncExtensionFactory {
        path: "provider-request-refusal".into(),
        source_info: Default::default(),
        factory: Arc::new(move |api| {
            let policy = handler_policy.clone();
            api.on(
                maho_ext_api::EventKind::BeforeProviderRequest,
                Arc::new(move |event, _| {
                    let policy = policy.clone();
                    Box::pin(async move {
                        let maho_ext_api::ExtensionEvent::BeforeProviderRequest { model, .. } =
                            event
                        else {
                            panic!("payload event");
                        };
                        let provider = model
                            .as_ref()
                            .map(|model| model.provider.clone())
                            .unwrap_or_else(|| "<none>".into());
                        let (throw_plain_error, bundled_refusal, refused) = {
                            let mut policy = policy.lock().expect("policy");
                            policy.seen_providers.push(provider.clone());
                            (
                                policy.throw_plain_error,
                                policy.bundled_refusal,
                                policy.refused.contains(&provider),
                            )
                        };
                        if throw_plain_error {
                            return Err(maho_ext_api::ExtensionFailure::new(
                                "an ordinary handler failure",
                            ));
                        }
                        if refused && bundled_refusal {
                            // A refusal class an extension bundles itself: same name, built by hand.
                            return Err(maho_ext_api::ExtensionFailure::classified(
                                format!("provider {provider} is not allowed"),
                                Some(maho_ext_api::PROVIDER_REQUEST_REFUSED_CLASS.to_owned()),
                                None,
                            ));
                        }
                        if refused {
                            return Err(maho_ext_api::ExtensionFailure::from(
                                maho_ext_api::ProviderRequestRefusedError::new(format!(
                                    "provider {provider} is not allowed"
                                )),
                            ));
                        }
                        Ok(maho_ext_api::EventResult::None)
                    })
                }),
            );
            Box::pin(async { Ok(()) })
        }),
    };
    let primary = runtime
        .get_model("faux-refusal", "primary")
        .expect("primary model");
    let settings_manager = maho_core::settings_manager::SettingsManager::from_storage(
        Box::new(
            maho_core::settings_manager::InMemorySettingsStorage::with_global_content(
                SETTINGS.to_owned(),
            ),
        ),
        true,
    );
    let session = maho_core::sdk::create_agent_session(maho_core::sdk::CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(cwd.clone()),
        model: Some(primary),
        model_runtime: Some(runtime),
        settings_manager: Some(settings_manager),
        extension_factories: vec![factory],
        tools: Some(Vec::new()),
        session_manager: Some(maho_core::session_manager::SessionManager::in_memory(
            &cwd, None, None,
        )),
        ..Default::default()
    })
    .await
    .expect("native SDK")
    .session;
    Harness {
        session,
        policy,
        answered,
        accept,
        _dir: dir,
    }
}

struct LastAssistant {
    text: String,
    stop_reason: Option<String>,
    error_message: Option<String>,
}

fn last_assistant(session: &maho_core::agent_session::AgentSession) -> LastAssistant {
    let assistant = session
        .messages()
        .into_iter()
        .rev()
        .find_map(|message| match message {
            maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(assistant)) => {
                Some(assistant)
            }
            _ => None,
        });
    let Some(assistant) = assistant else {
        return LastAssistant {
            text: String::new(),
            stop_reason: None,
            error_message: None,
        };
    };
    let text = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            maho_ai::types::ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let stop_reason = match assistant.stop_reason {
        maho_ai::types::StopReason::Error => Some("error".to_owned()),
        maho_ai::types::StopReason::Aborted => Some("aborted".to_owned()),
        _ => None,
    };
    LastAssistant {
        text,
        stop_reason,
        error_message: assistant.error_message.clone(),
    }
}

async fn prompt(session: &maho_core::agent_session::AgentSession, text: &str) {
    match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        session.prompt(text, maho_core::agent_session::PromptOptions::default()),
    )
    .await
    .expect("bounded prompt")
    {
        Ok(_) => {}
        // A turn that ends on a provider error may surface it through the prompt result instead of only
        // the assistant message; the assertions read the recorded assistant message either way.
        Err(error) => assert!(!error.is_empty(), "a prompt error carries a message"),
    }
}

#[tokio::test]
async fn refusing_every_provider_of_the_chain_sends_nothing_and_ends_the_turn_with_the_refusal() {
    let harness = session_with_policy(false).await;
    {
        let mut policy = harness.policy.lock().expect("policy");
        policy.refused.push("faux-refusal".into());
        policy.refused.push("faux-spare".into());
    }
    prompt(&harness.session, "go").await;
    assert!(
        harness.answered.lock().expect("answered").is_empty(),
        "no request reaches a refused provider"
    );
    assert_eq!(
        harness.policy.lock().expect("policy").seen_providers,
        ["faux-refusal", "faux-spare"]
    );
    let last = last_assistant(&harness.session);
    assert_eq!(last.stop_reason.as_deref(), Some("error"));
    assert!(
        last.error_message
            .as_deref()
            .is_some_and(|error| error.contains("provider faux-spare is not allowed")),
        "{:?}",
        last.error_message
    );
    harness.session.dispose().await;
    harness.accept.abort();
}

#[tokio::test]
async fn a_narrowed_policy_never_sends_the_refused_request_and_the_turn_moves_to_the_listed_fallback()
 {
    let harness = session_with_policy(false).await;
    prompt(&harness.session, "first").await;
    assert_eq!(last_assistant(&harness.session).text, "answered by primary");
    harness
        .policy
        .lock()
        .expect("policy")
        .refused
        .push("faux-refusal".into());
    prompt(&harness.session, "second").await;
    assert_eq!(
        harness.answered.lock().expect("answered").as_slice(),
        ["faux-refusal/primary", "faux-spare/spare"]
    );
    assert_eq!(
        harness.policy.lock().expect("policy").seen_providers,
        ["faux-refusal", "faux-refusal", "faux-spare"]
    );
    assert_eq!(last_assistant(&harness.session).text, "answered by spare");
    harness.session.dispose().await;
    harness.accept.abort();
}

#[tokio::test]
async fn a_refused_spare_is_never_sent_when_the_primary_hits_a_usage_limit() {
    let harness = session_with_policy(true).await;
    harness
        .policy
        .lock()
        .expect("policy")
        .refused
        .push("faux-spare".into());
    prompt(&harness.session, "go").await;
    assert_eq!(
        harness.answered.lock().expect("answered").as_slice(),
        ["faux-refusal/primary"]
    );
    assert_eq!(
        harness.policy.lock().expect("policy").seen_providers,
        ["faux-refusal", "faux-spare"]
    );
    let last = last_assistant(&harness.session);
    assert!(
        last.error_message
            .as_deref()
            .is_some_and(|error| error.contains("provider faux-spare is not allowed")),
        "{:?}",
        last.error_message
    );
    harness.session.dispose().await;
    harness.accept.abort();
}

#[tokio::test]
async fn an_ordinary_handler_failure_still_sends_the_request() {
    let harness = session_with_policy(false).await;
    harness.policy.lock().expect("policy").throw_plain_error = true;
    prompt(&harness.session, "go").await;
    assert_eq!(
        harness.answered.lock().expect("answered").as_slice(),
        ["faux-refusal/primary"]
    );
    assert_eq!(last_assistant(&harness.session).text, "answered by primary");
    harness.session.dispose().await;
    harness.accept.abort();
}

// senpi#8465: a summary of the whole conversation goes to the provider the policy just removed unless it passes
// the hook.
#[tokio::test]
async fn a_refused_provider_never_receives_the_compaction_summary() {
    let harness = session_with_policy(false).await;
    prompt(&harness.session, "first").await;
    prompt(&harness.session, "second").await;
    {
        let mut policy = harness.policy.lock().expect("policy");
        policy.refused.push("faux-refusal".into());
        policy.seen_providers.clear();
    }
    let compaction = harness.session.compact(None).await;
    // senpi#9308: as for a turn, the listed fallback answers what the refused provider never got.
    compaction.expect("the listed fallback summarizes");
    let answered = harness.answered.lock().expect("answered").clone();
    assert_eq!(
        answered[..2],
        ["faux-refusal/primary", "faux-refusal/primary"]
    );
    assert!(
        answered.len() > 2
            && answered[2..]
                .iter()
                .all(|model| model == "faux-spare/spare"),
        "{answered:?}"
    );
    let seen = harness
        .policy
        .lock()
        .expect("policy")
        .seen_providers
        .clone();
    assert_eq!(
        seen.first().map(String::as_str),
        Some("faux-refusal"),
        "the hook judged the summary request"
    );
    assert_eq!(seen.last().map(String::as_str), Some("faux-spare"));
    harness.session.dispose().await;
    harness.accept.abort();
}

#[tokio::test]
async fn a_refused_provider_never_receives_a_branch_summary() {
    let harness = session_with_policy(false).await;
    prompt(&harness.session, "first").await;
    prompt(&harness.session, "second").await;
    let first_message_id = harness
        .session
        .with_session_manager(|manager| {
            manager
                .entries()
                .into_iter()
                .find(|entry| entry["type"] == "message")
                .and_then(|entry| entry["id"].as_str().map(str::to_owned))
        })
        .expect("first message entry");
    {
        let mut policy = harness.policy.lock().expect("policy");
        policy.refused.push("faux-refusal".into());
        policy.seen_providers.clear();
    }
    let navigation = harness
        .session
        .navigate_tree(
            &first_message_id,
            maho_core::agent_session::TreeNavigationOptions {
                summarize: Some(true),
                ..Default::default()
            },
        )
        .await;
    navigation.expect("the listed fallback summarizes");
    assert_eq!(
        harness.answered.lock().expect("answered").as_slice(),
        [
            "faux-refusal/primary",
            "faux-refusal/primary",
            "faux-spare/spare"
        ]
    );
    assert_eq!(
        harness.policy.lock().expect("policy").seen_providers,
        ["faux-refusal", "faux-spare"]
    );
    harness.session.dispose().await;
    harness.accept.abort();
}

#[tokio::test]
async fn an_extension_that_bundles_its_own_refusal_class_also_stops_the_request() {
    let harness = session_with_policy(false).await;
    {
        let mut policy = harness.policy.lock().expect("policy");
        policy.bundled_refusal = true;
        policy.refused.push("faux-refusal".into());
        policy.refused.push("faux-spare".into());
    }
    prompt(&harness.session, "go").await;
    assert!(
        harness.answered.lock().expect("answered").is_empty(),
        "a bundled refusal class refuses the same way"
    );
    let last = last_assistant(&harness.session);
    assert!(
        last.error_message
            .as_deref()
            .is_some_and(|error| error.contains("provider faux-spare is not allowed")),
        "{:?}",
        last.error_message
    );
    harness.session.dispose().await;
    harness.accept.abort();
}

/// senpi#9308: a branch summary is something the person can repeat, so its refusal is not counted against the
/// model, even under a policy where a turn skips a model this session saw fail.
#[tokio::test]
async fn a_refused_branch_summary_does_not_count_the_provider_as_down() {
    let harness = session_with_policy(false).await;
    harness.session.with_settings_manager_mut(|settings| {
        settings.apply_overrides(&serde_json::Map::from_iter([(
            "retry".to_owned(),
            serde_json::json!({"fallbackRevertPolicy": "cooldown-expiry"}),
        )]))
    });
    prompt(&harness.session, "first").await;
    prompt(&harness.session, "second").await;
    let first_message_id = harness
        .session
        .with_session_manager(|manager| {
            manager
                .entries()
                .into_iter()
                .find(|entry| entry["type"] == "message")
                .and_then(|entry| entry["id"].as_str().map(str::to_owned))
        })
        .expect("first message entry");
    harness
        .policy
        .lock()
        .expect("policy")
        .refused
        .push("faux-refusal".into());
    harness
        .session
        .navigate_tree(
            &first_message_id,
            maho_core::agent_session::TreeNavigationOptions {
                summarize: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("the listed fallback summarizes");

    harness.policy.lock().expect("policy").refused.clear();
    prompt(&harness.session, "third").await;

    assert_eq!(
        harness
            .answered
            .lock()
            .expect("answered")
            .last()
            .map(String::as_str),
        Some("faux-refusal/primary")
    );
    harness.session.dispose().await;
    harness.accept.abort();
}
