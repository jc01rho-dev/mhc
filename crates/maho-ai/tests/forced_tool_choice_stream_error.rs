//! Port of senpi `packages/ai/test/forced-tool-choice-stream-error.test.ts` (senpi#9386).

use maho_ai::api::{anthropic_messages, openai_completions, openai_responses};
use maho_ai::types::{
    AssistantMessage, Context, Message, Model, ProviderDiagnosticCategory, ProviderRequestOptions,
    StopReason, StreamOptions, Tool, UserContent, UserMessage,
};
use maho_ai::utils::tool_choice_fallback::has_forced_tool_choice_stream_error;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const ADAPTERS: [&str; 3] = [
    "openai-completions",
    "openai-responses",
    "anthropic-messages",
];
const UPSTREAM_ERROR: &str = "The provider failed to complete the request.";

/// How the provider's response ends after its last frame.
enum Ending {
    /// The body ends as HTTP says it should.
    Complete,
    /// The connection closes before the chunked body does.
    Broken,
}

async fn read_request(stream: &mut TcpStream) {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = stream.read(&mut buffer).await.expect("request bytes");
        request.extend_from_slice(&buffer[..read]);
        let Some(head) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
            assert_ne!(read, 0, "the request ends inside its headers");
            continue;
        };
        let length = String::from_utf8_lossy(&request[..head])
            .to_lowercase()
            .lines()
            .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
            .unwrap_or(0_usize);
        if read == 0 || request.len() >= head + 4 + length {
            return;
        }
    }
}

/// Answers one request with `body` as an event stream and returns the base URL.
async fn serve(body: String, ending: Ending) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("connection");
        read_request(&mut stream).await;
        let last_chunk = match ending {
            Ending::Complete => "0\r\n\r\n",
            Ending::Broken => "",
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n{body}\r\n{last_chunk}",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("response");
        stream.shutdown().await.expect("close");
    });
    format!("http://{address}/v1")
}

/// One SSE frame, named by its own `type` as the Responses and Messages APIs do.
fn frame(event: &Value) -> String {
    let name = event["type"]
        .as_str()
        .map_or_else(String::new, |kind| format!("event: {kind}\n"));
    format!("{name}data: {event}\n\n")
}

fn text_frames(api: &str) -> String {
    let events = match api {
        "openai-completions" => vec![json!({
            "id": "chatcmpl-9386",
            "choices": [{"index": 0, "delta": {"content": "Full text answer."}, "finish_reason": null}]
        })],
        "openai-responses" => vec![
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg_1", "role": "assistant", "status": "in_progress", "content": []}}),
            json!({"type": "response.content_part.added", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": ""}}),
            json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "Streamed answer."}),
        ],
        _ => vec![
            json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "gateway", "content": [], "stop_reason": null, "usage": {"input_tokens": 1, "output_tokens": 0}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Streamed answer."}}),
        ],
    };
    events.iter().map(frame).collect()
}

fn error_frame(api: &str, kind: &str, message: &str) -> String {
    frame(&match api {
        "openai-completions" => {
            json!({"error": {"message": message, "type": kind, "param": null, "code": null}})
        }
        "openai-responses" => {
            json!({"type": "response.failed", "response": {"id": "resp_1", "status": "failed", "error": {"code": kind, "message": message}}})
        }
        _ => json!({"type": "error", "error": {"type": kind, "message": message}}),
    })
}

fn forced_choice(api: &str) -> Value {
    match api {
        "openai-completions" => json!({"type": "function", "function": {"name": "todo"}}),
        "openai-responses" => json!({"type": "function", "name": "todo"}),
        _ => json!({"type": "tool", "name": "todo"}),
    }
}

async fn run(api: &str, base_url: &str, tool_choice: Option<Value>) -> AssistantMessage {
    let model: Model = serde_json::from_value(json!({
        "id": "gateway", "name": "Gateway", "api": api, "provider": "opencodex", "baseUrl": base_url,
        "reasoning": false, "input": ["text"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 128_000, "maxTokens": 8_192,
    }))
    .expect("model");
    let context = Context {
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("Write a sentence.".into()),
            timestamp: 1,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })],
        tools: Some(vec![Tool {
            name: "todo".into(),
            description: "Todo".into(),
            parameters: json!({"type": "object", "properties": {"op": {"type": "string"}}, "required": ["op"]}),
            output_schema: None,
            freeform: None,
            constrained_sampling: None,
        }]),
        ..Context::default()
    };
    let mut options = StreamOptions {
        request: ProviderRequestOptions {
            api_key: Some("test".into()),
            max_retries: Some(0),
            ..Default::default()
        },
        ..Default::default()
    };
    let stream = if api == "openai-completions" {
        openai_completions::stream(
            &model,
            &context,
            Some(openai_completions::OpenAiCompletionsOptions {
                stream: options,
                tool_choice,
                ..Default::default()
            }),
        )
    } else {
        if let Some(tool_choice) = tool_choice {
            options.extra.insert("toolChoice".into(), tool_choice);
        }
        match api {
            "openai-responses" => openai_responses::stream(&model, &context, Some(options)),
            _ => anthropic_messages::stream(&model, &context, Some(options)),
        }
    };
    tokio::time::timeout(Duration::from_secs(10), stream.result())
        .await
        .expect("bounded stream")
        .expect("stream result")
}

