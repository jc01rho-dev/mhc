//! Port of sanitize-openai-chat-completions-payload.ts.
use serde_json::{Map, Value, json};
use std::borrow::Cow;

const SYNTHETIC_OUTPUT: &str = "Tool output unavailable (interrupted before result)";

/// Reads a tool-call field the way it will reach the wire (senpi 11c1a7f1cc). Chat Completions transports hand
/// `before_provider_request` hooks the wire names (`tool_calls`, `tool_call_id`). The Mistral adapter
/// (`mistral-conversations`) hands them its pre-wire payload and renames `toolCalls` and `toolCallId` afterwards
/// (`to_mistral_wire_message`), a present camelCase key replacing the snake_case one. Only that payload spells
/// these fields in camelCase, and the session model cannot tell it apart: compaction can send a session's
/// history to another model.
fn read_tool_field<'a>(
    message: &'a Map<String, Value>,
    snake: &'static str,
    camel: &'static str,
) -> (Option<&'a Value>, &'static str) {
    match message.get(camel) {
        Some(value) => (Some(value), camel),
        None => (message.get(snake), snake),
    }
}

/// One declared call still waiting for its result. Ids can repeat, so each declaration keeps its own slot.
struct PendingToolCall {
    id: String,
    id_key: &'static str,
}

fn tool_calls(message: &Value) -> Option<(&Vec<Value>, &'static str)> {
    let message = message.as_object()?;
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let (calls, key) = read_tool_field(message, "tool_calls", "toolCalls");
    let calls = calls?.as_array()?;
    let all_have_ids = calls.iter().all(|call| {
        call.get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
    });
    let id_key = if key == "toolCalls" {
        "toolCallId"
    } else {
        "tool_call_id"
    };
    all_have_ids.then_some((calls, id_key))
}

fn tool_call_id(message: &Map<String, Value>) -> Option<&str> {
    read_tool_field(message, "tool_call_id", "toolCallId")
        .0
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

fn flush(pending: &mut Vec<PendingToolCall>, messages: &mut Vec<Cow<'_, Value>>) -> bool {
    let changed = !pending.is_empty();
    for PendingToolCall { id, id_key } in pending.drain(..) {
        let mut synthetic = Map::new();
        synthetic.insert("role".to_owned(), json!("tool"));
        synthetic.insert(id_key.to_owned(), Value::String(id));
        synthetic.insert("content".to_owned(), json!(SYNTHETIC_OUTPUT));
        messages.push(Cow::Owned(Value::Object(synthetic)));
    }
    changed
}

pub fn sanitize_openai_chat_completions_payload(payload: &Value) -> Value {
    sanitize_openai_chat_completions_payload_if_changed(payload).unwrap_or_else(|| payload.clone())
}

/// `None` when the payload needs no change, so callers can skip copying it.
pub fn sanitize_openai_chat_completions_payload_if_changed(payload: &Value) -> Option<Value> {
    let messages = payload.get("messages").and_then(Value::as_array)?;
    let mut changed = false;
    let mut sanitized = Vec::new();
    // Declaration order, which is the order synthetic results are emitted in.
    let mut pending: Vec<PendingToolCall> = Vec::new();
    for message in messages {
        if let Some((calls, id_key)) = tool_calls(message) {
            changed |= flush(&mut pending, &mut sanitized);
            sanitized.push(Cow::Borrowed(message));
            for call in calls {
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    pending.push(PendingToolCall {
                        id: id.to_owned(),
                        id_key,
                    });
                }
            }
            continue;
        }
        if let Some(object) = message
            .as_object()
            .filter(|object| object.get("role").and_then(Value::as_str) == Some("tool"))
        {
            let index =
                tool_call_id(object).and_then(|id| pending.iter().position(|call| call.id == id));
            if let Some(index) = index {
                sanitized.push(Cow::Borrowed(message));
                pending.remove(index);
            } else {
                changed = true;
            }
            continue;
        }
        changed |= flush(&mut pending, &mut sanitized);
        sanitized.push(Cow::Borrowed(message));
    }
    changed |= flush(&mut pending, &mut sanitized);
    if !changed {
        return None;
    }
    let mut result = payload.clone();
    result["messages"] = Value::Array(sanitized.into_iter().map(Cow::into_owned).collect());
    Some(result)
}
