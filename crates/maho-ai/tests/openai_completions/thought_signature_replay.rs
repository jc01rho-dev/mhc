//! senpi#7893: Chat Completions captures and replays Google thought signatures.

use maho_ai::types::{ContentBlock, Message, Model, StopReason};
use serde_json::json;
use std::sync::Arc;

use super::harness::*;

fn proxy_model(id: &str) -> Model {
    model(&[("id", json!(id)), ("provider", json!("proxy"))])
}

fn read_tool() -> maho_ai::types::Tool {
    tool(
        "read",
        json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    )
}

#[tokio::test]
async fn captures_and_replays_chat_completions_google_thought_signatures() {
    let model = proxy_model("proxy-model");
    let first_transport = ScriptedTransport::success([
        chunk(
            json!({"tool_calls": [{
                "index": 0,
                "id": "call_1",
                "type": "function",
                "function": {"name": "read", "arguments": ""},
                "provider_specific_fields": {"thought_signature": "legacy-sig"},
                "extra_content": {"google": {"thought_signature": "Z29vZ2xl"}}
            }]}),
            None,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"path\":\"a.txt\"}"}}]}),
            None,
        ),
        chunk(json!({}), Some("tool_calls")),
    ]);
    let first = finish(&run(
        &model,
        &context(vec![user_message("read a.txt")], Some(vec![read_tool()])),
        options("test"),
        first_transport,
    ))
    .await;
    let ContentBlock::ToolCall(call) = &first.content[0] else {
        panic!("tool call: {:?}", first.content)
    };
    assert_eq!(call.id, "call_1");
    assert_eq!(call.thought_signature.as_deref(), Some("legacy-sig"));
    assert_eq!(
        call.open_ai_completions_google_thought_signature.as_deref(),
        Some("Z29vZ2xl")
    );

    let follow_transport =
        ScriptedTransport::success([chunk(json!({"content": "done"}), Some("stop"))]);
    let follow = finish(&run(
        &model,
        &context(
            vec![
                user_message("read a.txt"),
                Message::Assistant(Arc::new(first.clone())),
                tool_result("call_1", vec![text_block("ok")]),
            ],
            Some(vec![read_tool()]),
        ),
        options("test"),
        follow_transport.clone(),
    ))
    .await;
    assert_eq!(follow.stop_reason, StopReason::Stop);
    let request = follow_transport.last_request();
    let assistant = request
        .messages()
        .iter()
        .find(|message| message["role"] == "assistant")
        .expect("assistant message");
    let replayed = &assistant["tool_calls"][0];
    assert_eq!(
        replayed["provider_specific_fields"],
        json!({"thought_signature": "legacy-sig"})
    );
    assert_eq!(
        replayed["extra_content"],
        json!({"google": {"thought_signature": "Z29vZ2xl"}})
    );

    let other = proxy_model("other-model");
    let other_transport =
        ScriptedTransport::success([chunk(json!({"content": "done"}), Some("stop"))]);
    finish(&run(
        &other,
        &context(
            vec![
                user_message("read a.txt"),
                Message::Assistant(Arc::new(first.clone())),
                tool_result("call_1", vec![text_block("ok")]),
            ],
            Some(vec![read_tool()]),
        ),
        options("test"),
        other_transport.clone(),
    ))
    .await;
    let request = other_transport.last_request();
    let assistant = request
        .messages()
        .iter()
        .find(|message| message["role"] == "assistant")
        .expect("assistant message");
    let replayed = &assistant["tool_calls"][0];
    assert!(replayed.get("provider_specific_fields").is_none());
    assert!(replayed.get("extra_content").is_none());
}

#[tokio::test]
async fn ignores_empty_google_thought_signatures() {
    let model = proxy_model("proxy-model");
    let transport = ScriptedTransport::success([chunk(
        json!({"tool_calls": [{
            "index": 0,
            "id": "call_1",
            "type": "function",
            "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"},
            "extra_content": {"google": {"thought_signature": ""}}
        }]}),
        Some("tool_calls"),
    )]);
    let message = finish(&run(
        &model,
        &context(vec![user_message("read a.txt")], None),
        options("test"),
        transport,
    ))
    .await;
    let ContentBlock::ToolCall(call) = &message.content[0] else {
        panic!("tool call: {:?}", message.content)
    };
    assert_eq!(call.thought_signature, None);
    assert_eq!(call.open_ai_completions_google_thought_signature, None);
}
