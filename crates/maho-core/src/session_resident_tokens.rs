//! Port of senpi packages/coding-agent/src/core/session-resident-tokens.ts (senpi#1631).
//!
//! A copy of the messages with a note in place of every resident token whose string is gone, for the
//! request that is sent: the session keeps its tokens, so a string that comes back is used again.

use maho_agent::harness::messages::CustomMessageContent;
use maho_agent::types::{AgentMessage, CustomAgentMessage};
use maho_ai::types::{ContentBlock, Message, UserContent};
use serde_json::{Value, json};

use crate::agent_session::{session_message_from_value, session_message_to_value};
use crate::session_resident_store::{
    RESIDENT_STRING_PREFIX, ResidentStringStore, contains_resident_token,
};

pub const LOST_IMAGE_TEXT: &str = "[An image that was here is no longer available.]";
pub const LOST_TEXT: &str = "[Text that was here is no longer available.]";

fn is_token(text: &str) -> bool {
    text.starts_with(RESIDENT_STRING_PREFIX)
}

fn is_lost(part: &Value, key: &str) -> bool {
    part.get(key).and_then(Value::as_str).is_some_and(is_token)
}

/// `part` without its `signature` when that, or the `body` it proves, is lost.
///
/// DIVERGENCE: senpi leaves out only a lost signature. A long body spills while its short signature stays inline, and
/// a provider refuses that signature over the note, in this request and in every later one.
fn without_unproven_signature(mut part: Value, signature: &str, body: &str) -> Value {
    if (is_lost(&part, signature) || is_lost(&part, body))
        && let Some(object) = part.as_object_mut()
    {
        object.remove(signature);
    }
    part
}

/// A content part whose own string is lost, in a form a provider accepts. A signature proves the exact text a
/// provider wrote, so it is left out, never replaced and never kept over other text; a redacted thinking part is
/// nothing but its signature, so it goes whole.
fn readable_part(part: Value) -> Vec<Value> {
    match part.get("type").and_then(Value::as_str) {
        Some("image") if is_lost(&part, "data") => {
            vec![json!({"type":"text","text":LOST_IMAGE_TEXT})]
        }
        Some("text") => vec![without_unproven_signature(part, "textSignature", "text")],
        Some("thinking") if part.get("redacted") == Some(&Value::Bool(true)) => {
            if is_lost(&part, "thinkingSignature") {
                Vec::new()
            } else {
                vec![part]
            }
        }
        Some("thinking") => vec![without_unproven_signature(
            part,
            "thinkingSignature",
            "thinking",
        )],
        _ => vec![part],
    }
}

fn blocks_hold_token(blocks: &[ContentBlock]) -> bool {
    blocks.iter().any(|block| match block {
        ContentBlock::Text(text) => {
            is_token(&text.text) || text.text_signature.as_deref().is_some_and(is_token)
        }
        ContentBlock::Thinking(thinking) => {
            is_token(&thinking.thinking)
                || thinking.thinking_signature.as_deref().is_some_and(is_token)
        }
        ContentBlock::Image(image) => is_token(&image.data),
        ContentBlock::Audio(audio) => is_token(&audio.data),
        ContentBlock::Video(video) => is_token(&video.data),
        ContentBlock::ToolCall(call) => {
            is_token(&call.id)
                || call.thought_signature.as_deref().is_some_and(is_token)
                || call.error_message.as_deref().is_some_and(is_token)
                || call.arguments.values().any(contains_resident_token)
        }
        ContentBlock::ProviderNative(native) => contains_resident_token(&native.raw),
    })
}

fn user_content_holds_token(content: &UserContent) -> bool {
    match content {
        UserContent::Text(text) => is_token(text),
        UserContent::Blocks(blocks) => blocks_hold_token(blocks),
    }
}

