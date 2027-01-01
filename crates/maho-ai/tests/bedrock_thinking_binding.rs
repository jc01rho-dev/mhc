//! Signed thinking on Bedrock (senpi#9829): binding controls, retry and recovery.

use crate::replay_misc::load_case;
use base64::Engine as _;
use maho_ai::api::bedrock_converse_stream;
use maho_ai::models_generated::MODELS;
use maho_ai::types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Context, Message, Model, ProviderEnv,
    StopReason, StreamOptions, UserContent, UserMessage,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const BETA: &str = "thinking-binding-controls-2026-08-01";
const MISMATCH: &str = "messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation. Remove the block, or set `thinking.block_binding.prefix_mismatch_behavior` to \"drop_block\".";

struct Reply {
    status: u16,
    error_type: Option<&'static str>,
    body: Vec<u8>,
}

struct Server {
    address: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
}

fn answered() -> Reply {
    let spec = load_case("ai-replay-bedrock-basic");
    let encoded = spec["fixture"]["bodyBase64"].as_str().expect("body");
    let body = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .expect("base64");
    Reply {
        status: 200,
        error_type: None,
        body,
    }
}

fn refused(message: &str) -> Reply {
    Reply {
        status: 400,
        error_type: Some("ValidationException"),
        body: json!({ "message": message }).to_string().into_bytes(),
    }
}

impl Server {
    async fn start(replies: Vec<Reply>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let address = listener.local_addr().expect("address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let replies = Arc::new(Mutex::new(replies.into_iter()));
        let router =
            axum::Router::new().fallback(axum::routing::post(move |body: axum::body::Bytes| {
                let captured = Arc::clone(&captured);
                let replies = Arc::clone(&replies);
                async move {
                    captured
                        .lock()
                        .expect("requests")
                        .push(serde_json::from_slice(&body).expect("json body"));
                    let reply = replies
                        .lock()
                        .expect("replies")
                        .next()
                        .expect("a scripted reply for every request");
                    let mut builder = axum::http::Response::builder()
                        .status(reply.status)
                        .header("content-type", "application/vnd.amazon.eventstream");
                    if let Some(error_type) = reply.error_type {
                        builder = builder.header("x-amzn-errortype", error_type);
                    }
                    builder
                        .body(axum::body::Body::from(reply.body))
                        .expect("reply")
                }
            }));
        tokio::spawn(async move {
            axum::serve(listener, router).await.expect("server");
        });
        Self { address, requests }
    }

    fn model(&self, id: &str) -> Model {
        let mut model = MODELS
            .get("amazon-bedrock")
            .expect("bedrock catalog")
            .values()
            .find(|model| model.id == id)
            .expect("a bedrock row")
            .clone();
        model.base_url = format!("http://{}", self.address);
        model
    }

    fn bodies(&self) -> Vec<Value> {
        self.requests.lock().expect("requests").clone()
    }
}

fn adaptive(server: &Server) -> Model {
    server.model("global.anthropic.claude-opus-4-8")
}

fn budgeted(server: &Server) -> Model {
    server.model("global.anthropic.claude-haiku-4-5-20251001-v1:0")
}

fn user(text: &str, timestamp: i64) -> Message {
    Message::User(UserMessage {
        content: UserContent::Text(text.into()),
        timestamp,
        client_message_id: None,
        client_turn_id: None,
        details: None,
        prompt_cache_breakpoint: None,
    })
}

fn reply(model: &Model, content: Value, stop_reason: &str) -> Message {
    let message: AssistantMessage = serde_json::from_value(json!({
        "role": "assistant",
        "content": content,
        "api": model.api,
        "provider": model.provider,
        "model": model.id,
        "usage": {
            "input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 2,
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 }
        },
        "stopReason": stop_reason,
        "timestamp": 2
    }))
    .expect("assistant message");
    Message::Assistant(Arc::new(message))
}

fn thinking_and_answer() -> Value {
    json!([
        { "type": "thinking", "thinking": "a thought", "thinkingSignature": "c2lnbmF0dXJl" },
        { "type": "text", "text": "an answer" }
    ])
}

