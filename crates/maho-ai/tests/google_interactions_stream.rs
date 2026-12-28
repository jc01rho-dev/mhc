//! Deterministic regression tests for the public
//! `maho_ai::api::google_interactions::stream` entry point.
//!
//! Ported from the Google per-user quota Interactions API suites of
//! senpi#8485 (commits 0826c331ca and 9692631689): the successful
//! interleaved thought/text/tool-call stream, the stream cut before
//! `interaction.completed`, the streamed 429 classification with its
//! per-minute retry outcome, and cancellation of a response body that is
//! waiting for bytes. Every case talks to a real loopback HTTP/SSE server;
//! nothing is stubbed below `stream`.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use maho_ai::api::google_interactions::{stream, stream_simple};
use maho_ai::types::{
    AssistantMessage, AssistantMessageEvent, AudioContent, ContentBlock, Context, ErrorReason,
    InputModality, Message, Model, ModelThinkingLevel, ProviderHeaders, ProviderRequestOptions,
    SimpleStreamOptions, StopReason, StreamOptions, TextContent, ThinkingContent, ThinkingLevel,
    ThinkingLevelMap, ToolCall, ToolResultMessage, UserContent, UserMessage,
};
use maho_ai::utils::abort::{AbortController, AbortReason};
use maho_ai::utils::event_stream::AssistantMessageEventStream;
use maho_ai::utils::retry::{
    ErrorMessageClass, GOOGLE_PLAN_ALLOWANCE_MARKER, GOOGLE_PLAN_RATE_LIMIT_MARKER,
    classify_error_message, is_retryable_assistant_error,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

use crate::google_fixtures::model_with;

const BOUND: Duration = Duration::from_secs(10);
const AUTH_HEADER: &str = "Bearer test-access-token";
const MODEL_AUTH_HEADER: &str = "Bearer model-access-token";

async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(BOUND, future)
        .await
        .expect("bounded wait")
}

/// One request the fake API received, reduced to what the assertions read.
#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    url: String,
    headers: HeaderMap,
    body: Value,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }
}

#[derive(Clone)]
enum Reply {
    /// A 200 `text/event-stream` carrying the frames, then ending the body.
    Sse(Vec<Value>),
    /// A JSON error response with the given status and optional extra headers.
    Error {
        status: u16,
        headers: Vec<(String, String)>,
        body: Value,
    },
}

/// Lets a hanging-body test hold the response body open without a sleep:
/// the server signals `head_written` when the response head is on the wire
/// (the client is then parked waiting for body bytes), and resolves the body
/// only after the test sends on `release`.
struct Gate {
    head_written: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

struct Script {
    reply: Reply,
    gate: Option<Gate>,
}

struct Server {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Recorded>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn start(reply: Reply) -> Self {
        Self::start_script(Script { reply, gate: None }).await
    }

