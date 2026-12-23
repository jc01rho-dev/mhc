//! Recursive-free JSON and streaming output redaction for tool dispatch results
//! (senpi `core/tool-dispatch/identity-output.ts`, senpi#7528).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use maho_machine_ops::{
    IDENTITY_MASK, IdentityOutputStream, is_private_field, is_secret_bytes, redact_identity_text,
};
use maho_tools::definition::{ToolContent, ToolError, ToolResult, ToolUpdateCallback};
use serde_json::{Map, Value};

use super::offload::BoxError;

fn is_secret_json_value(value: &Value) -> bool {
    match value {
        Value::String(text) => is_secret_bytes(text),
        Value::Array(items) => {
            items.len() == 32
                && items
                    .iter()
                    .all(|item| item.as_u64().is_some_and(|n| n < 256))
        }
        _ => false,
    }
}

fn is_human_record(map: &Map<String, Value>) -> bool {
    let kind_ok = map.get("kind").and_then(Value::as_str) == Some("human");
    let v_ok = map.get("v").is_some_and(|v| {
        v.as_u64() == Some(1) || v.as_f64().is_some_and(|f| (f - 1.0).abs() == 0.0)
    });
    kind_ok && v_ok
}

enum StackFrame {
    Object {
        human: bool,
        path: String,
        entries: std::vec::IntoIter<(String, Value)>,
        out: Map<String, Value>,
        pending_key: Option<String>,
    },
    Array {
        path: String,
        entries: std::vec::IntoIter<Value>,
        out: Vec<Value>,
        index: usize,
    },
}

fn open_frame(value: Value, path: String) -> StackFrame {
    match value {
        Value::Object(map) => {
            let human = is_human_record(&map);
            let len = map.len();
            StackFrame::Object {
                human,
                path,
                entries: map.into_iter().collect::<Vec<_>>().into_iter(),
                out: Map::with_capacity(len),
                pending_key: None,
            }
        }
        Value::Array(items) => {
            let len = items.len();
            StackFrame::Array {
                path,
                entries: items.into_iter(),
                out: Vec::with_capacity(len),
                index: 0,
            }
        }
        _ => unreachable!("open_frame only accepts Object or Array"),
    }
}

/// Depth-first traversal with an explicit stack so deeply nested JSON never overflows the stack.
fn sanitize_value(
    root: Value,
    filter: &mut dyn FnMut(&str, &str, &str) -> String,
    names: &mut dyn FnMut(&str, &str) -> String,
) -> Value {
    match root {
        Value::String(text) => return Value::String(filter(&text, "", "")),
        Value::Object(_) | Value::Array(_) => {}
        other => return other,
    }
    let mut stack = vec![open_frame(root, String::new())];
    loop {
        let descended: Option<(Value, String)> = match stack.last_mut() {
            Some(StackFrame::Object {
                human,
                path,
                entries,
                out,
                pending_key,
            }) => {
                let mut next_child = None;
                for (key, child) in entries.by_ref() {
                    let sensitive = (is_private_field(&key) && is_secret_json_value(&child))
                        || (*human
                            && matches!(key.as_str(), "secretKey" | "sealedKey")
                            && child.is_string());
                    if sensitive {
                        out.insert(key, Value::String(IDENTITY_MASK.to_owned()));
                    } else {
                        match child {
                            Value::String(text) => {
                                let child_path = names(path, &key);
                                let cleaned = filter(&text, &child_path, &key);
                                out.insert(key, Value::String(cleaned));
                            }
                            Value::Object(_) | Value::Array(_) => {
                                let child_path = names(path, &key);
                                *pending_key = Some(key);
                                next_child = Some((child, child_path));
                                break;
                            }
                            other => {
                                out.insert(key, other);
                            }
                        }
                    }
                }
                next_child
            }
            Some(StackFrame::Array {
                path,
                entries,
                out,
                index,
            }) => {
                let mut next_child = None;
                for child in entries.by_ref() {
                    let key = index.to_string();
                    *index += 1;
                    match child {
                        Value::String(text) => {
                            let child_path = names(path, &key);
                            let cleaned = filter(&text, &child_path, &key);
                            out.push(Value::String(cleaned));
                        }
                        Value::Object(_) | Value::Array(_) => {
                            let child_path = names(path, &key);
                            next_child = Some((child, child_path));
                            break;
                        }
                        other => {
                            out.push(other);
                        }
                    }
                }
                next_child
            }
            None => unreachable!("stack is non-empty"),
        };
        if let Some((child, child_path)) = descended {
            stack.push(open_frame(child, child_path));
            continue;
        }
        let finished = match stack.pop() {
            Some(StackFrame::Object { out, .. }) => Value::Object(out),
            Some(StackFrame::Array { out, .. }) => Value::Array(out),
            None => unreachable!("stack is non-empty"),
        };
        match stack.last_mut() {
            Some(StackFrame::Object {
                out, pending_key, ..
            }) => {
                if let Some(key) = pending_key.take() {
                    out.insert(key, finished);
                }
            }
            Some(StackFrame::Array { out, .. }) => {
                out.push(finished);
            }
            None => return finished,
        }
    }
}