/// Whether `message` holds a resident token where a provider request, or a context handler before it, reads it. Asked
/// of every message of every request, so it reads the typed fields instead of serializing the message.
pub fn holds_resident_token(message: &AgentMessage) -> bool {
    let details_hold =
        |details: &Option<Value>| details.as_ref().is_some_and(contains_resident_token);
    match message {
        AgentMessage::Llm(Message::System(system)) => {
            user_content_holds_token(&system.content)
                || system
                    .sections
                    .values()
                    .flatten()
                    .any(|text| is_token(text))
                || system.tools_added.iter().any(|tool| {
                    is_token(&tool.description) || contains_resident_token(&tool.parameters)
                })
        }
        AgentMessage::Llm(Message::User(user)) => {
            user_content_holds_token(&user.content) || details_hold(&user.details)
        }
        AgentMessage::Llm(Message::Assistant(assistant)) => {
            blocks_hold_token(&assistant.content)
                || assistant.error_message.as_deref().is_some_and(is_token)
        }
        AgentMessage::Llm(Message::ToolResult(result)) => {
            is_token(&result.tool_call_id)
                || blocks_hold_token(&result.content)
                || details_hold(&result.details)
        }
        AgentMessage::Llm(Message::ConfigurationUpdate(update)) => {
            blocks_hold_token(&update.content)
        }
        AgentMessage::Custom(CustomAgentMessage::BashExecution(bash)) => {
            is_token(&bash.command) || is_token(&bash.output)
        }
        AgentMessage::Custom(CustomAgentMessage::Custom(custom)) => {
            let content_holds = match &custom.content {
                CustomMessageContent::Text(text) => is_token(text),
                CustomMessageContent::Blocks(blocks) => blocks_hold_token(blocks),
            };
            content_holds || details_hold(&custom.details)
        }
        AgentMessage::Custom(CustomAgentMessage::BranchSummary(summary)) => {
            is_token(&summary.summary)
        }
        AgentMessage::Custom(CustomAgentMessage::CompactionSummary(summary)) => {
            is_token(&summary.summary) || details_hold(&summary.details)
        }
    }
}

