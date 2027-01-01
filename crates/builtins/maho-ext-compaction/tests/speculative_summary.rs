use maho_ai::types::Model;
use maho_ext_compaction::speculative_summary::*;
use serde_json::{Value, json};

#[test]
fn summary_joins_only_text_blocks() {
    let message = json!({"role":"assistant","content":[{"type":"thinking","thinking":"private"},{"type":"text","text":" first "},{"type":"text","text":"second "}],"stopReason":"stop"});
    assert_eq!(get_summary_text(&message), "first \nsecond");
    assert!(is_assistant_message(&message));
    assert!(!is_assistant_message(&json!({"role":"assistant"})));
}
#[test]
fn failure_metadata_preserves_refusal_and_truncation_boundaries() {
    use maho_ext_compaction::deterministic_fallback::SummaryFailure;
    let model: Model = serde_json::from_value(json!({"id":"m","name":"m","provider":"faux","api":"faux","baseUrl":"","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":1000})).unwrap();
    let mut response =
        maho_ai::utils::lazy::setup_error_message(&model, "upstream_stream_truncated");
    assert!(matches!(
        maho_ext_compaction::speculative::summary_request_failure(&response),
        SummaryFailure::Request {
            transient: true,
            truncated: true,
            refused: false
        }
    ));
    response.error_message = Some("not_upstream_stream_truncated_suffix".into());
    assert!(matches!(
        maho_ext_compaction::speculative::summary_request_failure(&response),
        SummaryFailure::Request {
            truncated: false,
            ..
        }
    ));
    response.error_message = Some("upstream_stream_truncated 503".into());
    response.stop_details = Some(maho_ai::types::AssistantStopDetails::Sensitive);
    assert!(matches!(
        maho_ext_compaction::speculative::summary_request_failure(&response),
        SummaryFailure::Request {
            transient: false,
            truncated: false,
            refused: true
        }
    ));
}

#[test]
fn summary_reserve_and_disabled_reasoning_are_bounded() {
    let model: Model = serde_json::from_value(json!({"id":"m","name":"m","provider":"custom","api":"openai-responses","baseUrl":"https://example.com","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":8000})).unwrap();
    assert_eq!(summary_max_tokens(&model, 10000), 5000);
    assert!(!has_summarization_reasoning_override(&model));
}

#[test]
fn responses_summary_uses_the_mapped_off_setting() {
    let model: Model = serde_json::from_value(json!({"id":"m","name":"m","provider":"custom","api":"openai-responses","baseUrl":"https://example.com","reasoning":true,"thinkingLevelMap":{"low":null,"medium":"mid"},"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":8000})).unwrap();
    assert_eq!(
        summarization_reasoning_options(&model),
        json!({"reasoningSummary":null})
    );
}

