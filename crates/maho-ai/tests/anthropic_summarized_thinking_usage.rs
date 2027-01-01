//! senpi#3399: the Anthropic Messages adapter stamps `usage.reasoningSummarized` for a request that
//! asked for summarized thinking when a non-redacted thinking block streamed.

use crate::anthropic_common::{CaptureServer, harness_haiku, sse};
use maho_ai::api::anthropic_messages;
use maho_ai::types::{Context, StreamOptions};
use serde_json::{Value, json};
use std::time::Duration;

fn summarized_thinking_sse() -> String {
    sse(&[
        (
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_sum","model":"claude-haiku-4-5","usage":{"input_tokens":1,"output_tokens":0}}}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"condensed plan"}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"ok"}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":1}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":1,"output_tokens":3400}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ])
}

fn plain_text_sse() -> String {
    sse(&[
        (
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_plain","model":"claude-haiku-4-5","usage":{"input_tokens":1,"output_tokens":0}}}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":1,"output_tokens":4}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ])
}

async fn run(body: String, thinking_display: Option<&str>) -> (Value, Value) {
    let server = CaptureServer::start_sse(body).await;
    let mut model = harness_haiku().clone();
    model.reasoning = true;
    model.base_url = server.base_url();
    let mut options = StreamOptions::default();
    options.request.api_key = Some("test-key".into());
    options.request.max_retries = Some(0);
    options.request.fetch = Some(server.client());
    options
        .extra
        .insert("thinkingEnabled".to_owned(), json!(true));
    if let Some(display) = thinking_display {
        options
            .extra
            .insert("thinkingDisplay".to_owned(), json!(display));
    }
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        anthropic_messages::stream(&model, &Context::default(), Some(options)).result(),
    )
    .await
    .expect("stream settles within the bound")
    .expect("stream result");
    let sent = server.last_body();
    server.shutdown();
    (sent, serde_json::to_value(result).expect("message json"))
}

#[tokio::test]
async fn stamps_usage_reasoning_summarized_when_a_summary_streams_without_a_reasoning_count() {
    let (sent, result) = run(summarized_thinking_sse(), None).await;
    assert_eq!(sent["thinking"]["display"], json!("summarized"));
    assert!(result["usage"].get("reasoning").is_none(), "{result}");
    assert_eq!(result["usage"]["reasoningSummarized"], json!(true));
}

#[tokio::test]
async fn does_not_stamp_the_marker_when_the_request_asked_for_omitted_display() {
    let (sent, result) = run(summarized_thinking_sse(), Some("omitted")).await;
    assert_eq!(sent["thinking"]["display"], json!("omitted"));
    assert!(
        result["usage"].get("reasoningSummarized").is_none(),
        "{result}"
    );
}

#[tokio::test]
async fn does_not_stamp_the_marker_on_a_plain_streamed_reply_without_thinking() {
    let (_, result) = run(plain_text_sse(), None).await;
    assert!(
        result["usage"].get("reasoningSummarized").is_none(),
        "{result}"
    );
}
