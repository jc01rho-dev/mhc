//! Port of senpi packages/coding-agent/src/core/session-resident-tokens.ts (senpi#1631).
//!
//! A copy of the messages with a note in place of every resident token whose string is gone, for the
//! request that is sent: the session keeps its tokens, so a string that comes back is used again.

use maho_agent::types::AgentMessage;
use serde_json::{Value, json};

use crate::agent_session::{session_message_from_value, session_message_to_value};
use crate::session_resident_store::{
    RESIDENT_STRING_PREFIX, ResidentStringStore, contains_resident_token,
};

pub const LOST_IMAGE_TEXT: &str = "[An image that was here is no longer available.]";
pub const LOST_TEXT: &str = "[Text that was here is no longer available.]";

fn is_lost(part: &Value, key: &str) -> bool {
    part.get(key)
        .and_then(Value::as_str)
        .is_some_and(|text| text.starts_with(RESIDENT_STRING_PREFIX))
}

fn without_key(part: &Value, key: &str) -> Value {
    let mut rest = part.clone();
    if let Some(object) = rest.as_object_mut() {
        object.remove(key);
    }
    rest
}

/// A content part whose own string is lost, in a form a provider accepts. A signature proves the exact text a
/// provider wrote, so it is left out, never replaced; a redacted thinking part is nothing but its signature, so it
/// goes whole.
fn readable_part(part: Value) -> Vec<Value> {
    match part.get("type").and_then(Value::as_str) {
        Some("image") => {
            if is_lost(&part, "data") {
                vec![json!({"type":"text","text":LOST_IMAGE_TEXT})]
            } else {
                vec![part]
            }
        }
        Some("text") => {
            if is_lost(&part, "textSignature") {
                vec![without_key(&part, "textSignature")]
            } else {
                vec![part]
            }
        }
        Some("thinking") => {
            if !is_lost(&part, "thinkingSignature") {
                return vec![part];
            }
            if part.get("redacted") == Some(&Value::Bool(true)) {
                Vec::new()
            } else {
                vec![without_key(&part, "thinkingSignature")]
            }
        }
        _ => vec![part],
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

    #[test]
    fn a_message_without_resident_tokens_is_returned_as_it_is() {
        let store = ResidentStringStore::new(Default::default());
        let message = assistant(json!([{"type": "text", "text": "kept"}]));
        let expected = session_message_to_value(&message).expect("expected");
        let out = without_resident_tokens(vec![message], &store);
        assert_eq!(session_message_to_value(&out[0]).expect("value"), expected);
    }
}