pub fn redact_identity_value(value: Value) -> Value {
    sanitize_value(
        value,
        &mut |text, _, _| redact_identity_text(text),
        &mut |_, _| String::new(),
    )
}

pub fn redact_identity_tool_result(mut result: ToolResult) -> ToolResult {
    for block in &mut result.content {
        if let ToolContent::Text { text, .. } = block {
            *text = redact_identity_text(text);
        }
    }
    result.details = result.details.map(redact_identity_value);
    result.structured_content = result.structured_content.map(redact_identity_value);
    result
}

pub fn redact_identity_error(error: BoxError) -> BoxError {
    let original = error.to_string();
    let cleaned = redact_identity_text(&original);
    if cleaned == original {
        return error;
    }
    BoxError::from(ToolError::Message(cleaned))
}

struct StreamBlock {
    stream: IdentityOutputStream,
    previous: String,
    output: String,
}

fn is_stream_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "text" | "stdout" | "stderr" | "output" | "message" | "details"
    )
}

/// Stateful per-tool-call filter for incremental or cumulative tool progress frames.
#[derive(Default)]
pub struct IdentityUpdateFilter {
    blocks: HashMap<String, StreamBlock>,
    interned: HashMap<String, String>,
}

impl IdentityUpdateFilter {
    pub fn new() -> Self {
        Self::default()
    }

    fn intern(&mut self, parent: &str, key: &str) -> String {
        let step = format!("{parent}\0{key}");
        if let Some(name) = self.interned.get(&step) {
            return name.clone();
        }
        let name = format!("#{}", self.interned.len());
        self.interned.insert(step, name.clone());
        name
    }

    fn filter_text(&mut self, text: &str, path: &str, key: &str) -> String {
        if !self.blocks.contains_key(path) && !is_stream_key(key) && !text.contains('{') {
            return redact_identity_text(text);
        }
        let state = self
            .blocks
            .entry(path.to_owned())
            .or_insert_with(|| StreamBlock {
                stream: IdentityOutputStream::new(),
                previous: String::new(),
                output: String::new(),
            });
        let snapshot = text.starts_with(&state.previous);
        let delta = if snapshot {
            &text[state.previous.len()..]
        } else {
            text
        };
        let part = state.stream.push(delta);
        state.previous.clear();
        state.previous.push_str(text);
        if snapshot {
            state.output.push_str(&part);
        } else {
            state.output = part;
        }
        state.output.clone()
    }

    pub fn filter_result(&mut self, mut frame: ToolResult) -> ToolResult {
        for (index, block) in frame.content.iter_mut().enumerate() {
            if let ToolContent::Text { text, .. } = block {
                let parent = self.intern("content", &index.to_string());
                let path = self.intern(&parent, "text");
                *text = self.filter_text(text, &path, "text");
            }
        }
        if let Some(details) = frame.details.take() {
            let root = self.intern("", "details");
            frame.details = Some(self.filter_value(details, &root));
        }
        if let Some(structured) = frame.structured_content.take() {
            let root = self.intern("", "structured_content");
            frame.structured_content = Some(self.filter_value(structured, &root));
        }
        frame
    }

