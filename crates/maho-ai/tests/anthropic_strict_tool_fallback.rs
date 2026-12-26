use crate::anthropic_common::{final_text_sse, harness_haiku, sse};
use maho_ai::api::anthropic_messages;
use maho_ai::types::{
    AssistantMessage, ConstrainedSampling, ConstrainedSamplingConfig, Context,
    JsonSchemaStrictness, Message, Model, StopReason, StreamOptions, Tool, UserContent,
    UserMessage,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

const GRAMMAR_ERROR: &str = "The compiled grammar is too large, which would cause performance issues. Simplify your tool schemas or reduce the number of strict tools.";

struct Reply {
    status: u16,
    content_type: &'static str,
    body: String,
}

fn json_reply(status: u16, message: &str, kind: &str) -> Reply {
    Reply {
        status,
        content_type: "application/json",
        body: json!({"type": "error", "error": {"type": kind, "message": message}}).to_string(),
    }
}

fn sse_reply(body: String) -> Reply {
    Reply {
        status: 200,
        content_type: "text/event-stream",
        body,
    }
}

struct ScriptedServer {
    address: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl ScriptedServer {
    async fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured = Arc::clone(&requests);
        let replies = Arc::new(Mutex::new(replies.into_iter()));
        let router = axum::Router::new().fallback(axum::routing::post(
            move |axum::Json(payload): axum::Json<Value>| {
                let captured = Arc::clone(&captured);
                let replies = Arc::clone(&replies);
                async move {
                    captured.lock().expect("requests").push(payload);
                    let reply = replies
                        .lock()
                        .expect("replies")
                        .next()
                        .expect("scripted reply for every request");
                    axum::http::Response::builder()
                        .status(reply.status)
                        .header("content-type", reply.content_type)
                        .body(axum::body::Body::from(reply.body))
                        .expect("reply")
                }
            },
        ));
        tokio::spawn(async move {
            axum::serve(listener, router).await.expect("server");
        });
        Self { address, requests }
    }

    fn model(&self) -> Model {
        let mut model = harness_haiku().clone();
        model.base_url = format!("http://{}", self.address);
        model
    }

    fn options(&self, session_id: Option<&str>) -> StreamOptions {
        let mut options = StreamOptions::default();
        options.request.api_key = Some("test-key".into());
        options.request.max_retries = Some(0);
        options.session_id = session_id.map(str::to_owned);
        options
    }

    fn bodies(&self) -> Vec<Value> {
        self.requests.lock().expect("requests").clone()
    }

    async fn run(&self, context: &Context, session_id: Option<&str>) -> AssistantMessage {
        let stream =
            anthropic_messages::stream(&self.model(), context, Some(self.options(session_id)));
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = stream.next().await.expect("event stream") {
                if let maho_ai::types::AssistantMessageEvent::Error { error, .. } = &event {
                    return error.clone();
                }
            }
            stream.result().await.expect("stream result")
        })
        .await
        .expect("stream settles within the bound")
    }
}

fn tool(name: &str, strict: Option<JsonSchemaStrictness>) -> Tool {
    Tool {
        name: name.to_owned(),
        description: "Look up a value".into(),
        parameters: json!({
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "required": ["value"]
        }),
        output_schema: None,
        freeform: None,
        constrained_sampling: strict.map(|strict| {
            ConstrainedSampling::Config(ConstrainedSamplingConfig::JsonSchema { strict })
        }),
    }
}

fn context(tools: Vec<Tool>) -> Context {
    Context {
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("Hello".into()),
            timestamp: 1,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })],
        tools: Some(tools),
        ..Context::default()
    }
}

