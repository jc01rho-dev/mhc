//! Strict-tool fallback of the Bedrock Converse adapter, the counterpart of anthropic_strict_tool_fallback.rs.

use crate::replay_misc::load_case;
use base64::Engine as _;
use maho_ai::api::bedrock_converse_stream;
use maho_ai::models_generated::MODELS;
use maho_ai::types::{
    AssistantMessage, AssistantMessageEvent, ConstrainedSampling, ConstrainedSamplingConfig,
    Context, JsonSchemaStrictness, Message, Model, ProviderEnv, StopReason, StreamOptions, Tool,
    UserContent, UserMessage,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const GRAMMAR_ERROR: &str =
    "The compiled grammar is too large, which would cause performance issues.";

struct Request {
    body: Value,
    /// The signed payload hash equals the hash of the body that was sent.
    signed_body: bool,
    authorization: String,
}

struct Server {
    address: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
}

fn rejection(message: &str) -> (u16, Vec<u8>) {
    (400, json!({ "message": message }).to_string().into_bytes())
}

fn recorded_success() -> (u16, Vec<u8>) {
    let spec = load_case("ai-replay-bedrock-basic");
    let encoded = spec["fixture"]["bodyBase64"].as_str().expect("body");
    let body = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .expect("base64");
    (200, body)
}

impl Server {
    async fn start(replies: Vec<(u16, Vec<u8>)>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let address = listener.local_addr().expect("address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let replies = Arc::new(Mutex::new(replies.into_iter()));
        let router = axum::Router::new().fallback(axum::routing::post(
            move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let captured = Arc::clone(&captured);
                let replies = Arc::clone(&replies);
                async move {
                    let header = |name: &str| {
                        headers
                            .get(name)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_owned()
                    };
                    captured.lock().expect("requests").push(Request {
                        signed_body: header("x-amz-content-sha256")
                            == hex::encode(Sha256::digest(&body)),
                        authorization: header("authorization"),
                        body: serde_json::from_slice(&body).expect("json body"),
                    });
                    let (status, bytes) = replies
                        .lock()
                        .expect("replies")
                        .next()
                        .expect("a scripted reply for every request");
                    axum::http::Response::builder()
                        .status(status)
                        .header("content-type", "application/vnd.amazon.eventstream")
                        .body(axum::body::Body::from(bytes))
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
        let mut model = MODELS
            .get("amazon-bedrock")
            .expect("bedrock catalog")
            .values()
            .find(|model| model.id == "anthropic.claude-haiku-4-5-20251001-v1:0")
            .expect("a strict-capable bedrock row")
            .clone();
        model.base_url = format!("http://{}", self.address);
        model
    }

    async fn run(&self, tools: Vec<Tool>, session_id: &str) -> AssistantMessage {
        let env: ProviderEnv = [
            ("AWS_ACCESS_KEY_ID", "AKIDTEST"),
            ("AWS_SECRET_ACCESS_KEY", "test-secret"),
            ("AWS_REGION", "us-east-1"),
            ("AWS_BEDROCK_FORCE_HTTP1", "1"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
        let mut options = StreamOptions::default();
        options.request.env = Some(env);
        options.session_id = Some(session_id.to_owned());
        let context = Context {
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
        };
        let stream = bedrock_converse_stream::stream(&self.model(), &context, Some(options));
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = stream.next().await.expect("event stream") {
                if let AssistantMessageEvent::Error { error, .. } = &event {
                    return error.clone();
                }
            }
            stream.result().await.expect("stream result")
        })
        .await
        .expect("stream settles within the bound")
    }

    /// The strict flag of every tool, per request.
    fn strict_flags(&self) -> Vec<Vec<Option<bool>>> {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .map(|request| {
                request.body["toolConfig"]["tools"]
                    .as_array()
                    .expect("tools")
                    .iter()
                    .map(|tool| tool["toolSpec"].get("strict").and_then(Value::as_bool))
                    .collect()
            })
            .collect()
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

fn fallbacks(message: &AssistantMessage) -> Vec<Value> {
    message
        .diagnostics
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter(|diagnostic| diagnostic.kind == "bedrock_strict_tools_fallback")
        .map(|diagnostic| serde_json::to_value(diagnostic).expect("diagnostic json"))
        .collect()
}

#[tokio::test]
async fn a_strict_rejection_retries_once_resigned_and_is_remembered_by_the_session() {
    let server = Server::start(vec![
        rejection(GRAMMAR_ERROR),
        recorded_success(),
        recorded_success(),
    ])
    .await;
    let tools = || {
        vec![
            tool("preferred", Some(JsonSchemaStrictness::Prefer)),
            tool("required", Some(JsonSchemaStrictness::Require)),
            tool("plain", None),
        ]
    };
    let first = server.run(tools(), "bedrock-strict-remembered").await;
    assert_ne!(
        first.stop_reason,
        StopReason::Error,
        "{:?}",
        first.error_message
    );
    let diagnostics = fallbacks(&first);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0]["details"]["reason"],
        json!("strict_tool_limits_exceeded")
    );

    let second = server.run(tools(), "bedrock-strict-remembered").await;
    assert_ne!(
        second.stop_reason,
        StopReason::Error,
        "{:?}",
        second.error_message
    );
    assert!(fallbacks(&second).is_empty());

    assert_eq!(
        server.strict_flags(),
        vec![
            vec![Some(true), Some(true), None],
            vec![None, Some(true), None],
            vec![None, Some(true), None],
        ]
    );
    let requests = server.requests.lock().expect("requests");
    assert!(requests.iter().all(|request| request.signed_body));
    assert_ne!(
        requests[0].authorization, requests[1].authorization,
        "the retry signs its own body"
    );
}

#[tokio::test]
async fn a_second_strict_rejection_is_surfaced() {
    let server = Server::start(vec![rejection(GRAMMAR_ERROR), rejection(GRAMMAR_ERROR)]).await;
    let result = server
        .run(
            vec![
                tool("preferred", Some(JsonSchemaStrictness::Prefer)),
                tool("required", Some(JsonSchemaStrictness::Require)),
            ],
            "bedrock-strict-second",
        )
        .await;
    assert_eq!(result.stop_reason, StopReason::Error);
    assert!(
        result
            .error_message
            .as_deref()
            .unwrap_or_default()
            .contains(GRAMMAR_ERROR)
    );
    assert_eq!(
        server.strict_flags(),
        vec![vec![Some(true), Some(true)], vec![None, Some(true)]]
    );
}

#[tokio::test]
async fn a_rejection_of_required_strict_tools_is_not_retried() {
    let server = Server::start(vec![rejection(GRAMMAR_ERROR)]).await;
    let result = server
        .run(
            vec![tool("required", Some(JsonSchemaStrictness::Require))],
            "bedrock-strict-required",
        )
        .await;
    assert_eq!(result.stop_reason, StopReason::Error);
    assert!(fallbacks(&result).is_empty());
    assert_eq!(server.strict_flags(), vec![vec![Some(true)]]);
}