    async fn start_script(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback server");
        let addr = listener.local_addr().expect("server addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let state = HandlerState {
            script: Arc::new(Mutex::new(Some(script))),
            requests: Arc::clone(&requests),
        };
        let router = Router::new()
            .fallback(any(handle_request))
            .with_state(state);
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve loopback");
        });
        Self {
            addr,
            requests,
            task,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1beta", self.addr)
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn stop(self) {
        self.task.abort();
    }
}

#[derive(Clone)]
struct HandlerState {
    script: Arc<Mutex<Option<Script>>>,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

async fn handle_request(
    State(state): State<HandlerState>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let recorded = Recorded {
        method: method.to_string(),
        url: uri.path().to_owned(),
        headers,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    };
    state
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(recorded);
    let Some(script) = state
        .script
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "the fake API answers one request",
        )
            .into_response();
    };
    match script.reply {
        Reply::Sse(events) => {
            let (body_tx, body_rx) = mpsc::channel::<Result<Bytes, Infallible>>(4);
            if let Some(gate) = script.gate {
                // Hold the body open: the client reads the head, then blocks for bytes.
                tokio::spawn(async move {
                    let _ = gate.head_written.send(());
                    let _ = gate.release.await;
                    drop(body_tx);
                });
            } else {
                tokio::spawn(async move {
                    for event in events {
                        if body_tx
                            .send(Ok(Bytes::from(format!("data: {event}\n\n"))))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(futures::stream::unfold(
                    body_rx,
                    |mut rx| async move {
                        match rx.recv().await {
                            Some(Ok(bytes)) => Some((Ok::<_, Infallible>(bytes), rx)),
                            Some(Err(never)) => match never {},
                            None => None,
                        }
                    },
                )))
                .expect("sse response")
        }
        Reply::Error {
            status,
            headers: extra,
            body,
        } => {
            let mut builder = Response::builder()
                .status(StatusCode::from_u16(status).expect("valid status"))
                .header("content-type", "application/json");
            for (name, value) in extra {
                builder = builder.header(name, value);
            }
            builder
                .body(Body::from(body.to_string()))
                .expect("error response")
        }
    }
}

fn model(base_url: &str) -> Model {
    let mut model = model_with(
        "google-interactions",
        "google-per-user-quota",
        "gemini-3-pro",
    );
    model.base_url = base_url.to_owned();
    model
}

/// A model whose own `headers` carry the credential, as a models.json entry can.
fn model_with_authorization(base_url: &str) -> Model {
    let mut model = model(base_url);
    model.headers = Some(BTreeMap::from([(
        "Authorization".to_owned(),
        MODEL_AUTH_HEADER.to_owned(),
    )]));
    model
}

fn headers(authorization: Option<&str>) -> ProviderHeaders {
    let mut map = ProviderHeaders::new();
    if let Some(value) = authorization {
        map.insert("Authorization".into(), Some(value.into()));
    }
    map
}

fn read_tool() -> maho_ai::types::Tool {
    maho_ai::types::Tool {
        name: "read".into(),
        description: "Read a file".into(),
        parameters: json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
        }),
        output_schema: None,
        freeform: None,
        constrained_sampling: None,
    }
}

fn context() -> Context {
    Context {
        system_prompt: Some("Be brief.".into()),
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("Read a.txt".into()),
            timestamp: 1,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })],
        tools: Some(vec![read_tool()]),
        active_tool_names: None,
    }
}

fn options(authorization: Option<&str>) -> StreamOptions {
    StreamOptions {
        request: ProviderRequestOptions {
            headers: Some(headers(authorization)),
            max_retries: Some(0),
            ..ProviderRequestOptions::default()
        },
        ..StreamOptions::default()
    }
}

async fn result(stream: AssistantMessageEventStream) -> AssistantMessage {
    bounded(stream.result()).await.expect("stream result")
}