#[test]
fn summary_thinking_options_bound_the_budget() {
    let completions: Model = serde_json::from_value(json!({"id":"m","name":"m","provider":"custom","api":"openai-completions","baseUrl":"https://example.com","reasoning":true,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":8000})).unwrap();
    let options = summary_thinking_options(&completions, 3000);
    assert_eq!(options["thinkingBudgets"]["low"], json!(1500));
    assert_eq!(options["thinkingBudgets"]["minimal"], json!(1024));

    let google_model = |id: &str| -> Model {
        serde_json::from_value(json!({"id":id,"name":"pro","provider":"google","api":"google-generative-ai","baseUrl":"https://example.com","reasoning":true,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":8000})).unwrap()
    };
    assert_eq!(
        summary_thinking_options(&google_model("gemini-2.5-pro"), 3000)["thinking"],
        json!({"enabled":true,"budgetTokens":1500})
    );

    let options = summary_thinking_options(&google_model("gemini-4-neon"), 3000);
    assert_eq!(options["thinking"]["level"], "LOW");
    assert!(options["thinking"].get("budgetTokens").is_none());

    let plain: Model = serde_json::from_value(json!({"id":"m","name":"m","provider":"custom","api":"openai-completions","baseUrl":"https://example.com","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":8000})).unwrap();
    assert_eq!(summary_thinking_options(&plain, 3000), json!({}));
    // The wire assertions (thinking_token_budget, thinking:{type:"disabled"}, string-thinking)
    // belong to the maho-ai adapter tests; this crate only shapes the options.
}

#[test]
fn reasoning_options_prefer_minimal_and_off() {
    let base = |api: &str, provider: &str, map: Value| -> Model {
        serde_json::from_value(json!({"id":"m","name":"m","provider":provider,"api":api,"baseUrl":"https://example.com","reasoning":true,"thinkingLevelMap":map,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":8000})).unwrap()
    };
    let completions = base(
        "openai-completions",
        "custom",
        json!({"minimal":"minimal","low":"low"}),
    );
    assert_eq!(
        summarization_reasoning_options(&completions),
        json!({"reasoningEffort":"minimal"})
    );
    let responses = base(
        "openai-responses",
        "custom",
        json!({"minimal":"minimal","low":"low"}),
    );
    assert_eq!(
        summarization_reasoning_options(&responses),
        json!({"reasoningSummary":null})
    );
    assert!(!has_summarization_reasoning_override(&responses));
    let no_off = base(
        "openai-responses",
        "custom",
        json!({"off":null,"minimal":null}),
    );
    assert_eq!(
        summarization_reasoning_options(&no_off),
        json!({"reasoningEffort":"low","reasoningSummary":null})
    );
    let copilot = base("openai-responses", "github-copilot", json!({}));
    assert_eq!(
        summarization_reasoning_options(&copilot)["reasoningEffort"],
        "low"
    );
}

#[tokio::test(start_paused = true)]
async fn stream_ending_without_terminal_result_still_has_watchdog() {
    let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
    stream.end(None);
    let controller = maho_ai::utils::abort::AbortController::new();
    let result = consume_summary_stream(
        &stream,
        &controller,
        None,
        std::time::Duration::from_secs(1),
        std::time::Duration::from_secs(5),
        &|_| {},
    )
    .await;
    assert!(matches!(result, Err(SummaryStreamError::IdleTimeout)));
    assert!(controller.signal().aborted());
}

#[tokio::test(start_paused = true)]
async fn caller_abort_stands_down_without_timeout_failure() {
    let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
    let controller = maho_ai::utils::abort::AbortController::new();
    let caller = maho_ai::utils::abort::AbortController::new();
    caller.abort(None);
    let result = consume_summary_stream(
        &stream,
        &controller,
        Some(&caller.signal()),
        std::time::Duration::from_secs(1),
        std::time::Duration::from_secs(5),
        &|_| {},
    )
    .await;
    assert!(result.unwrap().is_none());
    assert!(controller.signal().aborted());
}

#[tokio::test(start_paused = true)]
async fn wall_clock_budget_can_expire_before_idle_budget() {
    let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
    let controller = maho_ai::utils::abort::AbortController::new();
    let result = consume_summary_stream(
        &stream,
        &controller,
        None,
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(1),
        &|_| {},
    )
    .await;
    assert!(matches!(result, Err(SummaryStreamError::DurationBudget)));
}

#[tokio::test]
async fn summary_dispatch_uses_native_messages_and_supplied_runtime_runner() {
    use maho_core::compaction::{
        compaction::prepare_compaction, settings::default_compaction_settings,
    };
    let model: Model = serde_json::from_value(json!({"id":"m","name":"m","provider":"extension-provider","api":"extension-api","baseUrl":"https://example.com","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":8000})).unwrap();
    let entries = [
        json!({"type":"message","id":"old","parentId":null,"timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"old ".repeat(500),"timestamp":0}}),
        json!({"type":"message","id":"keep","parentId":"old","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"continue task","timestamp":0}}),
    ];
    let mut settings = default_compaction_settings();
    settings.keep_recent_tokens = 1;
    let preparation = prepare_compaction(&entries, &settings, true, false).unwrap();
    let snapshot = maho_ext_compaction::speculative::SpeculativeCompactionSnapshot {
        generation: 1,
        expected_revision: 1,
        model,
        context_window: 10000,
        preparation,
        branch_entries: entries.to_vec(),
        prompt_variant: maho_ext_compaction::prompts::PromptVariant::Default,
        custom_instructions: None,
        system_prompt: Some("agent prompt".into()),
        tools: Vec::new(),
        origin: None,
        without_images: false,
        image_settings: maho_ext_api::ImageSettings {
            auto_resize: true,
            block_images: false,
            max_historical_images: None,
        },
    };
    let runner: SummaryStreamRunner = std::sync::Arc::new(|model, context, options| {
        assert_eq!(model.provider, "extension-provider");
        assert_eq!(context.system_prompt.as_deref(), Some("agent prompt"));
        assert_eq!(context.messages.len(), 2);
        assert_eq!(options.max_tokens, Some(5000));
        assert!(!options.extra.contains_key("toolChoice"));
        assert_eq!(options.request.cwd.as_deref(), Some("/work/session"));
        // senpi#3406: the session id reaches the stream options (x-opencode-session source).
        assert_eq!(options.session_id.as_deref(), Some("session-3406"));
        let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        let mut response = maho_ai::utils::lazy::setup_error_message(model, "");
        response.stop_reason = maho_ai::types::StopReason::Stop;
        response.error_message = None;
        response.content = vec![maho_ai::types::ContentBlock::Text(
            maho_ai::types::TextContent {
                text: "summary".into(),
                text_signature: None,
                audience: None,
            },
        )];
        stream.push(maho_ai::types::AssistantMessageEvent::Done {
            reason: maho_ai::types::DoneReason::Stop,
            message: response,
        });
        stream
    });
    let messages = [json!({"role":"user","content":"task","timestamp":0})];
    let prompt = maho_ext_compaction::prompts::CompactionPrompt {
        system: "summary prompt",
        user: "summarize".into(),
    };
    let result = generate_summary_message(
        SummaryRequestOptions {
            snapshot: &snapshot,
            messages: &messages,
            prompt: &prompt,
            api_key: Some("faux".into()),
            headers: None,
            extra_body: None,
            signal: None,
            max_duration: std::time::Duration::from_secs(5),
            omit_reasoning_options: false,
            stream_runner: Some(&runner),
            cwd: Some("/work/session".into()),
            session_id: Some("session-3406".into()),
            without_images: false,
            on_images_sent: None,
        },
        &|_| {},
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.stop_reason, maho_ai::types::StopReason::Stop);
}

#[tokio::test]
async fn summary_request_drops_conversation_bound_thinking_blocks() {
    use maho_core::compaction::{
        compaction::prepare_compaction, settings::default_compaction_settings,
    };
    let model: Model = serde_json::from_value(json!({"id":"m","name":"m","provider":"extension-provider","api":"extension-api","baseUrl":"https://example.com","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":8000})).unwrap();
    let entries = [
        json!({"type":"message","id":"old","parentId":null,"timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"old ".repeat(500),"timestamp":0}}),
        json!({"type":"message","id":"keep","parentId":"old","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"continue task","timestamp":0}}),
    ];
    let mut settings = default_compaction_settings();
    settings.keep_recent_tokens = 1;
    let preparation = prepare_compaction(&entries, &settings, true, false).unwrap();
    let snapshot = maho_ext_compaction::speculative::SpeculativeCompactionSnapshot {
        generation: 1,
        expected_revision: 1,
        model: model.clone(),
        context_window: 10000,
        preparation,
        branch_entries: entries.to_vec(),
        prompt_variant: maho_ext_compaction::prompts::PromptVariant::Default,
        custom_instructions: None,
        system_prompt: Some("agent prompt".into()),
        tools: Vec::new(),
        origin: None,
        without_images: false,
        image_settings: maho_ext_api::ImageSettings {
            auto_resize: true,
            block_images: false,
            max_historical_images: None,
        },
    };
    let mut assistant = maho_ai::utils::lazy::setup_error_message(&model, "");
    assistant.stop_reason = maho_ai::types::StopReason::Stop;
    assistant.error_message = None;
    assistant.content = serde_json::from_value(json!([
        {"type":"thinking","thinking":"plan","thinkingSignature":"sig-bound-to-main-conversation"},
        {"type":"thinking","thinking":"","thinkingSignature":"opaque","redacted":true},
        {"type":"text","text":"answer"}
    ]))
    .unwrap();
    let messages = [
        json!({"role":"user","content":"task","timestamp":0}),
        serde_json::to_value(&assistant).unwrap(),
    ];
    let runner: SummaryStreamRunner = std::sync::Arc::new(|model, context, _| {
        let blocks: Vec<_> = context
            .messages
            .iter()
            .filter_map(|message| match message {
                maho_ai::types::Message::Assistant(assistant) => Some(&assistant.content),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(blocks.len(), 1, "only the text block survives: {blocks:?}");
        assert!(matches!(blocks[0], maho_ai::types::ContentBlock::Text(_)));
        let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        let mut response = maho_ai::utils::lazy::setup_error_message(model, "");
        response.stop_reason = maho_ai::types::StopReason::Stop;
        response.error_message = None;
        response.content =
            serde_json::from_value(json!([{"type":"text","text":"summary"}])).unwrap();
        stream.push(maho_ai::types::AssistantMessageEvent::Done {
            reason: maho_ai::types::DoneReason::Stop,
            message: response,
        });
        stream
    });
    let prompt = maho_ext_compaction::prompts::CompactionPrompt {
        system: "summary prompt",
        user: "summarize".into(),
    };
    let result = generate_summary_message(
        SummaryRequestOptions {
            snapshot: &snapshot,
            messages: &messages,
            prompt: &prompt,
            api_key: Some("faux".into()),
            headers: None,
            extra_body: None,
            signal: None,
            max_duration: std::time::Duration::from_secs(5),
            omit_reasoning_options: false,
            stream_runner: Some(&runner),
            cwd: None,
            session_id: None,
            without_images: false,
            on_images_sent: None,
        },
        &|_| {},
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.stop_reason, maho_ai::types::StopReason::Stop);
}

#[tokio::test]
async fn generated_compaction_extracts_task_intent_and_structural_metadata() {
    use maho_core::compaction::{
        compaction::prepare_compaction, settings::default_compaction_settings,
    };
    let model: Model = serde_json::from_value(json!({"id":"m","name":"m","provider":"faux","api":"faux","baseUrl":"https://example.com","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":8000})).unwrap();
    let entries = [
        json!({"type":"message","id":"old","parentId":null,"timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"old ".repeat(500),"timestamp":0}}),
        json!({"type":"message","id":"keep","parentId":"old","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"continue task","timestamp":0}}),
    ];
    let mut settings = default_compaction_settings();
    settings.keep_recent_tokens = 1;
    let preparation = prepare_compaction(&entries, &settings, true, false).unwrap();
    let snapshot = maho_ext_compaction::speculative::SpeculativeCompactionSnapshot {
        generation: 1,
        expected_revision: 1,
        model,
        context_window: 10000,
        preparation,
        branch_entries: entries.to_vec(),
        prompt_variant: maho_ext_compaction::prompts::PromptVariant::Default,
        custom_instructions: None,
        system_prompt: None,
        tools: Vec::new(),
        origin: None,
        without_images: false,
        image_settings: maho_ext_api::ImageSettings {
            auto_resize: true,
            block_images: false,
            max_historical_images: None,
        },
    };
    let runner: SummaryStreamRunner = std::sync::Arc::new(|model, _, _| {
        let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        let mut response = maho_ai::utils::lazy::setup_error_message(model, "");
        response.stop_reason = maho_ai::types::StopReason::Stop;
        response.content = serde_json::from_value(json!([{"type":"text","text":"<task-intent>original task</task-intent><summary>continued work</summary>"}])).unwrap();
        stream.push(maho_ai::types::AssistantMessageEvent::Done {
            reason: maho_ai::types::DoneReason::Stop,
            message: response,
        });
        stream
    });
    let missing = maho_ext_compaction::speculative::run_extension_compaction(
        &snapshot,
        None,
        false,
        false,
        None,
        None,
        Some(&runner),
        &|_| {},
    )
    .await;
    assert!(matches!(
        missing,
        Err(maho_ext_compaction::speculative::SummaryGenerationError::Auth(_))
    ));
    let ambient = maho_ext_compaction::speculative::run_extension_compaction(
        &snapshot,
        None,
        true,
        false,
        None,
        None,
        Some(&runner),
        &|_| {},
    )
    .await
    .expect("ambient request")
    .expect("ambient summary");
    assert_eq!(ambient.summary, "continued work");
    let result = maho_ext_compaction::speculative::run_extension_compaction(
        &snapshot,
        Some("faux".into()),
        false,
        false,
        None,
        None,
        Some(&runner),
        &|_| {},
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.summary, "continued work");
    let details = result.details.unwrap();
    assert_eq!(details["taskIntent"], "original task");
    assert_eq!(details["schema"], "senpi.compaction.summary.v1");
    assert!(details["structuralYield"]["savedTokens"].as_f64().unwrap() > 0.);
    // senpi#3840: request-time auth alone (a stored Bedrock profile) also authenticates summarization.
    let request_time = maho_ext_compaction::speculative::run_extension_compaction(
        &snapshot,
        None,
        false,
        true,
        None,
        None,
        Some(&runner),
        &|_| {},
    )
    .await
    .expect("request-time request")
    .expect("request-time summary");
    assert_eq!(request_time.summary, "continued work");
}

#[tokio::test(start_paused = true)]
async fn blocking_generation_retries_transient_failure_but_warm_generation_does_not() {
    use maho_core::compaction::{
        compaction::prepare_compaction, settings::default_compaction_settings,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let model: Model = serde_json::from_value(json!({"id":"m","name":"m","provider":"faux","api":"faux","baseUrl":"","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":1000})).unwrap();
    let entries = [
        json!({"type":"message","id":"old","parentId":null,"timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"old ".repeat(500),"timestamp":0}}),
        json!({"type":"message","id":"keep","parentId":"old","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"next","timestamp":0}}),
    ];
    let mut settings = default_compaction_settings();
    settings.keep_recent_tokens = 1;
    let preparation = prepare_compaction(&entries, &settings, true, false).unwrap();
    let mut snapshot = maho_ext_compaction::speculative::SpeculativeCompactionSnapshot {
        generation: 1,
        expected_revision: 1,
        model,
        context_window: 10000,
        preparation,
        branch_entries: entries.to_vec(),
        prompt_variant: maho_ext_compaction::prompts::PromptVariant::Default,
        custom_instructions: None,
        system_prompt: None,
        tools: Vec::new(),
        origin: Some("blocking".into()),
        without_images: false,
        image_settings: maho_ext_api::ImageSettings {
            auto_resize: true,
            block_images: false,
            max_historical_images: None,
        },
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let runner: SummaryStreamRunner = Arc::new(move |model, _, _| {
        let attempt = observed.fetch_add(1, Ordering::SeqCst);
        let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        let mut response =
            maho_ai::utils::lazy::setup_error_message(model, "503 service unavailable");
        if attempt == 0 {
            stream.push(maho_ai::types::AssistantMessageEvent::Error {
                reason: maho_ai::types::ErrorReason::Error,
                error: response,
            });
        } else {
            response.stop_reason = maho_ai::types::StopReason::Stop;
            response.error_message = None;
            response.content = vec![maho_ai::types::ContentBlock::text("summary")];
            stream.push(maho_ai::types::AssistantMessageEvent::Done {
                reason: maho_ai::types::DoneReason::Stop,
                message: response,
            });
        }
        stream
    });
    let result = maho_ext_compaction::speculative::run_extension_compaction(
        &snapshot,
        Some("faux".into()),
        false,
        false,
        None,
        None,
        Some(&runner),
        &|_| {},
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(result.details.unwrap()["origin"], "blocking");
    calls.store(0, Ordering::SeqCst);
    snapshot.origin = Some("speculative".into());
    assert!(
        maho_ext_compaction::speculative::run_extension_compaction(
            &snapshot,
            Some("faux".into()),
            false,
            false,
            None,
            None,
            Some(&runner),
            &|_| {}
        )
        .await
        .is_err()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn overflow_budget_stops_paid_requests_before_total_duration_expires() {
    use maho_core::compaction::{
        compaction::prepare_compaction, settings::default_compaction_settings,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let model:Model=serde_json::from_value(json!({"id":"m","name":"m","provider":"faux","api":"faux","baseUrl":"","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":100000,"maxTokens":1000})).expect("model");
    let entries = [
        json!({"type":"message","id":"old","parentId":null,"timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"old ".repeat(30000),"timestamp":0}}),
        json!({"type":"message","id":"keep","parentId":"old","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"next","timestamp":0}}),
    ];
    let mut settings = default_compaction_settings();
    settings.keep_recent_tokens = 1;
    settings.summarization_max_duration_ms = Some(500000.);
    let snapshot = maho_ext_compaction::speculative::SpeculativeCompactionSnapshot {
        generation: 1,
        expected_revision: 1,
        model,
        context_window: 100000,
        preparation: prepare_compaction(&entries, &settings, true, false).expect("preparation"),
        branch_entries: entries.to_vec(),
        prompt_variant: maho_ext_compaction::prompts::PromptVariant::Default,
        custom_instructions: None,
        system_prompt: None,
        tools: Vec::new(),
        origin: Some("core-route".into()),
        without_images: false,
        image_settings: maho_ext_api::ImageSettings {
            auto_resize: true,
            block_images: false,
            max_historical_images: None,
        },
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let runner: SummaryStreamRunner = Arc::new(move |model, _, _| {
        observed.fetch_add(1, Ordering::SeqCst);
        let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        let output = stream.clone();
        let model = model.clone();
        tokio::spawn(async move {
            tokio::time::advance(std::time::Duration::from_millis(240001)).await;
            output.push(maho_ai::types::AssistantMessageEvent::Error {
                reason: maho_ai::types::ErrorReason::Error,
                error: maho_ai::utils::lazy::setup_error_message(
                    &model,
                    "maximum context length exceeded",
                ),
            });
        });
        stream
    });
    let result = maho_ext_compaction::speculative::run_extension_compaction(
        &snapshot,
        Some("faux".into()),
        false,
        false,
        None,
        None,
        Some(&runner),
        &|_| {},
    )
    .await;
    assert!(matches!(
        result,
        Err(maho_ext_compaction::speculative::SummaryGenerationError::Overflow(_))
    ));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "expired overflow budget must not pay another request"
    );
}

#[tokio::test(start_paused = true)]
async fn overflow_attempt_cap_stops_paid_requests_with_time_remaining() {
    use maho_core::compaction::{
        compaction::prepare_compaction, settings::default_compaction_settings,
    };
    use std::sync::{Arc, Mutex};
    let model:Model=serde_json::from_value(json!({"id":"m","name":"m","provider":"faux","api":"faux","baseUrl":"","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":100000,"maxTokens":1000})).expect("model");
    let mut entries = Vec::new();
    for index in 0..10 {
        entries.push(json!({"type":"message","id":format!("entry-{index}"),"parentId":if index==0 {None} else {Some(format!("entry-{}",index-1))},"timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"old ".repeat(2000),"timestamp":0}}));
    }
    let mut settings = default_compaction_settings();
    settings.keep_recent_tokens = 1;
    let snapshot = maho_ext_compaction::speculative::SpeculativeCompactionSnapshot {
        generation: 1,
        expected_revision: 1,
        model,
        context_window: 100000,
        preparation: prepare_compaction(&entries, &settings, true, false).expect("preparation"),
        branch_entries: entries,
        prompt_variant: maho_ext_compaction::prompts::PromptVariant::Default,
        custom_instructions: None,
        system_prompt: None,
        tools: Vec::new(),
        origin: Some("core-route".into()),
        without_images: false,
        image_settings: maho_ext_api::ImageSettings {
            auto_resize: true,
            block_images: false,
            max_historical_images: None,
        },
    };
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&inputs);
    let runner: SummaryStreamRunner = Arc::new(move |model, context, _| {
        observed.lock().expect("captured requests").push(
            context
                .messages
                .iter()
                .map(|message| {
                    maho_core::compaction::compaction::estimate_tokens(
                        &serde_json::to_value(message).expect("wire message"),
                    )
                })
                .sum::<u64>(),
        );
        let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        stream.push(maho_ai::types::AssistantMessageEvent::Error {
            reason: maho_ai::types::ErrorReason::Error,
            error: maho_ai::utils::lazy::setup_error_message(
                model,
                "maximum context length exceeded",
            ),
        });
        stream
    });
    let result = maho_ext_compaction::speculative::run_extension_compaction(
        &snapshot,
        Some("faux".into()),
        false,
        false,
        None,
        None,
        Some(&runner),
        &|_| {},
    )
    .await;
    let Err(maho_ext_compaction::speculative::SummaryGenerationError::Overflow(error)) = result
    else {
        panic!("expected overflow exhaustion")
    };
    assert_eq!(error.attempts, 3);
    assert!(error.elapsed_ms < 240000.);
    let inputs = inputs.lock().expect("captured requests");
    assert_eq!(
        inputs.len(),
        3,
        "pinned attempts < 3 permits two retries, no fourth paid request"
    );
    assert!(
        inputs.windows(2).all(|pair| pair[1] < pair[0]),
        "each actual summary retry shrinks input: {inputs:?}"
    );
}

struct CapturedSummaryCall {
    tool_names: Option<Vec<String>>,
    extra: serde_json::Map<String, serde_json::Value>,
    messages: Vec<maho_ai::types::Message>,
}

fn summary_text_stream(model: &Model, text: &str) -> maho_ai::types::AssistantMessageEventStream {
    let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
    let mut response = maho_ai::utils::lazy::setup_error_message(model, "");
    response.stop_reason = maho_ai::types::StopReason::Stop;
    response.error_message = None;
    response.content = vec![maho_ai::types::ContentBlock::text(text)];
    stream.push(maho_ai::types::AssistantMessageEvent::Done {
        reason: maho_ai::types::DoneReason::Stop,
        message: response,
    });
    stream
}

fn summary_empty_stop_stream(model: &Model) -> maho_ai::types::AssistantMessageEventStream {
    let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
    let mut response = maho_ai::utils::lazy::setup_error_message(model, "");
    response.stop_reason = maho_ai::types::StopReason::Stop;
    response.error_message = None;
    stream.push(maho_ai::types::AssistantMessageEvent::Done {
        reason: maho_ai::types::DoneReason::Stop,
        message: response,
    });
    stream
}

fn summary_tool_call_stream(model: &Model) -> maho_ai::types::AssistantMessageEventStream {
    let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
    let mut response = maho_ai::utils::lazy::setup_error_message(model, "");
    response.stop_reason = maho_ai::types::StopReason::ToolUse;
    response.error_message = None;
    response.content = vec![maho_ai::types::ContentBlock::ToolCall(
        maho_ai::types::ToolCall {
            id: "call_read".into(),
            name: "read".into(),
            arguments: serde_json::Map::new(),
            incomplete: None,
            error_message: None,
            thought_signature: None,
            namespace: None,
            open_ai_completions_google_thought_signature: None,
        },
    )];
    stream.push(maho_ai::types::AssistantMessageEvent::Done {
        reason: maho_ai::types::DoneReason::ToolUse,
        message: response,
    });
    stream
}

fn summary_snapshot(
    model: Model,
    tools: Vec<maho_ai::types::Tool>,
    context_window: u64,
    extra_messages: Vec<serde_json::Value>,
) -> maho_ext_compaction::speculative::SpeculativeCompactionSnapshot {
    use maho_core::compaction::{
        compaction::prepare_compaction, settings::default_compaction_settings,
    };
    let entries = [
        json!({"type":"message","id":"old","parentId":null,"timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"old ".repeat(500),"timestamp":0}}),
        json!({"type":"message","id":"keep","parentId":"old","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"continue task","timestamp":0}}),
    ];
    let mut settings = default_compaction_settings();
    settings.keep_recent_tokens = 1;
    let mut preparation =
        prepare_compaction(&entries, &settings, true, false).expect("preparation");
    preparation.messages_to_summarize.extend(extra_messages);
    maho_ext_compaction::speculative::SpeculativeCompactionSnapshot {
        generation: 1,
        expected_revision: 1,
        model,
        context_window,
        preparation,
        branch_entries: entries.to_vec(),
        prompt_variant: maho_ext_compaction::prompts::PromptVariant::Default,
        custom_instructions: None,
        system_prompt: None,
        tools,
        origin: None,
        without_images: false,
        image_settings: maho_ext_api::ImageSettings {
            auto_resize: true,
            block_images: false,
            max_historical_images: None,
        },
    }
}

fn append_only_model() -> Model {
    serde_json::from_value(json!({"id":"m","name":"m","provider":"faux","api":"faux","baseUrl":"","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":200000,"maxTokens":8192})).expect("model")
}

/// Summarizes over a sealed chunk that holds the open todo `t1.1`, against one scripted answer per request.
/// Returns the outcome and the instruction each request ended with.
async fn run_append_only(
    answers: &[(&'static str, maho_ai::types::StopReason)],
) -> (
    Result<
        Option<maho_ext_api::CompactionResult>,
        maho_ext_compaction::speculative::SummaryGenerationError,
    >,
    Vec<String>,
) {
    use maho_ai::types::{AssistantMessageEvent, DoneReason, ErrorReason, StopReason};
    use maho_core::compaction::{
        chunks::{Slots, WorkInput, create_chunk_log},
        settings::CompactionStrategy,
    };
    use std::sync::{Arc, Mutex};
    let mut snapshot = summary_snapshot(append_only_model(), Vec::new(), 200_000, Vec::new());
    snapshot.prompt_variant = maho_ext_compaction::prompts::PromptVariant::AppendOnly;
    snapshot.preparation.settings.strategy = Some(CompactionStrategy::AppendOnly);
    snapshot.preparation.previous_chunk_log = Some(create_chunk_log(
        Slots {
            todo: vec![WorkInput::with_text("t1.1", "write tests")],
            ..Slots::default()
        },
        "",
        1,
    ));
    let script = Arc::new(Mutex::new(std::collections::VecDeque::from(
        answers.to_vec(),
    )));
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&prompts);
    let runner: SummaryStreamRunner = Arc::new(move |model, context, _| {
        let last = serde_json::to_value(context.messages.last()).expect("instruction");
        recorded.lock().expect("prompts").push(
            last["content"][0]["text"]
                .as_str()
                .expect("instruction text")
                .to_owned(),
        );
        let (text, stop_reason) = script
            .lock()
            .expect("script")
            .pop_front()
            .expect("scripted answer");
        let mut response = maho_ai::utils::lazy::setup_error_message(model, "provider failed");
        response.stop_reason = stop_reason;
        response.content = vec![maho_ai::types::ContentBlock::text(text)];
        let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        stream.push(match stop_reason {
            StopReason::Error => AssistantMessageEvent::Error {
                reason: ErrorReason::Error,
                error: response,
            },
            StopReason::Aborted => AssistantMessageEvent::Error {
                reason: ErrorReason::Aborted,
                error: response,
            },
            _ => {
                response.error_message = None;
                AssistantMessageEvent::Done {
                    reason: DoneReason::Stop,
                    message: response,
                }
            }
        });
        stream
    });
    let result = maho_ext_compaction::speculative::run_extension_compaction(
        &snapshot,
        Some("faux".into()),
        false,
        false,
        None,
        None,
        Some(&runner),
        &|_| {},
    )
    .await;
    let prompts = prompts.lock().expect("prompts").clone();
    (result, prompts)
}

const CHUNK_ANSWER: &str = r#"{"goal":[],"decisions":[],"facts":[],"done":[{"id":"t1.1"}],"todo":["open the PR"],"forbidden":[]}"#;

#[tokio::test]
async fn an_append_only_answer_becomes_the_next_chunk_and_can_close_an_offered_todo() {
    let (result, prompts) =
        run_append_only(&[(CHUNK_ANSWER, maho_ai::types::StopReason::Stop)]).await;
    let result = result.expect("compaction").expect("summary");
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0].contains("\n- t1.1: write tests"),
        "{}",
        prompts[0]
    );
    let details = result.details.expect("details");
    let log =
        maho_core::compaction::chunks::read_chunk_log(details.get("chunkLog"), &result.summary)
            .expect("a log that matches its summary");
    assert_eq!(log.chunks.len(), 2);
    assert_eq!(log.chunks[0].text, "## Todo\n- t1.1: write tests");
    assert_eq!(
        log.chunks[1].text,
        "## Done\n- t1.1\n\n## Todo\n- t2.1: open the PR"
    );
}

#[tokio::test]
async fn an_invalid_append_only_answer_is_corrected_once_then_sealed_verbatim() {
    use maho_ai::types::StopReason;
    for (second, sealed) in [
        (
            CHUNK_ANSWER,
            "## Done\n- t1.1\n\n## Todo\n- t2.1: open the PR",
        ),
        ("still prose", "## Opaque\nstill prose"),
    ] {
        let (result, prompts) =
            run_append_only(&[("prose", StopReason::Stop), (second, StopReason::Stop)]).await;
        let result = result.expect("compaction").expect("summary");
        assert_eq!(
            result.summary,
            format!("## Todo\n- t1.1: write tests\n\n{sealed}")
        );
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].starts_with(&prompts[0]));
        assert!(prompts[1].contains("invalid JSON"), "{}", prompts[1]);
    }
}

#[tokio::test]
async fn a_failed_or_aborted_correction_seals_nothing() {
    use maho_ai::types::StopReason;
    use maho_ext_compaction::speculative::SummaryGenerationError;
    let (failed, prompts) = run_append_only(&[
        ("prose", StopReason::Stop),
        ("partial text before the failure", StopReason::Error),
    ])
    .await;
    assert_eq!(prompts.len(), 2);
    assert!(
        matches!(failed, Err(SummaryGenerationError::Request(_))),
        "{failed:?}"
    );
    let (aborted, _) = run_append_only(&[
        ("prose", StopReason::Stop),
        ("partial", StopReason::Aborted),
    ])
    .await;
    assert!(matches!(aborted, Ok(None)), "{aborted:?}");
}

#[test]
fn a_branch_summary_keeps_its_own_prompt_in_an_append_only_session() {
    use maho_ext_compaction::{prompts::PromptVariant, speculative::get_prompt_variant};
    let mut preparation =
        summary_snapshot(append_only_model(), Vec::new(), 200_000, Vec::new()).preparation;
    preparation.settings.strategy =
        Some(maho_core::compaction::settings::CompactionStrategy::AppendOnly);
    assert_eq!(
        get_prompt_variant("branch", &preparation),
        PromptVariant::Branch
    );
    assert_eq!(
        get_prompt_variant("manual", &preparation),
        PromptVariant::AppendOnly
    );
}

fn read_tool() -> maho_ai::types::Tool {
    serde_json::from_value(json!({
        "name": "read",
        "description": "Read a file",
        "parameters": {"type": "object", "properties": {}}
    }))
    .expect("read tool")
}

#[tokio::test]
async fn anthropic_summary_replays_only_used_tool_schemas_and_forbids_calls() {
    use std::sync::{Arc, Mutex};
    let model: Model = serde_json::from_value(json!({"id":"claude","name":"claude","provider":"anthropic","api":"anthropic-messages","baseUrl":"https://example.com","reasoning":true,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":200000,"maxTokens":8192})).expect("model");
    let read = read_tool();
    let unused: maho_ai::types::Tool = serde_json::from_value(json!({
        "name": "unused",
        "description": "Unused",
        "parameters": {"type": "object", "properties": {}}
    }))
    .expect("unused tool");
    let mut assistant = maho_ai::utils::lazy::setup_error_message(&model, "");
    assistant.stop_reason = maho_ai::types::StopReason::ToolUse;
    assistant.error_message = None;
    assistant.content = vec![maho_ai::types::ContentBlock::ToolCall(
        maho_ai::types::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::Map::new(),
            incomplete: None,
            error_message: None,
            thought_signature: None,
            namespace: None,
            open_ai_completions_google_thought_signature: None,
        },
    )];
    let tool_result = maho_ai::types::Message::ToolResult(maho_ai::types::ToolResultMessage {
        tool_call_id: "c1".into(),
        tool_name: "read".into(),
        content: vec![maho_ai::types::ContentBlock::text("file")],
        details: None,
        usage: None,
        nested_calls: None,
        added_tool_names: None,
        is_error: false,
        timestamp: 3,
    });
    let snapshot = summary_snapshot(
        model,
        vec![read, unused],
        200000,
        vec![
            serde_json::to_value(&assistant).expect("assistant"),
            serde_json::to_value(&tool_result).expect("tool result"),
        ],
    );
    let calls = Arc::new(Mutex::new(Vec::<CapturedSummaryCall>::new()));
    let recorded = Arc::clone(&calls);
    let runner: SummaryStreamRunner = Arc::new(move |model, context, options| {
        recorded.lock().expect("calls").push(CapturedSummaryCall {
            tool_names: context
                .tools
                .as_ref()
                .map(|tools| tools.iter().map(|tool| tool.name.clone()).collect()),
            extra: options.extra.clone(),
            messages: context.messages.clone(),
        });
        summary_text_stream(model, "recovered summary")
    });
    let result = maho_ext_compaction::speculative::run_extension_compaction(
        &snapshot,
        Some("faux".into()),
        false,
        false,
        None,
        None,
        Some(&runner),
        &|_| {},
    )
    .await
    .expect("compaction")
    .expect("summary");
    assert_eq!(result.summary, "recovered summary");
    let calls = calls.lock().expect("calls");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool_names, Some(vec!["read".to_string()]));
    assert_eq!(calls[0].extra["toolChoice"], json!("none"));
    assert_eq!(calls[0].extra["thinkingEnabled"], json!(false));
    assert!(calls[0].messages.iter().any(
        |message| matches!(message, maho_ai::types::Message::ToolResult(result) if result.tool_call_id == "c1")
    ));
}

#[tokio::test]
async fn bare_tool_call_is_not_retried() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let model: Model = serde_json::from_value(json!({"id":"faux","name":"faux","provider":"faux","api":"faux","baseUrl":"https://example.com","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":200000,"maxTokens":8192})).expect("model");
    let snapshot = summary_snapshot(model, vec![read_tool()], 200000, Vec::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let runner: SummaryStreamRunner = Arc::new(move |model, _, _| {
        observed.fetch_add(1, Ordering::SeqCst);
        summary_tool_call_stream(model)
    });
    let result = maho_ext_compaction::speculative::run_extension_compaction(
        &snapshot,
        Some("faux".into()),
        false,
        false,
        None,
        None,
        Some(&runner),
        &|_| {},
    )
    .await;
    let message = match result {
        Err(maho_ext_compaction::speculative::SummaryGenerationError::EmptySummary(message)) => {
            message
        }
        other => panic!("expected empty summary, got {other:?}"),
    };
    assert!(message.contains("ToolUse"), "{message}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn completions_summary_omits_tools_and_caps_thinking_across_empty_stop_retry() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    let model: Model = serde_json::from_value(json!({"id":"relay","name":"relay","provider":"openai","api":"openai-completions","baseUrl":"https://example.com","reasoning":true,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":200000,"maxTokens":32768})).expect("model");
    let read = read_tool();
    let system = json!({
        "role": "system",
        "content": "mid-session tool declaration",
        "toolsAdded": [serde_json::to_value(&read).expect("tool")],
        "timestamp": 3,
    });
    let snapshot = summary_snapshot(model, vec![read], 200000, vec![system]);
    let calls = Arc::new(Mutex::new(Vec::<CapturedSummaryCall>::new()));
    let attempts = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::clone(&calls);
    let counter = Arc::clone(&attempts);
    let runner: SummaryStreamRunner = Arc::new(move |model, context, options| {
        let attempt = counter.fetch_add(1, Ordering::SeqCst);
        recorded.lock().expect("calls").push(CapturedSummaryCall {
            tool_names: context
                .tools
                .as_ref()
                .map(|tools| tools.iter().map(|tool| tool.name.clone()).collect()),
            extra: options.extra.clone(),
            messages: context.messages.clone(),
        });
        if attempt == 0 {
            summary_empty_stop_stream(model)
        } else {
            summary_text_stream(model, "recovered summary")
        }
    });
    let result = maho_ext_compaction::speculative::run_extension_compaction(
        &snapshot,
        Some("faux".into()),
        false,
        false,
        None,
        None,
        Some(&runner),
        &|_| {},
    )
    .await
    .expect("compaction")
    .expect("summary");
    assert_eq!(result.summary, "recovered summary");
    let calls = calls.lock().expect("calls");
    assert_eq!(calls.len(), 2);
    for call in calls.iter() {
        assert!(call.tool_names.is_none(), "{:?}", call.tool_names);
        assert!(!call.extra.contains_key("toolChoice"));
        assert_eq!(call.extra["omitEmptyTools"], json!(true));
        assert_eq!(call.extra["preferDisabledThinking"], json!(true));
        assert_eq!(call.extra["thinkingBudgets"]["low"], json!(2048));
        assert_eq!(call.extra["thinkingBudgets"]["high"], json!(2048));
        assert!(call.messages.iter().all(
            |message| !matches!(message, maho_ai::types::Message::System(system) if !system.tools_added.is_empty())
        ));
    }
    assert_eq!(calls[0].extra["reasoningEffort"], json!("low"));
    assert!(!calls[1].extra.contains_key("reasoningEffort"));
}

#[test]
fn summary_replay_tools_collects_assistant_tool_calls_even_without_tool_result_names() {
    let read = read_tool();
    let mut unused = read_tool();
    unused.name = "unused".into();
    let messages: Vec<maho_ai::types::Message> = vec![
        serde_json::from_value(json!({
            "role": "assistant",
            "content": [{"type": "toolCall", "id": "c1", "name": "read", "arguments": {}}],
            "api": "anthropic-messages",
            "provider": "anthropic",
            "model": "claude-sonnet-4-5",
            "usage": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}},
            "stopReason": "toolUse",
            "timestamp": 1
        }))
        .expect("assistant message"),
        serde_json::from_value(json!({
            "role": "toolResult",
            "toolCallId": "c1",
            "toolName": "",
            "content": [{"type": "text", "text": "ok"}],
            "isError": false,
            "timestamp": 2
        }))
        .expect("tool result"),
    ];
    let replay = summary_replay_tools(&[read, unused], "anthropic-messages", &messages)
        .expect("anthropic replay tools");
    let names: Vec<&str> = replay.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, vec!["read"]);
}

#[tokio::test]
async fn a_refused_request_with_images_retries_without_them() {
    use maho_core::compaction::{
        compaction::prepare_compaction, settings::default_compaction_settings,
    };
    use std::sync::{Arc, Mutex};
    let model: Model = serde_json::from_value(json!({"id":"m","name":"m","provider":"faux","api":"faux","baseUrl":"","reasoning":false,"input":["text","image"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":100000,"maxTokens":1000})).expect("image model");
    let entries = [
        json!({"type":"message","id":"old","parentId":null,"timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":[{"type":"image","data":"AAAA","mimeType":"image/png"},{"type":"text","text":"old ".repeat(2000)}],"timestamp":0}}),
        json!({"type":"message","id":"keep","parentId":"old","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"next","timestamp":0}}),
    ];
    let mut settings = default_compaction_settings();
    settings.keep_recent_tokens = 1;
    let snapshot = maho_ext_compaction::speculative::SpeculativeCompactionSnapshot {
        generation: 1,
        expected_revision: 1,
        model,
        context_window: 100000,
        preparation: prepare_compaction(&entries, &settings, true, false).expect("preparation"),
        branch_entries: entries.to_vec(),
        prompt_variant: maho_ext_compaction::prompts::PromptVariant::Default,
        custom_instructions: None,
        system_prompt: None,
        tools: Vec::new(),
        origin: Some("core-route".into()),
        without_images: false,
        image_settings: maho_ext_api::ImageSettings {
            auto_resize: true,
            block_images: false,
            max_historical_images: None,
        },
    };
    let sent_images = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&sent_images);
    let runner: SummaryStreamRunner = Arc::new(move |model, context, _| {
        let has_image = context.messages.iter().any(|message| match message {
            maho_ai::types::Message::User(user) => match &user.content {
                maho_ai::types::UserContent::Blocks(blocks) => blocks
                    .iter()
                    .any(|block| matches!(block, maho_ai::types::ContentBlock::Image(_))),
                maho_ai::types::UserContent::Text(_) => false,
            },
            maho_ai::types::Message::ToolResult(result) => result
                .content
                .iter()
                .any(|block| matches!(block, maho_ai::types::ContentBlock::Image(_))),
            _ => false,
        });
        let first = {
            let mut observed = observed.lock().expect("observed");
            let first = observed.is_empty();
            observed.push(has_image);
            first
        };
        let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        if first {
            stream.push(maho_ai::types::AssistantMessageEvent::Error {
                reason: maho_ai::types::ErrorReason::Error,
                error: maho_ai::utils::lazy::setup_error_message(
                    model,
                    "maximum context length exceeded",
                ),
            });
        } else {
            let mut response = maho_ai::utils::lazy::setup_error_message(model, "");
            response.stop_reason = maho_ai::types::StopReason::Stop;
            response.error_message = None;
            response.content = vec![maho_ai::types::ContentBlock::Text(
                maho_ai::types::TextContent {
                    text: "summary".into(),
                    ..Default::default()
                },
            )];
            stream.push(maho_ai::types::AssistantMessageEvent::Done {
                reason: maho_ai::types::DoneReason::Stop,
                message: response,
            });
        }
        stream
    });
    let result = maho_ext_compaction::speculative::run_extension_compaction(
        &snapshot,
        Some("faux".into()),
        false,
        false,
        None,
        None,
        Some(&runner),
        &|_| {},
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    // senpi#9482: pictures go first, and the text stays whole.
    assert_eq!(
        *sent_images.lock().expect("observed"),
        vec![true, false],
        "the retried request carries no image"
    );
}

/// senpi#9482: the extension's summary request follows the turn's image settings, with no image exempt from
/// the byte budget.
#[tokio::test]
async fn summary_request_follows_the_turns_image_settings_and_budget() {
    use maho_core::compaction::{
        compaction::prepare_compaction, settings::default_compaction_settings,
    };
    let model: Model = serde_json::from_value(json!({"id":"m","name":"m","provider":"extension-provider","api":"extension-api","baseUrl":"https://example.com","reasoning":false,"input":["text","image"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10000,"maxTokens":8000})).unwrap();
    let entries = [
        json!({"type":"message","id":"old","parentId":null,"timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"old ".repeat(500),"timestamp":0}}),
        json!({"type":"message","id":"keep","parentId":"old","timestamp":"1970-01-01T00:00:00.000Z","message":{"role":"user","content":"continue task","timestamp":0}}),
    ];
    let mut settings = default_compaction_settings();
    settings.keep_recent_tokens = 1;
    let preparation = prepare_compaction(&entries, &settings, true, false).unwrap();
    let mut assistant = maho_ai::utils::lazy::setup_error_message(&model, "");
    assistant.stop_reason = maho_ai::types::StopReason::Stop;
    assistant.error_message = None;
    assistant.content = serde_json::from_value(json!([{"type":"text","text":"seen"}])).unwrap();
    let picture = |data: String| json!({"role":"user","content":[{"type":"image","data":data,"mimeType":"image/png"}],"timestamp":0});
    let small = || picture("AAAA".into());
    let history = vec![
        small(),
        small(),
        small(),
        serde_json::to_value(&assistant).unwrap(),
        small(),
    ];
    let oversized = vec![picture(
        "A".repeat(maho_core::messages::TRANSPORT_IMAGE_BUDGET_BYTES + 1),
    )];
    for (block_images, max_historical_images, messages, expected) in [
        (false, None, history.clone(), 4),
        (true, None, history.clone(), 0),
        (false, Some(1), history, 2),
        (false, None, oversized, 0),
    ] {
        let snapshot = maho_ext_compaction::speculative::SpeculativeCompactionSnapshot {
            generation: 1,
            expected_revision: 1,
            model: model.clone(),
            context_window: 10000,
            preparation: preparation.clone(),
            branch_entries: entries.to_vec(),
            prompt_variant: maho_ext_compaction::prompts::PromptVariant::Default,
            custom_instructions: None,
            system_prompt: Some("agent prompt".into()),
            tools: Vec::new(),
            origin: None,
            without_images: false,
            image_settings: maho_ext_api::ImageSettings {
                auto_resize: true,
                block_images,
                max_historical_images,
            },
        };
        let sent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
        let observed = std::sync::Arc::clone(&sent);
        let runner: SummaryStreamRunner = std::sync::Arc::new(move |model, context, _| {
            let images = context
                .messages
                .iter()
                .filter_map(|message| match message {
                    maho_ai::types::Message::User(user) => match &user.content {
                        maho_ai::types::UserContent::Blocks(blocks) => Some(blocks),
                        maho_ai::types::UserContent::Text(_) => None,
                    },
                    _ => None,
                })
                .flatten()
                .filter(|block| matches!(block, maho_ai::types::ContentBlock::Image(_)))
                .count();
            observed.store(images, std::sync::atomic::Ordering::SeqCst);
            let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
            let mut response = maho_ai::utils::lazy::setup_error_message(model, "");
            response.stop_reason = maho_ai::types::StopReason::Stop;
            response.error_message = None;
            response.content =
                serde_json::from_value(json!([{"type":"text","text":"summary"}])).unwrap();
            stream.push(maho_ai::types::AssistantMessageEvent::Done {
                reason: maho_ai::types::DoneReason::Stop,
                message: response,
            });
            stream
        });
        let prompt = maho_ext_compaction::prompts::CompactionPrompt {
            system: "summary prompt",
            user: "summarize".into(),
        };
        generate_summary_message(
            SummaryRequestOptions {
                snapshot: &snapshot,
                messages: &messages,
                prompt: &prompt,
                api_key: Some("faux".into()),
                headers: None,
                extra_body: None,
                signal: None,
                max_duration: std::time::Duration::from_secs(5),
                omit_reasoning_options: false,
                stream_runner: Some(&runner),
                cwd: None,
                session_id: None,
                without_images: false,
                on_images_sent: None,
            },
            &|_| {},
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            sent.load(std::sync::atomic::Ordering::SeqCst),
            expected,
            "block_images={block_images} max_historical_images={max_historical_images:?}"
        );
    }
}
