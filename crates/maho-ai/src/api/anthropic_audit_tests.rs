use super::*;
use crate::types::{ConstrainedSampling, ConstrainedSamplingConfig, JsonSchemaStrictness};

/// A value shaped like a Claude OAuth token, assembled at run time so no credential-shaped literal sits in the source (senpi#5308).
fn oat_shaped_key() -> String {
    ["sk", "ant", "oat01", "not-a-real-token"].join("-")
}

// senpi#7391: an sk-ant-oat value given as an API key is an ordinary key, so both stream entry points go on to build
// the request instead of refusing it.
#[tokio::test]
async fn streams_send_a_claude_oauth_api_key_instead_of_refusing_it() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut model = crate::providers::all::get_builtin_models("anthropic")
        .into_iter()
        .next()
        .expect("Anthropic model");
    model.base_url = "http://127.0.0.1:0".into();
    let token = oat_shaped_key();
    let context = Context::default();
    let mut options = SimpleStreamOptions::default();
    options.stream.request.api_key = Some(token.clone());
    options.stream.request.max_retries = Some(0);
    let built = std::sync::Arc::new(AtomicBool::new(false));
    let observed = built.clone();
    options.stream.request.on_payload = Some(std::sync::Arc::new(move |_, _, _| {
        observed.store(true, Ordering::Relaxed);
        None
    }));

    let simple = stream_simple(&model, &context, Some(options.clone()));
    let full = stream(&model, &context, Some(options.stream));
    for settled in [simple, full] {
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), settled.result())
            .await
            .expect("request must settle")
            .expect("assistant message");
        let detail = message.error_message.unwrap_or_default();
        assert!(!detail.contains("not accepted as an API key"), "{detail}");
        assert!(!detail.contains(&token));
    }
    assert!(built.load(Ordering::Relaxed));
}

fn assert_plain_api_key_request(key: &str) {
    let mut model = crate::providers::all::get_builtin_models("anthropic")
        .into_iter()
        .next()
        .expect("Anthropic model");
    // The upstream fixture has no native deferred-tool metadata.
    model.compat = None;
    let tools = ["read", "ask_user_question"].map(|name| Tool {
        name: name.into(),
        description: String::new(),
        parameters: json!({"type":"object","properties":{}}),
        output_schema: None,
        freeform: None,
        constrained_sampling: None,
    });
    let context = Context {
        system_prompt: Some("System prompt.".into()),
        tools: Some(tools.into()),
        ..Default::default()
    };
    let options = StreamOptions::default();
    let client = create_client(&model, &context, &options, Some(key), None, None);
    let headers = request_headers(&client, &model, Some(key));
    let body = build_params(
        &model,
        &context,
        &options,
        "text",
        BuildReplay::default(),
        false,
    )
    .expect("API key payload");

    assert_eq!(headers["x-api-key"], key);
    assert!(!headers.contains_key("authorization"));
    assert!(!headers.contains_key("x-app"));
    assert!(
        !headers["user-agent"]
            .to_str()
            .unwrap()
            .starts_with("claude-cli/")
    );
    let betas = ["claude-code-20250219", "oauth-2025-04-20"];
    for beta in betas {
        assert!(!headers.get("anthropic-beta").is_some_and(|value| {
            value
                .to_str()
                .unwrap()
                .split(',')
                .any(|value| value == beta)
        }));
        assert!(
            !body
                .get("betas")
                .and_then(Value::as_array)
                .is_some_and(|values| { values.iter().any(|value| value.as_str() == Some(beta)) })
        );
    }
    let system = body["system"].as_array().expect("system blocks");
    assert_eq!(system.len(), 1);
    assert_eq!(system[0]["text"], "System prompt.");
    let names = body["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["read", "ask_user_question"]);
}

#[test]
fn api_key_requests_keep_their_own_prompt_identity_and_tool_names() {
    assert_plain_api_key_request("test-api-key");
}

// senpi#7391: the same request shape for an sk-ant-oat value: a plain x-api-key, none of the Claude Code identity.
#[test]
fn a_claude_oauth_token_given_as_an_api_key_goes_out_as_a_plain_x_api_key() {
    let key = oat_shaped_key();
    assert!(key.starts_with(&["sk", "ant", "oat"].join("-")));
    assert_plain_api_key_request(&key);
}

#[tokio::test]
async fn warmer_honors_already_aborted_request() -> anyhow::Result<()> {
    let mut model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing model"))?;
    model.base_url = "https://api.anthropic.com".into();
    let controller = AbortController::new();
    controller.abort(None);
    let mut options = StreamOptions::default();
    options.request.signal = Some(controller.signal());
    let result = crate::api::warm_prompt_cache::warm_prompt_cache(
        &model,
        &Context::default(),
        Some(options),
        &|_, _, _| Ok(json!({})),
    )
    .await;
    assert!(result.is_err());
    Ok(())
}

#[tokio::test]
async fn raw_event_hook_runs_before_message_normalization() -> anyhow::Result<()> {
    let app = axum::Router::new().route("/v1/messages", axum::routing::post(|| async {
        ([("content-type", "text/event-stream")],
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"observed\",\"usage\":{}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n")
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut model = crate::models_generated::MODELS
        .get("anthropic")
        .and_then(|models| models.values().next())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing model"))?;
    model.base_url = format!("http://{address}");
    let observed = std::sync::Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let mut options = StreamOptions::default();
    options.request.api_key = Some("key".into());
    options.async_on_provider_stream_event = Some(std::sync::Arc::new(move |event, _| {
        captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(event);
        Box::pin(async { Err("observer stopped".into()) })
    }));
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream(&model, &Context::default(), Some(options)).collect(),
    )
    .await;
    server.abort();
    let events = result??;
    assert_eq!(
        observed.lock().unwrap_or_else(|error| error.into_inner())[0]["type"],
        "message_start"
    );
    let error = events
        .iter()
        .find_map(|event| match event {
            AssistantMessageEvent::Error { error, .. } => Some(error),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("missing observer error"))?;
    assert!(error.response_id.is_none());
    Ok(())
}

#[test]
fn strict_policy_checks_nested_schema_nodes() {
    let tool = Tool {
        name: "lookup".into(),
        description: String::new(),
        parameters: json!({"type":"object","properties":{"nested":{"type":"array",
            "items":{"anyOf":[{"type":"integer","minimum":0},{"type":"null"}]}}}}),
        constrained_sampling: Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: JsonSchemaStrictness::Prefer,
            },
        )),
        output_schema: None,
        freeform: None,
    };
    let converted = convert_tools(std::slice::from_ref(&tool), false, true, None, false, false)
        .expect("prefer falls back");
    assert!(converted[0].get("strict").is_none());
    let required = Tool {
        constrained_sampling: Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: JsonSchemaStrictness::Require,
            },
        )),
        ..tool
    };
    assert!(convert_tools(&[required], false, true, None, false, false).is_err());
}