fn claude_tool_history() -> Context {
    let mut history = context();
    history
        .messages
        .push(Message::Assistant(Arc::new(AssistantMessage {
            failure_source: None,
            credential_served_recently: None,
            timing: None,
            thinking_level: None,
            provider_diagnostic: None,
            prompt_cache_breakpoint: None,
            prompt_cache_diagnostics: None,
            error_cause: None,
            content: vec![
                ContentBlock::Thinking(ThinkingContent {
                    thinking: "private plan".into(),
                    thinking_signature: Some("foreign".into()),
                    ..Default::default()
                }),
                ContentBlock::ToolCall(ToolCall {
                    id: "t1".into(),
                    name: "read".into(),
                    thought_signature: Some("foreign".into()),
                    ..Default::default()
                }),
            ],
            api: "anthropic-messages".into(),
            provider: "anthropic".into(),
            model: "claude".into(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            diagnostics: None,
            usage: Default::default(),
            stop_reason: StopReason::ToolUse,
            stop_details: None,
            deferred: None,
            error_message: None,
            abort_source: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: 2,
        })));
    history
        .messages
        .push(Message::ToolResult(ToolResultMessage {
            tool_call_id: "t1".into(),
            tool_name: "read".into(),
            content: vec![ContentBlock::Text(TextContent {
                text: "file contents".into(),
                ..Default::default()
            })],
            details: None,
            usage: None,
            nested_calls: None,
            added_tool_names: None,
            is_error: false,
            timestamp: 3,
        }));
    history
}

fn step_events() -> Vec<Value> {
    vec![
        json!({ "event_type": "step.start", "index": 0, "step": { "type": "thought" } }),
        json!({
            "event_type": "step.delta",
            "index": 0,
            "delta": { "type": "thought_summary", "content": { "type": "text", "text": "plan" } },
        }),
        json!({ "event_type": "step.delta", "index": 0, "delta": { "type": "thought_signature", "signature": "sig-1" } }),
        json!({ "event_type": "step.stop", "index": 0 }),
        json!({ "event_type": "step.start", "index": 1, "step": { "type": "model_output" } }),
        json!({ "event_type": "step.delta", "index": 1, "delta": { "type": "text", "text": "Read" } }),
        json!({ "event_type": "step.delta", "index": 1, "delta": { "type": "text", "text": "ing." } }),
        json!({ "event_type": "step.stop", "index": 1 }),
        json!({ "event_type": "step.start", "index": 2, "step": { "type": "function_call", "id": "call-1", "name": "read" } }),
        json!({ "event_type": "step.delta", "index": 2, "delta": { "type": "arguments_delta", "arguments": "{\"path\":" } }),
        json!({ "event_type": "step.delta", "index": 2, "delta": { "type": "arguments_delta", "arguments": "\"a.txt\"}" } }),
        json!({ "event_type": "step.stop", "index": 2 }),
        json!({
            "event_type": "interaction.completed",
            "interaction": {
                "id": "i-2",
                "status": "requires_action",
                "usage": {
                    "total_input_tokens": 100,
                    "total_cached_tokens": 40,
                    "total_output_tokens": 10,
                    "total_thought_tokens": 5,
                    "total_tokens": 115,
                },
            },
        }),
    ]
}

/// `google-interactions.test.ts` "turns step events into thinking, text and a tool call".
#[tokio::test]
async fn interleaved_steps_become_thinking_text_and_a_tool_call() {
    let server = Server::start(Reply::Sse(step_events())).await;
    let message = result(stream(
        &model(&server.base_url()),
        &context(),
        Some(options(Some(AUTH_HEADER))),
    ))
    .await;

    assert_eq!(message.stop_reason, StopReason::ToolUse);
    assert_eq!(message.raw_stop_reason.as_deref(), Some("requires_action"));
    assert_eq!(message.response_id.as_deref(), Some("i-2"));
    assert_eq!(
        message.content,
        vec![
            ContentBlock::Thinking(ThinkingContent {
                thinking: "plan".into(),
                thinking_signature: Some("sig-1".into()),
                ..ThinkingContent::default()
            }),
            ContentBlock::Text(TextContent {
                text: "Reading.".into(),
                ..TextContent::default()
            }),
            ContentBlock::ToolCall(ToolCall {
                id: "call-1".into(),
                name: "read".into(),
                arguments: json!({ "path": "a.txt" })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                ..ToolCall::default()
            }),
        ]
    );
    // total_input_tokens minus cached, output plus thought tokens, cached kept.
    assert_eq!(
        (
            message.usage.input,
            message.usage.cache_read,
            message.usage.output
        ),
        (60, 40, 15)
    );
    assert_eq!(message.usage.total_tokens, 115);

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.url, "/v1beta/interactions:createPerUserQuota");
    assert_eq!(request.header("authorization"), Some(AUTH_HEADER));
    assert_eq!(request.header("accept"), Some("text/event-stream"));
    assert_eq!(request.body["model"], "gemini-3-pro");
    assert_eq!(request.body["store"], false);
    assert_eq!(request.body["stream"], true);
    assert_eq!(request.body["system_instruction"], "Be brief.");
    assert_eq!(request.body["input"][0]["type"], "user_input");
    assert_eq!(request.body["input"][0]["content"][0]["text"], "Read a.txt");
    assert_eq!(request.body["tools"][0]["type"], "function");
    assert_eq!(request.body["tools"][0]["name"], "read");
    server.stop();
}