    fn filter_value(&mut self, value: Value, root_prefix: &str) -> Value {
        let prefix = root_prefix.to_owned();
        let mut interned = std::mem::take(&mut self.interned);
        let mut blocks = std::mem::take(&mut self.blocks);
        let mut make_name = |parent: &str, key: &str| -> String {
            let base = if parent.is_empty() {
                prefix.as_str()
            } else {
                parent
            };
            let step = format!("{base}\0{key}");
            if let Some(name) = interned.get(&step) {
                return name.clone();
            }
            let name = format!("#{}", interned.len());
            interned.insert(step, name.clone());
            name
        };
        let mut run_filter = |text: &str, path: &str, key: &str| -> String {
            if !blocks.contains_key(path) && !is_stream_key(key) && !text.contains('{') {
                return redact_identity_text(text);
            }
            let state = blocks
                .entry(path.to_owned())
                .or_insert_with(|| StreamBlock {
                    stream: IdentityOutputStream::new(),
                    previous: String::new(),
                    output: String::new(),
                });
            let snapshot = text.starts_with(&state.previous);
            let delta = if snapshot {
                &text[state.previous.len()..]
            } else {
                text
            };
            let part = state.stream.push(delta);
            state.previous.clear();
            state.previous.push_str(text);
            if snapshot {
                state.output.push_str(&part);
            } else {
                state.output = part;
            }
            state.output.clone()
        };
        let out = sanitize_value(value, &mut run_filter, &mut make_name);
        self.interned = interned;
        self.blocks = blocks;
        out
    }
}

pub fn wrap_update_callback(update: Option<ToolUpdateCallback>) -> Option<ToolUpdateCallback> {
    let inner = update?;
    let filter = Arc::new(Mutex::new(IdentityUpdateFilter::new()));
    Some(Arc::new(move |frame| {
        let filtered = filter
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .filter_result(frame);
        inner(filtered)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn filters_prefixed_tokens_and_limits_human_record_masking_to_its_own_object() {
        let token = format!("tvk1:{}", "A".repeat(60));
        let age = format!("AGE-SECRET-KEY-1{}", "Q".repeat(58));
        let human = json!({
            "secretKey": "fixture-password",
            "sealedKey": "fixture-box",
            "kind": "human",
            "v": 1
        });
        let other = json!({
            "secretKey": "fixture-password",
            "sealedKey": "fixture-box",
            "kind": "machine",
            "v": 1
        });
        let clean = redact_identity_value(json!({
            "human": human,
            "other": other,
            "text": format!("note {token} {age} end")
        }));
        assert_eq!(clean["human"]["secretKey"], IDENTITY_MASK);
        assert_eq!(clean["human"]["sealedKey"], IDENTITY_MASK);
        assert_eq!(clean["other"]["secretKey"], "fixture-password");
        assert_eq!(clean["text"], "note [REDACTED] [REDACTED] end");
    }

    #[test]
    fn keeps_public_fields_ids_and_non_secret_lengths_intact() {
        let token = "a".repeat(43);
        let value = json!({
            "ek": token,
            "sk": token,
            "signing": "f".repeat(40),
            "sealing": "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
            "pairs": [["signing", token]]
        });
        let clean = redact_identity_value(value.clone());
        assert_eq!(clean, value);
    }

    #[test]
    fn masks_accepted_numeric_array_and_binary_encoding_lengths() {
        let b64_32 = format!("{}=", "A".repeat(43));
        let b64u_32 = "A".repeat(43);
        let hex_32 = "a".repeat(64);
        let b64_48 = "B".repeat(64);
        let arr_32: Vec<u8> = (0..32).collect();
        for name in [
            "signing",
            "SEALING",
            "signingPrivateKey",
            "sealing_private_key",
        ] {
            for secret in [
                json!(b64_32),
                json!(b64u_32),
                json!(hex_32),
                json!(b64_48),
                json!(arr_32),
            ] {
                let clean = redact_identity_value(json!({ name: secret }));
                assert_eq!(clean[name], IDENTITY_MASK, "name={name}");
            }
            for other in [
                json!("a".repeat(42)),
                json!("b".repeat(45)),
                json!([1, 2, 3]),
            ] {
                let clean = redact_identity_value(json!({ name: other.clone() }));
                assert_eq!(clean[name], other, "name={name}");
            }
        }
    }

    #[test]
    fn update_filter_streams_open_json_rows_incrementally() {
        let mut filter = IdentityUpdateFilter::new();
        let mut text = String::from(r#"{"rows":["#);
        for i in 0..50 {
            text.push_str(&format!(r#"{{"id":{i},"name":"row {i}"}},"#));
            let frame = filter.filter_result(ToolResult::text(text.clone()));
            let ToolContent::Text { text: actual, .. } = &frame.content[0] else {
                panic!("expected text");
            };
            assert_eq!(actual, &text);
        }
    }
}