#[test]
fn strict_policy_accepts_supported_array_and_format_constraints() {
    let tool = Tool {
        name: "lookup".into(),
        description: String::new(),
        parameters: json!({"type":"object","properties":{"dates":{"type":"array",
            "minItems":1,"items":{"type":"string","format":"date-time"}}}}),
        constrained_sampling: Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: JsonSchemaStrictness::Require,
            },
        )),
        output_schema: None,
        freeform: None,
    };
    let converted = convert_tools(&[tool], false, true, None, false, false).expect("strict");
    assert_eq!(converted[0]["strict"], true);
    assert_eq!(converted[0]["input_schema"]["additionalProperties"], false);
}

#[test]
fn glm_server_result_replay_requires_a_paired_use() {
    let result = json!({"type":"tool_result","tool_use_id":"server1","content":[]});
    let mut pairing = ProviderNativeToolPairing::default();
    assert!(is_replayable_anthropic_provider_native_block(&result));
    assert!(is_anthropic_web_search_replay_block(&result));
    assert!(is_unpaired_provider_native_tool_block(&result, &pairing));
    pairing.valid_result_ids.insert("server1".into());
    assert!(!is_unpaired_provider_native_tool_block(&result, &pairing));
}

/// The cache TTL of every block a request marks.
fn cache_ttls(body: &Value) -> Vec<Option<String>> {
    fn collect(value: &Value, ttls: &mut Vec<Option<String>>) {
        match value {
            Value::Object(object) => {
                if let Some(control) = object.get("cache_control") {
                    ttls.push(control["ttl"].as_str().map(str::to_owned));
                }
                object.values().for_each(|value| collect(value, ttls));
            }
            Value::Array(values) => values.iter().for_each(|value| collect(value, ttls)),
            _ => {}
        }
    }
    let mut ttls = Vec::new();
    collect(body, &mut ttls);
    ttls
}

fn long_turn_context() -> Context {
    Context {
        system_prompt: Some("You are concise.".into()),
        messages: serde_json::from_value(json!([
            {"role": "user", "content": "Hello", "timestamp": 1}
        ]))
        .expect("messages"),
        ..Default::default()
    }
}