/// `google-interactions.test.ts` "posts a stateless request with the Bearer token
/// and the host app's User-Agent" and "refuses to send a request without credentials".
#[tokio::test]
async fn thinking_level_is_sent_and_missing_credentials_never_reach_the_server() {
    let server = Server::start(Reply::Sse(vec![json!({
        "event_type": "interaction.completed",
        "interaction": { "id": "i-1", "status": "completed" },
    })]))
    .await;
    let mut thinking = options(Some(AUTH_HEADER));
    thinking.extra.insert(
        maho_ai::api::google_interactions::THINKING_LEVEL_KEY.into(),
        Value::String("high".into()),
    );
    thinking.extra.insert(
        maho_ai::api::google_interactions::TOOL_CHOICE_KEY.into(),
        Value::String("auto".into()),
    );
    let message = result(stream(
        &model(&server.base_url()),
        &context(),
        Some(thinking),
    ))
    .await;
    assert_eq!(message.stop_reason, StopReason::Stop);
    assert_eq!(message.usage.total_tokens, 0);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].body["generation_config"]["thinking_level"],
        "high"
    );
    assert_eq!(
        requests[0].body["generation_config"]["thinking_summaries"],
        "auto"
    );
    assert_eq!(requests[0].body["generation_config"]["tool_choice"], "auto");
    server.stop();

    let server = Server::start(Reply::Sse(Vec::new())).await;
    let message = result(stream(
        &model(&server.base_url()),
        &context(),
        Some(options(None)),
    ))
    .await;
    assert_eq!(message.stop_reason, StopReason::Error);
    assert!(
        message
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("No credentials")),
        "{:?}",
        message.error_message
    );
    assert!(
        server.requests().is_empty(),
        "a request without credentials must not reach the server"
    );
    server.stop();
}

/// The credential check reads the headers the request is sent with: an Authorization that only
/// the model's own `headers` carry is accepted and reaches the server.
#[tokio::test]
async fn a_model_header_authorization_reaches_the_server() {
    let server = Server::start(Reply::Sse(vec![json!({
        "event_type": "interaction.completed",
        "interaction": { "id": "i-1", "status": "completed" },
    })]))
    .await;
    let message = result(stream(
        &model_with_authorization(&server.base_url()),
        &context(),
        Some(options(None)),
    ))
    .await;
    assert_eq!(message.stop_reason, StopReason::Stop);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("authorization"), Some(MODEL_AUTH_HEADER));
    server.stop();
}

/// A request header set to `None` deletes the model's Authorization in the merge, and an empty
/// Authorization carries no credential: neither request reaches the server.
#[tokio::test]
async fn a_deleted_or_empty_authorization_never_reaches_the_server() {
    let server = Server::start(Reply::Sse(Vec::new())).await;
    let deleted = ProviderHeaders::from([("Authorization".to_owned(), None)]);
    for (target, request_headers) in [
        (model_with_authorization(&server.base_url()), deleted),
        (model(&server.base_url()), headers(Some(""))),
    ] {
        let mut request = options(None);
        request.request.headers = Some(request_headers.clone());
        let message = result(stream(&target, &context(), Some(request))).await;
        assert_eq!(
            message.stop_reason,
            StopReason::Error,
            "{request_headers:?}"
        );
        assert!(server.requests().is_empty(), "{request_headers:?}");
    }
    server.stop();
}

