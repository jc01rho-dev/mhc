//! senpi#9495: an Anthropic 503 names its wait only in its headers; its body is not rate-limit prose.

use crate::anthropic_common::{CaptureServer, harness_haiku};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use maho_ai::api::anthropic_messages;
use maho_ai::types::{Context, Message, StopReason, StreamOptions, UserContent, UserMessage};
use maho_ai::utils::retry_hint::parse_retry_after_ms_marker;
use serde_json::json;
use std::time::Duration;

const BODY_WAIT: &str = "Overloaded. Please try again in 3600 seconds.";

/// The error text of a 503 carrying `headers` and a body that names its own wait.
async fn error_of_503(headers: Vec<(HeaderName, HeaderValue)>) -> String {
    let body =
        json!({"type": "error", "error": {"type": "overloaded_error", "message": BODY_WAIT}});
    let server = CaptureServer::start_response(
        StatusCode::SERVICE_UNAVAILABLE,
        headers,
        body.to_string().into_bytes(),
    )
    .await;
    let mut model = harness_haiku().clone();
    model.base_url = server.base_url();
    let mut options = StreamOptions::default();
    options.request.api_key = Some("test-key".into());
    options.request.max_retries = Some(0);
    options.request.fetch = Some(server.client());
    let context = Context {
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("Write a sentence.".into()),
            timestamp: 1,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })],
        ..Context::default()
    };
    let stream = anthropic_messages::stream(&model, &context, Some(options));
    let message = tokio::time::timeout(Duration::from_secs(10), stream.result())
        .await
        .expect("bounded stream")
        .expect("stream result");
    server.shutdown();
    assert_eq!(message.stop_reason, StopReason::Error);
    let error = message.error_message.expect("error message");
    assert!(error.contains(BODY_WAIT), "{error}");
    error
}

#[tokio::test]
async fn a_503_carries_the_wait_its_retry_after_header_names() {
    let error = error_of_503(vec![(
        HeaderName::from_static("retry-after"),
        HeaderValue::from_static("7"),
    )])
    .await;
    assert_eq!(parse_retry_after_ms_marker(&error), Some(7_000), "{error}");
}

#[tokio::test]
async fn a_503_body_wait_is_not_read_as_a_retry_hint() {
    let error = error_of_503(Vec::new()).await;
    assert!(!error.contains("retry-after-ms"), "{error}");
}
