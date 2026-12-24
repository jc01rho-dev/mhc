//! senpi `todo-model-result.ts`: a todo mutation keeps its full result for history and rendering,
//! and the model receives a compact progress receipt in its place while that text is intact.
use base64::Engine;
use maho_ai::types::{ContentBlock, ToolResultMessage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The text a todo mutation sends the model, bound to the exact result text it stands in for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoReceipt {
    pub source_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_length: Option<usize>,
    pub text: String,
}

fn digest(text: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(text.as_bytes()))
}

pub fn todo_receipt(source: &str, text: String) -> TodoReceipt {
    TodoReceipt {
        source_hash: digest(source),
        source_length: Some(source.encode_utf16().count()),
        text,
    }
}

/// The prefix of `text` spanning exactly `length` UTF-16 code units (JavaScript `slice(0, n)`).
fn utf16_prefix(text: &str, length: usize) -> Option<&str> {
    let mut units = 0usize;
    for (index, character) in text.char_indices() {
        if units == length {
            return Some(&text[..index]);
        }
        if units > length {
            return None;
        }
        units += character.len_utf16();
    }
    (units == length).then_some(text)
}

/// The suffix of `text` after `start` UTF-16 code units (JavaScript `slice(n)`).
fn utf16_suffix(text: &str, start: usize) -> String {
    let mut units = 0usize;
    for (index, character) in text.char_indices() {
        if units >= start {
            return text[index..].to_owned();
        }
        units += character.len_utf16();
    }
    String::new()
}

/// Only project the exact built-in result. Context edits and hook replacements take precedence;
/// a hook suffix appended verbatim after the built-in result is preserved after the receipt.
pub fn project_todo_result(mut message: Value) -> Value {
    let Some(replacement) = value_receipt_replacement(&message) else {
        return message;
    };
    if let Some(first) = message
        .get_mut("content")
        .and_then(Value::as_array_mut)
        .and_then(|blocks| blocks.first_mut())
        .and_then(Value::as_object_mut)
    {
        first.insert("text".to_owned(), Value::String(replacement));
    }
    message
}

/// [`project_todo_result`] over the typed message the live provider request converts.
pub fn project_typed_todo_result(result: &mut ToolResultMessage) {
    if result.tool_name != "todo" || result.is_error {
        return;
    }
    let Some(first) = result.content.first_mut() else {
        return;
    };
    let ContentBlock::Text(block) = first else {
        return;
    };
    let Some(details) = result.details.as_ref() else {
        return;
    };
    if let Some(text) = receipt_replacement(&block.text, details) {
        block.text = text;
    }
}

fn value_receipt_replacement(message: &Value) -> Option<String> {
    if message.get("toolName").and_then(Value::as_str) != Some("todo")
        || message.get("isError").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let content = message.get("content")?.as_array()?;
    let block = content.first()?;
    if block.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    receipt_replacement(block.get("text")?.as_str()?, message.get("details")?)
}

/// The first content block's replacement text when `details` carries a receipt for `text`.
fn receipt_replacement(text: &str, details: &Value) -> Option<String> {
    if matches!(
        details.get("op").and_then(Value::as_str),
        None | Some("" | "view")
    ) {
        return None;
    }
    let receipt = details.get("todoReceipt")?;
    if !receipt.is_object() {
        return None;
    }
    let receipt_text = receipt.get("text")?.as_str()?;
    let source_hash = receipt.get("sourceHash")?.as_str()?;
    if source_hash == digest(text) {
        return Some(receipt_text.to_owned());
    }
    if let Some(source_length) = receipt.get("sourceLength").and_then(Value::as_u64) {
        let source_length = usize::try_from(source_length).ok()?;
        let block_length = text.encode_utf16().count();
        if block_length > source_length
            && let Some(prefix) = utf16_prefix(text, source_length)
            && source_hash == digest(prefix)
        {
            return Some(format!(
                "{receipt_text}{}",
                utf16_suffix(text, source_length)
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message_with_receipt(text: &str, content: Value) -> Value {
        let receipt = todo_receipt(text, "receipt".to_owned());
        json!({
            "role": "toolResult",
            "toolCallId": "call-1",
            "toolName": "todo",
            "content": content,
            "details": {"op": "done", "phases": [], "storage": "session", "todoReceipt": receipt},
            "isError": false,
            "timestamp": 1,
        })
    }

    #[test]
    fn projects_only_an_intact_successful_mutation_result() {
        let message =
            message_with_receipt("full list", json!([{"type": "text", "text": "full list"}]));
        let projected = project_todo_result(message.clone());
        assert_eq!(projected["content"][0]["text"], "receipt");
        assert_eq!(projected["details"], message["details"]);

        let mut edited = message.clone();
        edited["content"][0]["text"] = json!("replacement");
        let mut failed = message.clone();
        failed["isError"] = json!(true);
        let mut viewed = message.clone();
        viewed["details"]["op"] = json!("view");
        let mut other_tool = message.clone();
        other_tool["toolName"] = json!("read");
        let mut empty = message.clone();
        empty["content"] = json!([]);
        for unchanged in [edited, failed, viewed, other_tool, empty] {
            assert_eq!(project_todo_result(unchanged.clone()), unchanged);
        }
    }

    #[test]
    fn preserves_appended_content_blocks() {
        let original = json!([
            {"type": "text", "text": "full list"},
            {"type": "text", "text": "<system-reminder>\nkeep block\n</system-reminder>"}
        ]);
        let message = message_with_receipt("full list", original.clone());
        let projected = project_todo_result(message);
        assert_eq!(projected["content"][0]["text"], "receipt");
        assert_eq!(
            projected["content"][1],
            json!({"type": "text", "text": "<system-reminder>\nkeep block\n</system-reminder>"})
        );
        assert_eq!(projected["content"].as_array().unwrap().len(), 2);

        let mut typed: ToolResultMessage =
            serde_json::from_value(message_with_receipt("full list", original)).unwrap();
        project_typed_todo_result(&mut typed);
        assert_eq!(typed.content.len(), 2);
        let ContentBlock::Text(first) = &typed.content[0] else {
            panic!("first block is text");
        };
        assert_eq!(first.text, "receipt");
        let ContentBlock::Text(second) = &typed.content[1] else {
            panic!("second block is text");
        };
        assert_eq!(
            second.text,
            "<system-reminder>\nkeep block\n</system-reminder>"
        );
    }

    #[test]
    fn preserves_a_hook_suffix_appended_to_the_result_text() {
        let source = "full list";
        let appended = format!("{source}\n<system-reminder>\nkeep\n</system-reminder>");
        let message = message_with_receipt(source, json!([{"type": "text", "text": appended}]));
        let projected = project_todo_result(message.clone());
        assert_eq!(
            projected["content"][0]["text"],
            "receipt\n<system-reminder>\nkeep\n</system-reminder>"
        );

        let mut typed: ToolResultMessage = serde_json::from_value(message).unwrap();
        project_typed_todo_result(&mut typed);
        let ContentBlock::Text(first) = &typed.content[0] else {
            panic!("first block is text");
        };
        assert_eq!(
            first.text,
            "receipt\n<system-reminder>\nkeep\n</system-reminder>"
        );
    }

    #[test]
    fn receipt_source_length_counts_javascript_code_units() {
        let receipt = todo_receipt("a\u{1f600}b", "receipt".to_owned());
        assert_eq!(receipt.source_length, Some(4));
    }
}