/// A budget-thinking model, an adaptive one and one with managed effort, each with a 32k output ceiling.
fn long_turn_model(compat: Value) -> Model {
    serde_json::from_value(json!({
        "id": "claude-test", "name": "claude-test", "api": "anthropic-messages", "provider": "anthropic",
        "baseUrl": "https://api.anthropic.com", "reasoning": true, "input": ["text"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 200_000, "maxTokens": 32_000, "compat": compat,
    }))
    .expect("model")
}

/// senpi#3280: with no retention configured, a turn that can outlive the 5-minute cache asks for the 1-hour one.
#[test]
fn a_long_turn_selects_the_one_hour_cache_when_no_retention_is_configured() {
    let budget = long_turn_model(json!({}));
    let managed = long_turn_model(json!({"supportsMidConvoEffort": true}));
    let env = |value: &str| {
        Some(crate::types::ProviderEnv::from([(
            "PI_CACHE_RETENTION".into(),
            value.into(),
        )]))
    };
    let options = |max_tokens: Option<u64>, extra: Value| StreamOptions {
        max_tokens,
        extra: extra.as_object().expect("extra").clone(),
        ..Default::default()
    };
    let mut configured_short = options(None, json!({"effort": "high"}));
    configured_short.cache_retention = Some(CacheRetention::Short);
    let mut env_short = options(None, json!({"effort": "high"}));
    env_short.request.env = env("short");
    let mut env_long = options(None, json!({}));
    env_long.request.env = env("long");
    for (name, model, options, long) in [
        ("plain", &budget, options(None, json!({})), false),
        (
            "short output",
            &budget,
            options(Some(4_096), json!({})),
            false,
        ),
        (
            "long output",
            &budget,
            options(Some(16_384), json!({})),
            true,
        ),
        (
            "medium effort",
            &budget,
            options(None, json!({"effort": "medium"})),
            false,
        ),
        (
            "high effort",
            &budget,
            options(None, json!({"effort": "high"})),
            true,
        ),
        (
            "max effort",
            &budget,
            options(None, json!({"effort": "max"})),
            true,
        ),
        (
            "high effort without thinking",
            &budget,
            options(None, json!({"thinkingEnabled": false, "effort": "high"})),
            false,
        ),
        (
            "low budget",
            &budget,
            options(
                None,
                json!({"thinkingEnabled": true, "thinkingBudgetTokens": 2_048}),
            ),
            false,
        ),
        (
            "high budget",
            &budget,
            options(
                None,
                json!({"thinkingEnabled": true, "thinkingBudgetTokens": 16_384}),
            ),
            true,
        ),
        (
            "managed effort defaults to high",
            &managed,
            options(None, json!({})),
            true,
        ),
        (
            "managed low effort",
            &managed,
            options(None, json!({"effort": "low"})),
            false,
        ),
        (
            "managed without thinking",
            &managed,
            options(None, json!({"thinkingEnabled": false})),
            false,
        ),
        ("configured short", &budget, configured_short, false),
        ("environment short", &budget, env_short, false),
        ("environment long", &budget, env_long, true),
    ] {
        let body = build_params(
            model,
            &long_turn_context(),
            &options,
            "text",
            BuildReplay::default(),
            false,
        )
        .expect("payload");
        let ttls = cache_ttls(&Value::Object(body));
        assert!(!ttls.is_empty(), "{name}: nothing is cached");
        let expected = long.then(|| "1h".to_owned());
        assert!(ttls.iter().all(|ttl| *ttl == expected), "{name}: {ttls:?}");
    }
}

/// `stream_simple` fills in the model's output ceiling, which must not pass for a long output the caller asked for.
#[tokio::test]
async fn a_simple_stream_selects_the_cache_by_what_its_caller_asked_for() {
    let model = Model {
        base_url: "http://127.0.0.1:0".into(),
        ..long_turn_model(json!({"supportsLongCacheRetention": true}))
    };
    for (max_tokens, reasoning, long) in [
        (None, None, false),
        (None, Some(crate::types::ThinkingLevel::Low), false),
        (None, Some(crate::types::ThinkingLevel::High), true),
        (Some(4_096), None, false),
        (Some(32_000), None, true),
    ] {
        let bodies = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = bodies.clone();
        let mut options = SimpleStreamOptions {
            reasoning,
            ..Default::default()
        };
        options.stream.max_tokens = max_tokens;
        options.stream.request.api_key = Some("test-key".into());
        options.stream.request.max_retries = Some(0);
        options.stream.request.on_payload = Some(std::sync::Arc::new(move |payload, _, _| {
            seen.lock().expect("bodies").push(payload.clone());
            None
        }));
        let stream = stream_simple(&model, &long_turn_context(), Some(options));
        tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("request must settle")
            .expect("assistant message");
        let body = bodies.lock().expect("bodies").remove(0);
        let ttls = cache_ttls(&body);
        let expected = long.then(|| "1h".to_owned());
        assert!(!ttls.is_empty(), "{max_tokens:?} {reasoning:?}");
        assert!(
            ttls.iter().all(|ttl| *ttl == expected),
            "{max_tokens:?} {reasoning:?}: {ttls:?}"
        );
    }
}