async fn ask(
    _server: &Server,
    model: &Model,
    messages: Vec<Message>,
    session: Option<&str>,
) -> AssistantMessage {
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
    options.session_id = session.map(str::to_owned);
    options.extra.insert("reasoning".into(), json!("high"));
    options.cache_retention = Some(maho_ai::types::CacheRetention::None);
    let context = Context {
        messages,
        ..Context::default()
    };
    let stream = bedrock_converse_stream::stream(model, &context, Some(options));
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

fn default_messages(model: &Model) -> Vec<Message> {
    vec![
        user("a question", 1),
        reply(model, thinking_and_answer(), "stop"),
        user("again", 3),
    ]
}

fn fields(body: &Value) -> &Value {
    &body["additionalModelRequestFields"]
}

fn replayed(body: &Value) -> bool {
    body["messages"].to_string().contains("reasoningContent")
}

#[tokio::test]
async fn asks_claude_to_drop_a_block_bound_to_another_conversation() {
    for pick in [adaptive as fn(&Server) -> Model, budgeted] {
        let server = Server::start(vec![answered()]).await;
        let model = pick(&server);
        let result = ask(&server, &model, default_messages(&model), None).await;
        assert_eq!(result.stop_reason, StopReason::Stop);
        let bodies = server.bodies();
        assert!(replayed(&bodies[0]));
        assert_eq!(
            fields(&bodies[0])["thinking"]["block_binding"],
            json!({ "prefix_mismatch_behavior": "drop_block" })
        );
        assert!(
            fields(&bodies[0])["anthropic_beta"]
                .as_array()
                .is_some_and(|betas| betas.iter().any(|beta| beta == BETA))
        );
    }
}

#[tokio::test]
async fn keeps_the_other_beta_of_a_budget_based_model() {
    let server = Server::start(vec![answered()]).await;
    let model = budgeted(&server);
    ask(&server, &model, default_messages(&model), None).await;
    assert_eq!(
        fields(&server.bodies()[0])["anthropic_beta"],
        json!(["interleaved-thinking-2025-05-14", BETA])
    );
}

#[tokio::test]
async fn sends_neither_setting_nor_beta_without_signed_thinking() {
    let server = Server::start(vec![answered()]).await;
    let model = adaptive(&server);
    ask(&server, &model, vec![user("a question", 1)], None).await;
    let body = &server.bodies()[0];
    assert!(fields(body)["thinking"].get("block_binding").is_none());
    assert!(fields(body).get("anthropic_beta").is_none());
}

#[tokio::test]
async fn goes_on_without_old_thinking_when_refused_and_remembers_it() {
    let server = Server::start(vec![refused(MISMATCH), answered(), answered()]).await;
    let model = adaptive(&server);
    let result = ask(&server, &model, default_messages(&model), Some("session-1")).await;
    assert_eq!(result.stop_reason, StopReason::Stop);
    assert_eq!(server.bodies().len(), 2);
    assert!(!replayed(&server.bodies()[1]));
    assert!(
        server.bodies()[1]["messages"]
            .to_string()
            .contains("an answer")
    );
    assert!(
        result
            .diagnostics
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|diagnostic| diagnostic.kind == "anthropic_thinking_binding_recovery")
    );
    ask(&server, &model, default_messages(&model), Some("session-1")).await;
    assert_eq!(server.bodies().len(), 3);
    assert!(!replayed(&server.bodies()[2]));
}

#[tokio::test]
async fn goes_on_without_the_setting_where_it_is_not_known() {
    let server = Server::start(vec![
        refused("thinking.block_binding: Extra inputs are not permitted"),
        answered(),
    ])
    .await;
    let model = adaptive(&server);
    let result = ask(&server, &model, default_messages(&model), Some("session-2")).await;
    assert_eq!(result.stop_reason, StopReason::Stop);
    let bodies = server.bodies();
    assert!(
        fields(&bodies[1])["thinking"]
            .get("block_binding")
            .is_none()
    );
    assert!(fields(&bodies[1]).get("anthropic_beta").is_none());
    assert!(replayed(&bodies[1]));
}