fn strict_values(body: &Value) -> Vec<Option<bool>> {
    body["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool.get("strict").and_then(Value::as_bool))
        .collect()
}

fn fallback_diagnostics(message: &AssistantMessage) -> Vec<Value> {
    message
        .diagnostics
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter(|diagnostic| diagnostic.kind == "anthropic_strict_tools_fallback")
        .map(|diagnostic| serde_json::to_value(diagnostic).expect("diagnostic json"))
        .collect()
}

fn schema_failed_sse() -> String {
    sse(&[
        (
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_test","model":"claude-opus-5-6","usage":{"input_tokens":10,"output_tokens":0}}}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"schema_enforcement_failed"},"usage":{"output_tokens":1}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ])
}

#[tokio::test]
async fn strict_grammar_rejection_is_retried_without_strict_on_preferred_tools() {
    let server = ScriptedServer::start(vec![
        json_reply(400, GRAMMAR_ERROR, "invalid_request_error"),
        sse_reply(final_text_sse()),
    ])
    .await;
    let context = context(vec![
        tool("preferred", Some(JsonSchemaStrictness::Prefer)),
        tool("required", Some(JsonSchemaStrictness::Require)),
        tool("plain", None),
    ]);
    let result = server.run(&context, Some("strict-fallback-session")).await;

    assert_eq!(
        result.stop_reason,
        StopReason::Stop,
        "error={:?} diagnostics={:?} bodies={:?}",
        result.error_message,
        result.diagnostics,
        server.bodies()
    );
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        strict_values(&bodies[0]),
        vec![Some(true), Some(true), None]
    );
    assert_eq!(strict_values(&bodies[1]), vec![None, Some(true), None]);
    let diagnostics = fallback_diagnostics(&result);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0]["details"]["reason"],
        json!("strict_tool_limits_exceeded")
    );
    assert!(
        diagnostics[0]["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains(GRAMMAR_ERROR)
    );
}

#[tokio::test]
async fn a_second_rejection_is_surfaced_instead_of_retrying_again() {
    let server = ScriptedServer::start(vec![
        json_reply(400, GRAMMAR_ERROR, "invalid_request_error"),
        json_reply(
            400,
            "Required grammar is still too large",
            "invalid_request_error",
        ),
    ])
    .await;
    let context = context(vec![
        tool("preferred", Some(JsonSchemaStrictness::Prefer)),
        tool("required", Some(JsonSchemaStrictness::Require)),
    ]);
    let result = server.run(&context, Some("strict-second-rejection")).await;

    assert_eq!(result.stop_reason, StopReason::Error);
    assert!(
        result
            .error_message
            .as_deref()
            .unwrap_or_default()
            .contains("Required grammar is still too large")
    );
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(strict_values(&bodies[1]), vec![None, Some(true)]);
}

#[tokio::test]
async fn a_rejected_session_sends_preferred_tools_non_strict_on_the_next_request() {
    let server = ScriptedServer::start(vec![
        json_reply(400, GRAMMAR_ERROR, "invalid_request_error"),
        sse_reply(final_text_sse()),
        sse_reply(final_text_sse()),
    ])
    .await;
    let context = context(vec![tool("preferred", Some(JsonSchemaStrictness::Prefer))]);
    let first = server
        .run(&context, Some("strict-remembered-session"))
        .await;
    assert_eq!(
        first.stop_reason,
        StopReason::Stop,
        "error={:?} diagnostics={:?} bodies={:?}",
        first.error_message,
        first.diagnostics,
        server.bodies()
    );
    assert_eq!(fallback_diagnostics(&first).len(), 1);

    let second = server
        .run(&context, Some("strict-remembered-session"))
        .await;
    assert_eq!(second.stop_reason, StopReason::Stop);
    assert!(fallback_diagnostics(&second).is_empty());
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 3);
    assert_eq!(strict_values(&bodies[2]), vec![None]);
}

#[tokio::test]
async fn a_request_without_a_session_does_not_remember_the_rejection() {
    let server = ScriptedServer::start(vec![
        json_reply(400, GRAMMAR_ERROR, "invalid_request_error"),
        sse_reply(final_text_sse()),
        sse_reply(final_text_sse()),
    ])
    .await;
    let context = context(vec![tool("preferred", Some(JsonSchemaStrictness::Prefer))]);
    let first = server.run(&context, None).await;
    assert_eq!(
        first.stop_reason,
        StopReason::Stop,
        "error={:?} diagnostics={:?} bodies={:?}",
        first.error_message,
        first.diagnostics,
        server.bodies()
    );
    let second = server.run(&context, None).await;
    assert_eq!(second.stop_reason, StopReason::Stop);
    let bodies = server.bodies();
    assert_eq!(strict_values(&bodies[0]), vec![Some(true)]);
    assert_eq!(strict_values(&bodies[1]), vec![None]);
    assert_eq!(strict_values(&bodies[2]), vec![Some(true)]);
}

#[tokio::test]
async fn schema_enforcement_failed_fails_retryably_and_disables_preferred_strict_tools() {
    let server = ScriptedServer::start(vec![
        sse_reply(schema_failed_sse()),
        sse_reply(final_text_sse()),
    ])
    .await;
    let context = context(vec![
        tool("preferred", Some(JsonSchemaStrictness::Prefer)),
        tool("required", Some(JsonSchemaStrictness::Require)),
    ]);
    let result = server
        .run(&context, Some("strict-schema-enforcement"))
        .await;

    assert_eq!(result.stop_reason, StopReason::Error);
    assert!(
        result
            .error_message
            .as_deref()
            .unwrap_or_default()
            .contains("schema_enforcement_failed")
    );
    let diagnostics = fallback_diagnostics(&result);
    assert_eq!(
        diagnostics.len(),
        1,
        "all diagnostics={:?} bodies={:?}",
        result.diagnostics,
        server.bodies()
    );
    assert_eq!(
        diagnostics[0]["details"]["reason"],
        json!("schema_enforcement_failed")
    );

    let next = server
        .run(&context, Some("strict-schema-enforcement"))
        .await;
    assert_eq!(next.stop_reason, StopReason::Stop);
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(strict_values(&bodies[0]), vec![Some(true), Some(true)]);
    assert_eq!(strict_values(&bodies[1]), vec![None, Some(true)]);
}

#[tokio::test]
async fn a_strict_grammar_rejection_on_required_tools_is_not_retried() {
    let server = ScriptedServer::start(vec![json_reply(
        400,
        GRAMMAR_ERROR,
        "invalid_request_error",
    )])
    .await;
    let context = context(vec![tool("required", Some(JsonSchemaStrictness::Require))]);
    let result = server.run(&context, Some("strict-required-only")).await;
    assert_eq!(result.stop_reason, StopReason::Error);
    assert!(fallback_diagnostics(&result).is_empty());
    assert_eq!(server.bodies().len(), 1);
}