/// Copies of the messages that still hold a resident token, with a note in its place; the others are returned as
/// they are. Only for the request that is sent: the session keeps its tokens, so a string that comes back is used
/// again.
pub fn without_resident_tokens(
    messages: Vec<AgentMessage>,
    store: &ResidentStringStore,
) -> Vec<AgentMessage> {
    messages
        .into_iter()
        .map(|message| {
            let Ok(mut value) = session_message_to_value(&message) else {
                return message;
            };
            let mut changed = false;
            if let Some(content) = value.get("content").and_then(Value::as_array) {
                let parts: Vec<Value> = content.iter().cloned().flat_map(readable_part).collect();
                if parts.len() != content.len() || parts != *content {
                    value["content"] = Value::Array(parts);
                    changed = true;
                }
            }
            let holds_token = contains_resident_token(&value);
            if !changed && !holds_token {
                return message;
            }
            store.replace_tokens(&mut value, LOST_TEXT);
            session_message_from_value(value).unwrap_or(message)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_session::{session_message_from_value, session_message_to_value};

    fn assistant(content: Value) -> AgentMessage {
        session_message_from_value(json!({
            "role": "assistant",
            "content": content,
            "api": "faux",
            "provider": "faux",
            "model": "faux-1",
            "usage": {
                "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 }
            },
            "stopReason": "stop",
            "timestamp": 1
        }))
        .expect("assistant message")
    }

    fn token(id: &str) -> String {
        format!("{RESIDENT_STRING_PREFIX}{id}")
    }

    /// senpi#1631: a lost image becomes a note, a lost signature is left out instead of proving text that
    /// cannot be sent, a redacted thinking block goes whole, and every other lost string becomes a text note.
    #[test]
    fn lost_resident_tokens_become_readable_parts() {
        let store = ResidentStringStore::new(Default::default());
        let message = assistant(json!([
            {"type": "image", "data": token("image"), "mimeType": "image/png"},
            {"type": "text", "text": "visible", "textSignature": token("text-sig")},
            {"type": "thinking", "thinking": "private", "thinkingSignature": token("think-sig")},
            {"type": "thinking", "thinking": "opaque", "thinkingSignature": token("redacted-sig"), "redacted": true},
            {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"}
        ]));
        let out = without_resident_tokens(vec![message], &store);
        let value = session_message_to_value(&out[0]).expect("value");
        let content = value["content"].as_array().expect("content");
        assert_eq!(
            content.len(),
            4,
            "the redacted thinking block was dropped: {content:?}"
        );
        assert_eq!(content[0], json!({"type": "text", "text": LOST_IMAGE_TEXT}));
        assert_eq!(content[1]["text"], "visible");
        assert!(content[1].get("textSignature").is_none());
        assert_eq!(content[2]["thinking"], "private");
        assert!(content[2].get("thinkingSignature").is_none());
        assert_eq!(content[3]["data"], "aGVsbG8=");

        let message = assistant(json!([
            {"type": "text", "text": token("plain")}
        ]));
        let out = without_resident_tokens(vec![message], &store);
        let value = session_message_to_value(&out[0]).expect("value");
        assert_eq!(value["content"][0]["text"], LOST_TEXT);
    }

    /// senpi#1631: no signature is sent over the note that replaces a lost body. A redacted block is nothing but its
    /// signature, so it keeps it.
    #[test]
    fn a_lost_body_takes_the_signature_that_proved_it_along() {
        let store = ResidentStringStore::new(Default::default());
        let message = assistant(json!([
            {"type": "thinking", "thinking": token("thought"), "thinkingSignature": "inline-think-sig"},
            {"type": "text", "text": token("answer"), "textSignature": "inline-text-sig"},
            {"type": "thinking", "thinking": token("opaque"), "thinkingSignature": "redacted-data", "redacted": true},
            {"type": "thinking", "thinking": "kept", "thinkingSignature": "valid"}
        ]));
        let out = without_resident_tokens(vec![message], &store);
        assert_eq!(
            session_message_to_value(&out[0]).expect("value")["content"],
            json!([
                {"type": "thinking", "thinking": LOST_TEXT},
                {"type": "text", "text": LOST_TEXT},
                {"type": "thinking", "thinking": LOST_TEXT, "thinkingSignature": "redacted-data", "redacted": true},
                {"type": "thinking", "thinking": "kept", "thinkingSignature": "valid"}
            ])
        );
    }

    #[test]
    fn a_message_without_resident_tokens_is_returned_as_it_is() {
        let store = ResidentStringStore::new(Default::default());
        let message = assistant(json!([{"type": "text", "text": "kept"}]));
        let expected = session_message_to_value(&message).expect("expected");
        let out = without_resident_tokens(vec![message], &store);
        assert_eq!(session_message_to_value(&out[0]).expect("value"), expected);
    }

    #[test]
    fn every_place_a_provider_reads_answers_for_its_token() {
        let lost = token("gone");
        let messages = [
            json!({"role": "user", "content": lost, "timestamp": 1}),
            json!({"role": "user", "content": [{"type": "image", "data": lost, "mimeType": "image/png"}], "timestamp": 1}),
            json!({"role": "user", "content": "text", "details": {"nested": [lost]}, "timestamp": 1}),
            json!({"role": "toolResult", "toolCallId": "c", "toolName": "t", "content": [{"type": "text", "text": lost}], "isError": false, "timestamp": 1}),
            json!({"role": "toolResult", "toolCallId": "c", "toolName": "t", "content": [], "details": {"output": lost}, "isError": false, "timestamp": 1}),
            json!({"role": "bashExecution", "command": "ls", "output": lost, "cancelled": false, "truncated": false, "timestamp": 1}),
            json!({"role": "custom", "customType": "note", "content": lost, "display": false, "timestamp": 1}),
            json!({"role": "branchSummary", "summary": lost, "fromId": null, "timestamp": 1}),
            json!({"role": "compactionSummary", "summary": lost, "tokensBefore": 1, "timestamp": 1}),
        ]
        .map(|value| session_message_from_value(value).expect("message"));
        let blocks = [
            json!({"type": "text", "text": lost}),
            json!({"type": "text", "text": "text", "textSignature": lost}),
            json!({"type": "thinking", "thinking": lost}),
            json!({"type": "thinking", "thinking": "text", "thinkingSignature": lost}),
            json!({"type": "toolCall", "id": "c", "name": "t", "arguments": {"nested": {"text": lost}}}),
            json!({"type": "toolCall", "id": "c", "name": "t", "arguments": {}, "thoughtSignature": lost}),
            json!({"type": "providerNative", "subtype": "x", "raw": {"content": lost}}),
        ]
        .map(|block| assistant(json!([block])));
        for message in messages.iter().chain(&blocks) {
            assert!(holds_resident_token(message), "{message:?}");
        }
        for clean in [
            session_message_from_value(json!({"role": "user", "content": "text", "timestamp": 1}))
                .expect("message"),
            assistant(json!([{"type": "text", "text": "text"}])),
        ] {
            assert!(!holds_resident_token(&clean), "{clean:?}");
        }
    }
}
