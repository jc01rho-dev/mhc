//! Port of senpi packages/ai/test/google-provider-diagnostic.test.ts.

use crate::google_fixtures;

use google_fixtures::server::RecordingServer;
use google_fixtures::{builtin_model, context, user_text};
use maho_ai::api::google_generative_ai::stream as stream_google_generative_ai;
use maho_ai::types::{
    AssistantMessage, AssistantMessageEventStream, Model, ProviderRequestOptions, StopReason,
    StreamOptions,
};
use maho_ai::utils::provider_diagnostic::sanitize_provider_diagnostic;
use maho_ai::utils::retry::is_retryable_assistant_error;
use serde_json::{Value, json};

fn key_error() -> Value {
    json!({
        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
        "reason": "API_KEY_INVALID",
        "domain": "googleapis.com",
    })
}

fn rejection(details: Vec<Value>) -> Value {
    json!({
        "error": {
            "code": 400,
            "status": "INVALID_ARGUMENT",
            "message": "API key not valid.",
            "details": details,
        }
    })
}

fn options(max_retries: u32) -> StreamOptions {
    StreamOptions {
        request: ProviderRequestOptions {
            api_key: Some("test-key".into()),
            max_retries: Some(max_retries),
            ..ProviderRequestOptions::default()
        },
        ..StreamOptions::default()
    }
}

fn google_model(base_url: &str) -> Model {
    let mut model = builtin_model("google", "gemini-2.5-flash");
    model.base_url = base_url.to_owned();
    model
}

async fn result(stream: AssistantMessageEventStream) -> AssistantMessage {
    tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
        .await
        .expect("bounded wait")
        .expect("result")
}

async fn rejection_server(body: &Value) -> RecordingServer {
    RecordingServer::start_with_status(
        "400 Bad Request",
        body.to_string().into_bytes(),
        "application/json",
    )
    .await
}

// senpi#8752: the SDK puts the JSON error envelope in ApiError.message.
#[tokio::test]
async fn identifies_a_rejected_google_key_without_retrying_or_replacing_the_provider_error() {
    let body = rejection(vec![
        json!({ "@type": "type.googleapis.com/google.rpc.LocalizedMessage" }),
        key_error(),
    ]);
    let server = rejection_server(&body).await;
    let message = result(stream_google_generative_ai(
        &google_model(&server.base_url()),
        &context(vec![user_text("hello")]),
        Some(options(1)),
    ))
    .await;

    assert_eq!(server.requests().len(), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    let expected_message = body.to_string();
    assert_eq!(
        message.error_message.as_deref(),
        Some(expected_message.as_str())
    );
    assert!(!is_retryable_assistant_error(&message));
    let raw = serde_json::to_value(
        message
            .provider_diagnostic
            .as_ref()
            .expect("provider diagnostic"),
    )
    .expect("diagnostic serializes");
    let sanitized = sanitize_provider_diagnostic(&raw).expect("valid diagnostic");
    assert_eq!(
        serde_json::to_value(sanitized).expect("sanitized diagnostic serializes"),
        json!({
            "category": "auth",
            "httpStatus": 400,
            "code": "API_KEY_INVALID",
            "evidence": "structured_code",
        })
    );
}

#[tokio::test]
async fn does_not_infer_auth_from_prose_or_a_reason_on_a_different_detail_type() {
    let mut wrong_detail = key_error();
    wrong_detail["@type"] = json!("type.googleapis.com/google.rpc.BadRequest");
    let body = rejection(vec![wrong_detail]);
    let server = rejection_server(&body).await;
    let message = result(stream_google_generative_ai(
        &google_model(&server.base_url()),
        &context(vec![user_text("hello")]),
        Some(options(1)),
    ))
    .await;

    assert_eq!(message.stop_reason, StopReason::Error);
    // Fork adaptation: run_stream falls back to a status-only diagnostic for any SDK HTTP error,
    // so a 400 without proof stays invalid_request instead of upstream's absent diagnostic.
    assert_eq!(
        serde_json::to_value(
            message
                .provider_diagnostic
                .as_ref()
                .expect("status diagnostic")
        )
        .expect("diagnostic serializes"),
        json!({
            "category": "invalid_request",
            "httpStatus": 400,
            "evidence": "structured_status",
        })
    );
}

#[tokio::test]
async fn does_not_attribute_a_payload_hook_failure_to_the_provider() {
    let hook_message = rejection(vec![key_error()]).to_string();
    let mut hook_options = options(1);
    hook_options.request.async_on_payload = Some(std::sync::Arc::new(move |_, _, _| {
        let message = hook_message.clone();
        Box::pin(async move { Err::<Option<Value>, String>(message) })
    }));
    let mut model = builtin_model("google", "gemini-2.5-flash");
    model.base_url = "http://127.0.0.1:1".to_owned();
    let message = result(stream_google_generative_ai(
        &model,
        &context(vec![user_text("hello")]),
        Some(hook_options),
    ))
    .await;

    assert_eq!(message.stop_reason, StopReason::Error);
    assert!(message.provider_diagnostic.is_none());
}
