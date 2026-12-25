use super::*;
use std::sync::Arc;
use std::time::Duration;

#[test]
fn haiku_55_uses_adaptive_xhigh_without_disabled_thinking() -> anyhow::Result<()> {
    let mut model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Anthropic fixture"))?;
    model.id = "claude-haiku-5-5".into();
    model.compat = None;
    model.thinking_level_map = None;
    assert!(supports_adaptive_thinking(&model));
    assert_eq!(
        map_thinking_level_to_effort(&model, Some(ThinkingLevel::Xhigh)),
        "xhigh"
    );
    let mut options = StreamOptions::default();
    options.extra.insert("thinkingEnabled".into(), json!(false));
    let params = build_params(
        &model,
        &Context::default(),
        &options,
        "text",
        BuildReplay::default(),
        false,
    )
    .map_err(anyhow::Error::msg)?;
    assert_ne!(
        params.get("thinking").and_then(|value| value.get("type")),
        Some(&json!("disabled"))
    );
    Ok(())
}

#[tokio::test]
async fn expired_search_retries_and_remembers_only_for_its_session() -> anyhow::Result<()> {
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let requests = captured.clone();
    let app = axum::Router::new().route("/v1/messages", axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
        let requests = requests.clone();
        async move {
            let native = body["messages"][0]["content"][0]["type"] == "web_search_tool_result";
            requests.lock().unwrap_or_else(|p| p.into_inner()).push(body);
            if native {
                (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error":{"type":"invalid_request_error","message":"messages.0.content.0: Invalid `encrypted_content` in `search_result` block"}})))
            } else {
                (axum::http::StatusCode::OK, axum::Json(json!({})))
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Anthropic fixture"))?;
    model.base_url = format!("http://{address}");
    let mut options = StreamOptions::default();
    options.request.on_payload = Some(Arc::new(|payload, _, _| {
        let mut payload = payload.clone();
        payload["messages"] = json!([{"role":"assistant","content":[{"type":"web_search_tool_result","tool_use_id":"expired","content":[]}]}]);
        Some(payload)
    }));
    let context = Context::default();
    let client = create_client(&model, &context, &options, Some("key"), None, None);
    let replay = Mutex::new("text");
    let omitted_tools = Mutex::new(0);
    let key = unsigned_thinking_fallback_key(&model, Some("expiry-test"));
    LazyLock::force(&UNSIGNED_THINKING_CLEANUP);
    for _ in 0..2 {
        tokio::time::timeout(
            Duration::from_secs(5),
            attempt_request(
                &model,
                &context,
                &client,
                &options,
                Some("key"),
                RequestReplay {
                    unsigned_thinking: &replay,
                    fallback_key: key.as_deref(),
                    omitted_tools: &omitted_tools,
                },
                &Mutex::new(None),
            ),
        )
        .await?
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    }
    assert_eq!(captured.lock().unwrap_or_else(|p| p.into_inner()).len(), 3);
    let prefix = format!("{}\0", key.as_deref().unwrap_or_default());
    assert!(
        EXPIRED_WEB_SEARCH_REPLAYS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&format!("{prefix}expired"))
    );
    crate::session_resources::cleanup_session_resources(Some("expiry-test"))?;
    assert!(
        !EXPIRED_WEB_SEARCH_REPLAYS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|key| key.starts_with(&prefix))
    );
    server.abort();
    Ok(())
}

// senpi#8628: past four cache_control markers the request builder drops the oldest turn markers.
#[test]
fn build_params_caps_replayed_cache_markers_at_four() -> anyhow::Result<()> {
    let model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Anthropic fixture"))?;
    let mut assistant = create_output(&model, &StreamOptions::default());
    assistant.content = (0..6)
        .map(|index| {
            crate::types::ContentBlock::ProviderNative(crate::types::ProviderNativeContent {
                subtype: "container_upload".into(),
                raw: json!({
                    "type": "container_upload",
                    "file_id": format!("file_{index}"),
                    "cache_control": { "type": "ephemeral" }
                }),
            })
        })
        .collect();
    assistant.stop_reason = StopReason::Stop;
    let context = Context {
        messages: vec![
            Message::User(crate::types::UserMessage {
                content: UserContent::Text("upload".into()),
                timestamp: 1,
                client_message_id: None,
                client_turn_id: None,
                details: None,
                prompt_cache_breakpoint: None,
            }),
            Message::Assistant(Arc::new(assistant)),
            Message::User(crate::types::UserMessage {
                content: UserContent::Text("continue".into()),
                timestamp: 2,
                client_message_id: None,
                client_turn_id: None,
                details: None,
                prompt_cache_breakpoint: None,
            }),
        ],
        ..Context::default()
    };
    let params = build_params(
        &model,
        &context,
        &StreamOptions::default(),
        "text",
        BuildReplay::default(),
        false,
    )
    .map_err(anyhow::Error::msg)?;
    let replayed = params
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "container_upload")
        .count();
    assert_eq!(replayed, 6, "every native block replays");
    assert_eq!(
        crate::api::anthropic_cache_breakpoints::count_cache_breakpoints(&params),
        crate::api::anthropic_cache_breakpoints::MAX_ANTHROPIC_CACHE_BREAKPOINTS
    );
    Ok(())
}

// senpi#8792: the stream's provider diagnostic reads the unified-status header off a 429.
#[tokio::test]
async fn a_rejected_unified_429_ends_the_stream_with_a_quota_diagnostic_and_its_reset()
-> anyhow::Result<()> {
    let app = axum::Router::new().route(
        "/v1/messages",
        axum::routing::post(|| async {
            (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                [
                    ("anthropic-ratelimit-unified-status", "rejected"),
                    ("anthropic-ratelimit-unified-reset", "4000000000"),
                ],
                axum::Json(json!({
                    "type": "error",
                    "error": { "type": "rate_limit_error", "message": "Rate limited" }
                })),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Anthropic fixture"))?;
    model.base_url = format!("http://{address}");
    let mut options = StreamOptions::default();
    options.request.api_key = Some("key".into());
    options.request.max_retries = Some(0);
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        stream(&model, &Context::default(), Some(options)).result(),
    )
    .await?
    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    server.abort();
    assert_eq!(output.stop_reason, StopReason::Error);
    let diagnostic = output
        .provider_diagnostic
        .ok_or_else(|| anyhow::anyhow!("missing provider diagnostic"))?;
    assert_eq!(
        diagnostic.category,
        crate::types::ProviderDiagnosticCategory::Quota
    );
    assert_eq!(diagnostic.http_status, Some(429));
    assert_eq!(diagnostic.resets_at, Some(4_000_000_000_000));
    Ok(())
}

const RECOVERY_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
const RECOVERY_FOREIGN: &str = "sig-foreign";

fn recovery_gateway_model(managed_effort: bool) -> Model {
    let mut model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .expect("Anthropic fixture");
    model.id = if managed_effort {
        "claude-opus-5-5"
    } else {
        "claude-mythos-5-2"
    }
    .into();
    model.provider = "custom-gateway".into();
    let compat: crate::types::ModelCompat = serde_json::from_value(json!({
        "forceAdaptiveThinking": true,
        "supportsMidConvoEffort": managed_effort
    }))
    .expect("compat");
    model.compat = Some(compat);
    model
}

// The poisoned turn is `model`'s own: another model's signed thinking is dropped before it is sent.
fn recovery_poisoned_context(model: &Model) -> Context {
    serde_json::from_value(json!({
        "systemPrompt": "Updated instructions",
        "tools": [{ "name": "read", "description": "Read a file", "parameters": {"type":"object","properties":{}} }],
        "messages": [
            {"role":"user","content":"read a.txt","timestamp":1},
            {
                "role":"assistant",
                "content":[
                    {"type":"thinking","thinking":"earlier reasoning","thinkingSignature":RECOVERY_FOREIGN},
                    {"type":"toolCall","id":"toolu_read","name":"read","arguments":{"path":"a.txt"}}
                ],
                "api":"anthropic-messages",
                "provider":model.provider,
                "model":model.id,
                "responseId":"msg_persisted_2",
                "usage":{
                    "input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,
                    "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}
                },
                "stopReason":"toolUse",
                "timestamp":2
            },
            {
                "role":"toolResult",
                "toolCallId":"toolu_read",
                "toolName":"read",
                "content":[{"type":"text","text":"file body"}],
                "isError":false,
                "timestamp":3
            },
            {"role":"user","content":"summarize it","timestamp":4}
        ]
    }))
    .expect("poisoned context")
}

fn recovery_sse() -> axum::response::Response {
    use axum::response::IntoResponse;
    let events = [
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_fresh\",\"model\":\"claude-opus-5-5\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    ];
    ([("content-type", "text/event-stream")], events.concat()).into_response()
}

fn recovery_rejection(message: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        axum::http::StatusCode::BAD_REQUEST,
        axum::Json(json!({
            "type":"error",
            "error":{"type":"invalid_request_error","message":message}
        })),
    )
        .into_response()
}

fn recovery_mismatch() -> axum::response::Response {
    recovery_rejection(
        "messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation.",
    )
}

fn recovery_control_refused() -> axum::response::Response {
    recovery_rejection("thinking.block_binding: Extra inputs are not permitted")
}

fn recovery_stream_options(session_id: &str) -> StreamOptions {
    let mut options = StreamOptions::default();
    options.request.api_key = Some("test-key".into());
    options.request.max_retries = Some(0);
    options.cache_retention = Some(CacheRetention::None);
    options.session_id = Some(session_id.into());
    options.extra.insert("thinkingEnabled".into(), json!(true));
    options
}

// The warm request asks under the betas the session's next turn sends, so it carries the binding control
// until that session's gateway refuses it.
#[test]
fn warm_params_follow_the_sessions_binding_control() -> anyhow::Result<()> {
    let model = recovery_gateway_model(true);
    let context = recovery_poisoned_context(&model);
    let session = "gateway-warm-binding";
    let options = recovery_stream_options(session);
    let binds = || {
        build_anthropic_warm_prompt_cache_params(&model, &context, Some(&options))["betas"]
            .as_array()
            .is_some_and(|betas| betas.contains(&json!(RECOVERY_BINDING_BETA)))
    };
    assert!(binds());
    crate::api::anthropic_thinking_binding::ThinkingBindingRecovery::new(
        unsigned_thinking_fallback_key(&model, Some(session)),
    )
    .refuse_binding();
    assert!(!binds());
    crate::session_resources::cleanup_session_resources(Some(session))?;
    Ok(())
}

// senpi#9299: the loop handles both repairs in one request, so a gateway that refuses the binding
// control first and a replayed thinking block second does not strand the session.
#[tokio::test]
async fn changed_system_prefix_recovers_after_binding_controls_and_thinking_rejection()
-> anyhow::Result<()> {
    let captured: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let requests = captured.clone();
    let app = axum::Router::new().route(
        "/v1/messages",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                let requests = requests.clone();
                async move {
                    let betas = headers
                        .get("anthropic-beta")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let foreign = body.to_string().contains(RECOVERY_FOREIGN);
                    let binding = body["thinking"]["block_binding"].is_object();
                    requests
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push((betas, body));
                    if binding {
                        recovery_control_refused()
                    } else if foreign {
                        recovery_mismatch()
                    } else {
                        recovery_sse()
                    }
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut model = recovery_gateway_model(false);
    model.base_url = format!("http://{address}");
    let context = recovery_poisoned_context(&model);
    let original = context.clone();
    let session = "gateway-resume-9299-prefix";
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        stream(&model, &context, Some(recovery_stream_options(session))).result(),
    )
    .await?
    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(
        output.stop_reason,
        StopReason::Stop,
        "{:?}",
        output.error_message
    );
    assert_eq!(context, original);
    let sent = captured.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(sent.len(), 3);
    let foreign: Vec<bool> = sent
        .iter()
        .map(|(_, body)| body.to_string().contains(RECOVERY_FOREIGN))
        .collect();
    assert_eq!(foreign, [true, true, false]);
    let binds: Vec<bool> = sent
        .iter()
        .map(|(betas, _)| {
            betas
                .split(',')
                .any(|beta| beta.trim() == RECOVERY_BINDING_BETA)
        })
        .collect();
    assert_eq!(binds, [true, false, false]);
    let assistant_blocks: Vec<String> = sent[2].1["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| message["role"] == "assistant")
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter_map(|block| block["type"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(assistant_blocks, ["tool_use"]);
    let raw = sent[2].1.to_string();
    assert!(raw.contains("file body"), "{raw}");
    assert!(raw.contains("Updated instructions"), "{raw}");
    captured.lock().unwrap_or_else(|p| p.into_inner()).clear();
    let next = tokio::time::timeout(
        Duration::from_secs(5),
        stream(&model, &context, Some(recovery_stream_options(session))).result(),
    )
    .await?
    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(next.stop_reason, StopReason::Stop);
    let next_sent = captured.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(next_sent.len(), 1);
    assert!(!next_sent[0].1.to_string().contains(RECOVERY_FOREIGN));
    crate::session_resources::cleanup_session_resources(Some(session))?;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn managed_effort_survives_a_rebuilt_request_that_refuses_the_binding_control()
-> anyhow::Result<()> {
    let captured: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let requests = captured.clone();
    let app = axum::Router::new().route(
        "/v1/messages",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                let requests = requests.clone();
                async move {
                    let betas = headers
                        .get("anthropic-beta")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let foreign = body.to_string().contains(RECOVERY_FOREIGN);
                    let binding = body["thinking"]["block_binding"].is_object();
                    requests
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push((betas, body));
                    if foreign {
                        recovery_mismatch()
                    } else if binding {
                        recovery_control_refused()
                    } else {
                        recovery_sse()
                    }
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut model = recovery_gateway_model(true);
    model.base_url = format!("http://{address}");
    let context = recovery_poisoned_context(&model);
    let session = "gateway-resume-9299-effort";
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        stream(&model, &context, Some(recovery_stream_options(session))).result(),
    )
    .await?
    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(
        output.stop_reason,
        StopReason::Stop,
        "{:?}",
        output.error_message
    );
    let sent = captured.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(sent.len(), 3);
    let foreign: Vec<bool> = sent
        .iter()
        .map(|(_, body)| body.to_string().contains(RECOVERY_FOREIGN))
        .collect();
    assert_eq!(foreign, [true, false, false]);
    let binds: Vec<bool> = sent
        .iter()
        .map(|(betas, _)| {
            betas
                .split(',')
                .any(|beta| beta.trim() == RECOVERY_BINDING_BETA)
        })
        .collect();
    assert_eq!(binds, [true, true, false]);
    assert_eq!(sent[2].1["thinking"]["type"], "adaptive");
    assert_eq!(sent[2].1["messages"], sent[1].1["messages"]);
    let without_binding: Vec<String> = sent[1]
        .0
        .split(',')
        .map(|beta| beta.trim().to_owned())
        .filter(|beta| beta != RECOVERY_BINDING_BETA)
        .collect();
    let third_betas: Vec<String> = sent[2]
        .0
        .split(',')
        .map(|beta| beta.trim().to_owned())
        .collect();
    assert_eq!(third_betas, without_binding);
    crate::session_resources::cleanup_session_resources(Some(session))?;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn repeated_mismatch_after_both_repairs_stops_with_start_a_new_session() -> anyhow::Result<()>
{
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let requests = captured.clone();
    let app = axum::Router::new().route(
        "/v1/messages",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let requests = requests.clone();
            async move {
                let binding = body["thinking"]["block_binding"].is_object();
                requests
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(body);
                if binding {
                    recovery_control_refused()
                } else {
                    recovery_mismatch()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut model = recovery_gateway_model(false);
    model.base_url = format!("http://{address}");
    let session = "gateway-resume-9299-repeat";
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        stream(
            &model,
            &recovery_poisoned_context(&model),
            Some(recovery_stream_options(session)),
        )
        .result(),
    )
    .await?
    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(output.stop_reason, StopReason::Error);
    assert!(
        output
            .error_message
            .as_deref()
            .unwrap_or_default()
            .contains("Start a new session")
    );
    assert_eq!(captured.lock().unwrap_or_else(|p| p.into_inner()).len(), 3);
    crate::session_resources::cleanup_session_resources(Some(session))?;
    server.abort();
    Ok(())
}