/// `google-interactions.test.ts` "replays a Claude tool turn with target effort $expected"
/// (senpi#8812): switching mid tool loop clamps the effort to the target model and never exposes
/// Claude's reasoning as model output.
#[tokio::test]
async fn replays_a_claude_tool_turn_with_the_target_effort() {
    let mut levels = ThinkingLevelMap::new();
    levels.insert(ModelThinkingLevel::Off, None);
    levels.insert(ModelThinkingLevel::Minimal, None);
    levels.insert(ModelThinkingLevel::Low, Some("LOW".into()));
    levels.insert(ModelThinkingLevel::Xhigh, Some("XHIGH".into()));
    levels.insert(ModelThinkingLevel::Max, None);
    for (reasoning, expected) in [(None, "low"), (Some(ThinkingLevel::Max), "xhigh")] {
        let server = Server::start(Reply::Sse(vec![json!({
            "event_type": "interaction.completed",
            "interaction": { "id": "i-1", "status": "completed" },
        })]))
        .await;
        let mut plan_model = model(&server.base_url());
        plan_model.reasoning = true;
        plan_model.thinking_level_map = Some(levels.clone());
        let simple = SimpleStreamOptions {
            stream: options(Some(AUTH_HEADER)),
            reasoning,
            ..Default::default()
        };
        let message = result(stream_simple(
            &plan_model,
            &claude_tool_history(),
            Some(simple),
        ))
        .await;
        assert_eq!(message.stop_reason, StopReason::Stop);
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].body["generation_config"]["thinking_level"], expected,
            "{reasoning:?}"
        );
        assert_eq!(
            requests[0].body["input"],
            json!([
                {"type": "user_input", "content": [{"type": "text", "text": "Read a.txt"}]},
                {"type": "thought", "signature": "skip_thought_signature_validator"},
                {"type": "function_call", "id": "t1", "name": "read", "arguments": {}},
                {"type": "function_result", "call_id": "t1", "name": "read", "result": "file contents"},
            ]),
            "{reasoning:?}"
        );
        server.stop();
    }
}

#[tokio::test]
async fn failed_interaction_retains_the_provider_stop_reason() {
    let server = Server::start(Reply::Sse(vec![json!({
        "event_type": "interaction.completed",
        "interaction": { "id": "i-1", "status": "failed" },
    })]))
    .await;
    let message = result(stream(
        &model(&server.base_url()),
        &context(),
        Some(options(Some(AUTH_HEADER))),
    ))
    .await;
    server.stop();
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(message.raw_stop_reason.as_deref(), Some("failed"));
}

/// `google-interactions.test.ts` "fails a stream that closes before interaction.completed".
#[tokio::test]
async fn a_stream_cut_before_interaction_completed_is_an_error() {
    let server = Server::start(Reply::Sse(vec![json!({
        "event_type": "step.start",
        "index": 0,
        "step": { "type": "model_output" },
    })]))
    .await;
    let message = result(stream(
        &model(&server.base_url()),
        &context(),
        Some(options(Some(AUTH_HEADER))),
    ))
    .await;
    assert_eq!(message.stop_reason, StopReason::Error);
    assert!(
        message
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("before interaction.completed")),
        "{:?}",
        message.error_message
    );
    assert_eq!(server.requests().len(), 1);
    server.stop();
}

const ALLOWANCE_BODY: &str = r#"{"error":{"code":429,"message":"You've reached your monthly Google AI Ultra allowance in third-party apps.","status":"RESOURCE_EXHAUSTED"}}"#;
const PER_MINUTE_MESSAGE: &str =
    "Quota exceeded for quota metric GenerateRequestsPerMinute. Please retry in 5s.";

fn error_case(status: u16, body: Value) -> Reply {
    Reply::Error {
        status,
        headers: Vec::new(),
        body,
    }
}

/// `google-interactions.test.ts` "429 says the monthly shared allowance is used up
/// and is final": an HTTP 429 with a long Retry-After is a final allowance message.
#[tokio::test]
async fn http_429_monthly_allowance_is_final_and_names_the_reset() {
    let server = Server::start(Reply::Error {
        status: 429,
        headers: vec![("retry-after".into(), "864000".into())],
        body: serde_json::from_str(ALLOWANCE_BODY).expect("allowance body"),
    })
    .await;
    let message = result(stream(
        &model(&server.base_url()),
        &context(),
        Some(options(Some(AUTH_HEADER))),
    ))
    .await;
    assert_eq!(message.stop_reason, StopReason::Error);
    let error_message = message.error_message.as_deref().unwrap_or_default();
    assert!(
        error_message.contains(GOOGLE_PLAN_ALLOWANCE_MARKER),
        "{error_message}"
    );
    assert!(
        error_message.contains("Resets in 10d 0h"),
        "{error_message}"
    );
    assert!(!is_retryable_assistant_error(&message), "{error_message}");
    assert_eq!(
        classify_error_message(error_message),
        ErrorMessageClass::NonRetryable
    );
    assert_eq!(server.requests().len(), 1);
    server.stop();
}