#[tokio::test]
async fn reports_a_refusal_that_nothing_is_left_to_remove_for_after_one_retry() {
    let server = Server::start(vec![refused(MISMATCH), refused(MISMATCH)]).await;
    let model = adaptive(&server);
    let result = ask(&server, &model, default_messages(&model), None).await;
    assert_eq!(result.stop_reason, StopReason::Error);
    assert!(
        result
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("bound to a different conversation"))
    );
    assert_eq!(server.bodies().len(), 2);
}

#[tokio::test]
async fn keeps_a_running_tool_call_after_the_retry() {
    for (pick, thinking_type) in [
        (adaptive as fn(&Server) -> Model, Some("adaptive")),
        (budgeted, None),
    ] {
        let server = Server::start(vec![refused(MISMATCH), answered()]).await;
        let model = pick(&server);
        let messages = vec![
            user("a question", 1),
            reply(
                &model,
                json!([
                    { "type": "thinking", "thinking": "a thought", "thinkingSignature": "c2lnbmF0dXJl" },
                    { "type": "toolCall", "id": "call_1", "name": "look", "arguments": {} }
                ]),
                "toolUse",
            ),
            Message::ToolResult(maho_ai::types::ToolResultMessage {
                nested_calls: None,
                tool_call_id: "call_1".into(),
                tool_name: "look".into(),
                content: vec![ContentBlock::text("an answer")],
                details: None,
                usage: None,
                added_tool_names: None,
                is_error: false,
                timestamp: 3,
            }),
        ];
        let result = ask(&server, &model, messages, None).await;
        assert_eq!(result.stop_reason, StopReason::Stop);
        let bodies = server.bodies();
        assert!(bodies[1]["messages"].to_string().contains("call_1"));
        assert!(!replayed(&bodies[1]));
        assert_eq!(
            fields(&bodies[1])["thinking"]["type"].as_str(),
            thinking_type
        );
    }
}

#[tokio::test]
async fn drops_reasoning_for_a_tool_turn_that_lost_its_thinking_before_a_text_block() {
    let server = Server::start(vec![refused(MISMATCH), answered()]).await;
    let model = budgeted(&server);
    let messages = vec![
        user("a question", 1),
        reply(
            &model,
            json!([
                { "type": "thinking", "thinking": "a thought", "thinkingSignature": "c2lnbmF0dXJl" },
                { "type": "text", "text": "Let me look that up." },
                { "type": "toolCall", "id": "call_1", "name": "look", "arguments": {} }
            ]),
            "toolUse",
        ),
        Message::ToolResult(maho_ai::types::ToolResultMessage {
            nested_calls: None,
            tool_call_id: "call_1".into(),
            tool_name: "look".into(),
            content: vec![ContentBlock::text("an answer")],
            details: None,
            usage: None,
            added_tool_names: None,
            is_error: false,
            timestamp: 3,
        }),
    ];
    let result = ask(&server, &model, messages, None).await;
    assert_eq!(result.stop_reason, StopReason::Stop);
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[1]["messages"].to_string().contains("call_1"));
    assert!(
        bodies[1]["messages"]
            .to_string()
            .contains("Let me look that up.")
    );
    assert!(!replayed(&bodies[1]));
    assert!(bodies[1].get("additionalModelRequestFields").is_none());
}

#[tokio::test]
async fn sends_no_binding_controls_when_the_replayed_thinking_is_another_models() {
    let server = Server::start(vec![answered()]).await;
    let target = adaptive(&server);
    let source = budgeted(&server);
    let messages = vec![
        user("a question", 1),
        reply(&source, thinking_and_answer(), "stop"),
        user("again", 3),
    ];
    let result = ask(&server, &target, messages, None).await;
    assert_eq!(result.stop_reason, StopReason::Stop);
    let body = &server.bodies()[0];
    assert!(!replayed(body));
    assert!(fields(body)["thinking"].get("block_binding").is_none());
    assert!(fields(body).get("anthropic_beta").is_none());
}
