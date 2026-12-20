use maho_ai::{
    types::{
        AssistantMessage, AssistantMessageEvent, DoneReason, Message, Model, StopReason, Usage,
    },
    utils::event_stream::AssistantMessageEventStream,
};
use maho_ext_btw::side_query::{build_side_query_context, collect_reply};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
fn message() -> AssistantMessage {
    AssistantMessage {
        credential_served_recently: None,
        timing: None,
        failure_source: None,
        content: vec![],
        api: "faux".into(),
        provider: "faux".into(),
        model: "m".into(),
        response_model: None,
        response_id: None,
        thinking_level: None,
        provider_thinking_level: None,
        diagnostics: None,
        prompt_cache_breakpoint: None,
        prompt_cache_diagnostics: None,
        provider_diagnostic: None,
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        stop_details: None,
        deferred: None,
        error_message: None,
        error_cause: None,
        abort_source: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: 0,
    }
}
#[tokio::test]
async fn deltas_accumulate_until_done() {
    let stream = AssistantMessageEventStream::assistant();
    stream.push(AssistantMessageEvent::Start { partial: message() });
    for delta in ["A", "B"] {
        stream.push(AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: delta.into(),
            partial: message(),
        });
    }
    stream.push(AssistantMessageEvent::Done {
        reason: DoneReason::Stop,
        message: message(),
    });
    let mut deltas = Vec::new();
    assert_eq!(
        collect_reply(&stream, 30000, |delta| deltas.push(delta.to_owned()))
            .await
            .expect("reply"),
        "AB"
    );
    assert_eq!(deltas, ["A", "B"]);
}
// senpi `it.each` "omits native web search from $api side requests (withText=$withText)". The Rust
// side query has no `runSideQuery` seam taking a `streamFn`, so the built context is streamed
// through `compat::stream_simple` (the TS `streamSimple`) and the async payload hook captures the
// request body, then fails the request before any transport is opened.
async fn assert_native_web_search_omitted_from_side_request(
    api: &str,
    provider: &str,
    with_text: bool,
) {
    let model: Model = serde_json::from_value(json!({
        "id": "btw-native-replay", "name": "btw-native-replay", "api": api, "provider": provider,
        "baseUrl": "http://127.0.0.1:1/v1", "reasoning": false, "input": ["text"],
        "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0},
        "contextWindow": 128_000, "maxTokens": 16_384
    }))
    .expect("model");
    let mut content = vec![json!({
        "type": "providerNative", "subtype": "web_search_call",
        "raw": {
            "id": "ws_btw_fixture", "type": "web_search_call", "status": "completed",
            "action": {"type": "search", "query": "fixture documentation"}
        }
    })];
    if with_text {
        content.push(json!({"type": "text", "text": "earlier visible answer"}));
    }
    let history: Vec<Message> = serde_json::from_value(json!([
        {"role": "user", "content": "earlier question", "timestamp": 1},
        {
            "role": "assistant", "content": content, "api": api, "provider": provider,
            "model": "btw-native-replay",
            "usage": {
                "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
            },
            "stopReason": "stop", "timestamp": 2
        }
    ]))
    .expect("history");
    let original = history.clone();
    let context = build_side_query_context("BASE", history.clone(), "side question", &model)
        .expect("context");
    let captured: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let mut options = maho_ai::types::SimpleStreamOptions::default();
    options.stream.request.api_key = Some("btw-fixture-key".to_owned());
    let hook_capture = Arc::clone(&captured);
    options.stream.request.async_on_payload = Some(Arc::new(move |body, _, _| {
        let hook_capture = Arc::clone(&hook_capture);
        Box::pin(async move {
            *hook_capture.lock().expect("payload lock") = Some(body);
            Err::<Option<Value>, String>("btw payload captured before transport".to_owned())
        })
    }));

    let stream = maho_ai::compat::stream_simple(&model, &context, Some(options));
    let error = collect_reply(&stream, 10_000, |_| {})
        .await
        .expect_err("the payload hook rejects the request");
    assert!(
        error.contains("btw payload captured before transport"),
        "{error}"
    );

    let payload = captured
        .lock()
        .expect("payload lock")
        .clone()
        .expect("payload captured");
    let tools = payload
        .get("tools")
        .filter(|tools| !tools.is_null())
        .cloned()
        .unwrap_or_else(|| json!([]));
    assert_eq!(tools, json!([]), "{payload:#}");
    let input = payload["input"].as_array().expect("payload input items");
    assert!(
        !input.iter().any(|item| item["type"] == "web_search_call"),
        "{payload:#}"
    );
    let input_text = payload["input"].to_string();
    assert!(input_text.contains("earlier question"), "{input_text}");
    assert!(input_text.contains("side question"), "{input_text}");
    if with_text {
        assert!(
            input_text.contains("earlier visible answer"),
            "{input_text}"
        );
    }
    assert_eq!(history, original);
}
#[tokio::test]
async fn omits_native_web_search_from_openai_responses_side_requests_with_text_false() {
    assert_native_web_search_omitted_from_side_request("openai-responses", "openai", false).await;
}
#[tokio::test]
async fn omits_native_web_search_from_openai_responses_side_requests_with_text_true() {
    assert_native_web_search_omitted_from_side_request("openai-responses", "openai", true).await;
}
#[tokio::test]
async fn omits_native_web_search_from_openai_codex_responses_side_requests_with_text_false() {
    assert_native_web_search_omitted_from_side_request(
        "openai-codex-responses",
        "chatgpt-subscription",
        false,
    )
    .await;
}
#[tokio::test]
async fn omits_native_web_search_from_openai_codex_responses_side_requests_with_text_true() {
    assert_native_web_search_omitted_from_side_request(
        "openai-codex-responses",
        "chatgpt-subscription",
        true,
    )
    .await;
}
#[tokio::test(start_paused = true)]
async fn start_event_does_not_establish() {
    let stream = AssistantMessageEventStream::assistant();
    stream.push(AssistantMessageEvent::Start { partial: message() });
    assert!(collect_reply(&stream, 30000, |_| {}).await.is_err());
}
#[tokio::test(start_paused = true)]
async fn stream_failure_propagates() {
    let stream = AssistantMessageEventStream::assistant();
    stream.fail(maho_ai::utils::event_stream::StreamError::new("failed"));
    assert_eq!(
        collect_reply(&stream, 30000, |_| {})
            .await
            .expect_err("stream failure"),
        "failed"
    );
}