/// `google-interactions.test.ts` "429 per-minute limit stays retryable" and
/// 9692631689 "429 per-minute quota metric stays retryable and is not account exhaustion".
#[tokio::test]
async fn http_429_per_minute_limit_stays_retryable() {
    let server = Server::start(error_case(
        429,
        json!({
            "error": {
                "code": 429,
                "message": PER_MINUTE_MESSAGE,
                "status": "RESOURCE_EXHAUSTED",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                    "violations": [{ "quotaId": "GenerateRequestsPerMinute", "quotaValue": "60" }],
                }],
            },
        }),
    ))
    .await;
    let message = result(stream(
        &model(&server.base_url()),
        &context(),
        Some(options(Some(AUTH_HEADER))),
    ))
    .await;
    assert_eq!(message.stop_reason, StopReason::Error);
    let error_message = message.error_message.as_deref().unwrap_or_default();
    assert!(
        error_message.contains(GOOGLE_PLAN_RATE_LIMIT_MARKER),
        "{error_message}"
    );
    assert!(
        error_message.contains(PER_MINUTE_MESSAGE),
        "{error_message}"
    );
    assert!(!error_message.contains(GOOGLE_PLAN_ALLOWANCE_MARKER));
    assert!(is_retryable_assistant_error(&message), "{error_message}");
    assert_eq!(
        classify_error_message(error_message),
        ErrorMessageClass::Retryable
    );
    assert_eq!(server.requests().len(), 1);
    server.stop();
}

/// 9692631689 "classifies a streamed $name error event like the HTTP one":
/// the monthly allowance is final and retry-free, the per-minute limit is
/// retryable, and an expired sign-in asks for `/login`.
#[tokio::test]
async fn streamed_error_events_are_classified_like_http_errors() {
    let model_output = json!({
        "event_type": "step.start",
        "index": 0,
        "step": { "type": "model_output" },
    });
    let cases = [
        (
            json!({
                "code": 429,
                "status": "RESOURCE_EXHAUSTED",
                "message": "You've reached your monthly Google AI Ultra allowance in third-party apps.",
            }),
            GOOGLE_PLAN_ALLOWANCE_MARKER,
            false,
            ErrorMessageClass::NonRetryable,
        ),
        (
            json!({
                "code": 429,
                "status": "RESOURCE_EXHAUSTED",
                "message": PER_MINUTE_MESSAGE,
            }),
            GOOGLE_PLAN_RATE_LIMIT_MARKER,
            true,
            ErrorMessageClass::Retryable,
        ),
        (
            json!({
                "code": 401,
                "status": "UNAUTHENTICATED",
                "message": "Request had invalid authentication credentials.",
            }),
            "Run /login to sign in again",
            false,
            ErrorMessageClass::NonRetryable,
        ),
    ];
    for (error, expected, retryable, class) in cases {
        let server = Server::start(Reply::Sse(vec![
            model_output.clone(),
            json!({ "event_type": "error", "error": error }),
        ]))
        .await;
        let message = result(stream(
            &model(&server.base_url()),
            &context(),
            Some(options(Some(AUTH_HEADER))),
        ))
        .await;
        assert_eq!(message.stop_reason, StopReason::Error);
        let error_message = message.error_message.as_deref().unwrap_or_default();
        assert!(error_message.contains(expected), "{error_message}");
        assert_eq!(
            is_retryable_assistant_error(&message),
            retryable,
            "{error_message}"
        );
        assert_eq!(
            classify_error_message(error_message),
            class,
            "{error_message}"
        );
        assert_eq!(server.requests().len(), 1);
        server.stop();
    }
}