#[tokio::test]
async fn a_provider_error_after_forced_text_is_marked() {
    for api in ADAPTERS {
        let body = text_frames(api) + &error_frame(api, "upstream_server_error", UPSTREAM_ERROR);
        let base_url = serve(body, Ending::Complete).await;
        let message = run(api, &base_url, Some(forced_choice(api))).await;
        assert_eq!(message.stop_reason, StopReason::Error, "{api}");
        assert!(has_forced_tool_choice_stream_error(&message), "{api}");
    }
}

/// The provider sent no error: the connection failed, so the forced choice is not what broke the stream.
#[tokio::test]
async fn a_connection_that_breaks_after_forced_text_is_a_network_failure() {
    for api in ADAPTERS {
        let base_url = serve(text_frames(api), Ending::Broken).await;
        let message = run(api, &base_url, Some(forced_choice(api))).await;
        assert_eq!(message.stop_reason, StopReason::Error, "{api}");
        assert!(!message.content.is_empty(), "{api}");
        assert!(!has_forced_tool_choice_stream_error(&message), "{api}");
        assert_eq!(
            message
                .provider_diagnostic
                .map(|diagnostic| diagnostic.category),
            Some(ProviderDiagnosticCategory::Network),
            "{api}"
        );
    }
}

#[tokio::test]
async fn a_forced_stream_that_just_ends_is_not_marked() {
    for api in ADAPTERS {
        let base_url = serve(text_frames(api), Ending::Complete).await;
        let message = run(api, &base_url, Some(forced_choice(api))).await;
        assert_eq!(message.stop_reason, StopReason::Error, "{api}");
        assert!(!has_forced_tool_choice_stream_error(&message), "{api}");
    }
}

#[tokio::test]
async fn an_allowed_tools_list_is_a_forced_choice_only_in_required_mode() {
    let api = "openai-responses";
    for (mode, marked) in [("auto", false), ("required", true)] {
        let body = text_frames(api) + &error_frame(api, "upstream_server_error", UPSTREAM_ERROR);
        let base_url = serve(body, Ending::Complete).await;
        let choice = json!({"type": "allowed_tools", "mode": mode, "tools": [{"type": "function", "name": "todo"}]});
        let message = run(api, &base_url, Some(choice)).await;
        assert_eq!(
            has_forced_tool_choice_stream_error(&message),
            marked,
            "{mode}"
        );
    }
}

#[tokio::test]
async fn unforced_tool_call_and_limit_failures_are_not_marked() {
    let api = "openai-completions";
    let failure = || error_frame(api, "server_error", UPSTREAM_ERROR);
    let tool_call = frame(&json!({
        "id": "chatcmpl-9386-tool",
        "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "todo", "arguments": "{}"}}]}, "finish_reason": null}]
    }));
    for (case, body, tool_choice) in [
        ("unforced", text_frames(api) + &failure(), None),
        (
            "tool call",
            tool_call + &failure(),
            Some(forced_choice(api)),
        ),
        (
            "rate limit",
            text_frames(api) + &error_frame(api, "rate_limit_error", "Rate limit exceeded"),
            Some(forced_choice(api)),
        ),
        (
            "usage limit",
            text_frames(api)
                + &error_frame(api, "usage_limit_error", "Monthly usage limit reached"),
            Some(forced_choice(api)),
        ),
        (
            "auth",
            text_frames(api) + &error_frame(api, "authentication_error", "Invalid API key"),
            Some(forced_choice(api)),
        ),
    ] {
        let base_url = serve(body, Ending::Complete).await;
        let message = run(api, &base_url, tool_choice).await;
        assert_eq!(message.stop_reason, StopReason::Error, "{case}");
        assert!(!has_forced_tool_choice_stream_error(&message), "{case}");
    }
}