/// A body that sends one frame and then waits for bytes. The test learns from the
/// server that the response head was written (the client is then parked reading
/// the body), aborts the signal, and only releases the held body once the adapter
/// has reported the abort. No sleeps: both waits are bounded signals.
#[tokio::test]
async fn aborting_a_body_waiting_for_bytes_ends_the_stream_as_aborted() {
    let controller = AbortController::new();
    let (head_tx, head_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let server = Server::start_script(Script {
        reply: Reply::Sse(vec![json!({
            "event_type": "step.start",
            "index": 0,
            "step": { "type": "model_output" },
        })]),
        gate: Some(Gate {
            head_written: head_tx,
            release: release_rx,
        }),
    })
    .await;
    let mut request = options(Some(AUTH_HEADER));
    request.request.signal = Some(controller.signal());
    let stream = stream(&model(&server.base_url()), &context(), Some(request));
    let abort = tokio::spawn(async move {
        head_rx.await.expect("server head written");
        controller.abort(Some(AbortReason::new("AbortError", "body-cancel")));
    });
    let message = result(stream).await;
    bounded(abort).await.expect("abort task");
    let _ = release_tx.send(());
    assert_eq!(message.stop_reason, StopReason::Aborted);
    assert_eq!(message.raw_stop_reason, None);
    assert_eq!(server.requests().len(), 1);
    server.stop();
}

/// The terminal event of an aborted stream is `Error { reason: Aborted, .. }`
/// and the emitted error message is the abort, not a stream-truncation error.
/// The abort races the response head to the client, so a `Start` may or may not
/// come first: the test reads up to the terminal event instead of assuming it.
#[tokio::test]
async fn abort_event_carries_the_aborted_reason() {
    let controller = AbortController::new();
    let (head_tx, head_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let server = Server::start_script(Script {
        reply: Reply::Sse(Vec::new()),
        gate: Some(Gate {
            head_written: head_tx,
            release: release_rx,
        }),
    })
    .await;
    let mut request = options(Some(AUTH_HEADER));
    request.request.signal = Some(controller.signal());
    let stream = stream(&model(&server.base_url()), &context(), Some(request));
    let abort = tokio::spawn(async move {
        head_rx.await.expect("server head written");
        controller.abort(Some(AbortReason::new("AbortError", "body-cancel")));
    });
    let event = bounded(async {
        loop {
            let event = stream
                .next()
                .await
                .expect("event")
                .expect("the stream ends with a terminal event");
            if matches!(
                event,
                AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
            ) {
                break event;
            }
        }
    })
    .await;
    bounded(abort).await.expect("abort task");
    release_tx
        .send(())
        .expect("the held body is still waiting for its release");
    match event {
        AssistantMessageEvent::Error { reason, error } => {
            assert_eq!(reason, ErrorReason::Aborted);
            assert_eq!(error.stop_reason, StopReason::Aborted);
            assert!(
                error
                    .error_message
                    .as_deref()
                    .is_some_and(|message| message.contains("Request was aborted")),
                "{:?}",
                error.error_message
            );
        }
        other => panic!("expected an Error event, got {other:?}"),
    }
    server.stop();
}

/// `google-interactions.ts` sends every user block through the text/image helper: an audio block a
/// model declares as input reaches the request as the omitted note instead of being dropped.
#[tokio::test]
async fn audio_input_that_the_transport_cannot_send_becomes_the_omitted_note() {
    let server = Server::start(Reply::Sse(vec![json!({
        "event_type": "interaction.completed",
        "interaction": { "id": "i-1", "status": "completed" },
    })]))
    .await;
    let mut audio_model = model(&server.base_url());
    audio_model.input.push(InputModality::Audio);
    let mut audio_context = context();
    audio_context.messages = vec![Message::User(UserMessage {
        content: UserContent::Blocks(vec![ContentBlock::Audio(AudioContent {
            data: "YQ==".into(),
            mime_type: "audio/wav".into(),
        })]),
        timestamp: 1,
        client_message_id: None,
        client_turn_id: None,
        details: None,
        prompt_cache_breakpoint: None,
    })];
    let message = result(stream(
        &audio_model,
        &audio_context,
        Some(options(Some(AUTH_HEADER))),
    ))
    .await;
    assert_eq!(message.stop_reason, StopReason::Stop);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].body["input"][0]["content"][0],
        json!({"type": "text", "text": "(audio omitted: model does not support audio input)"})
    );
    server.stop();
}
