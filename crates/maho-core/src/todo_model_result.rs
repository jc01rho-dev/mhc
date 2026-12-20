//! senpi `todo-model-result.ts`: a todo mutation keeps its full result for history and rendering,
//! and the model receives a compact progress receipt in its place while that text is intact.
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The text a todo mutation sends the model, bound to the exact result text it stands in for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoReceipt {
    pub source_hash: String,
    pub text: String,
}

fn digest(text: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(text.as_bytes()))
}

pub fn todo_receipt(source: &str, text: String) -> TodoReceipt {
    TodoReceipt {
        source_hash: digest(source),
        text,
    }
}

/// Only project the exact built-in result. Context edits and hook replacements take precedence.
pub fn project_todo_result(message: &Value) -> Value {
    match receipt_text(message) {
        Some(text) => {
            let mut projected = message.clone();
            projected["content"][0]["text"] = Value::String(text.to_owned());
            projected
        }
        None => message.clone(),
    }
}

fn receipt_text(message: &Value) -> Option<&str> {
    if message.get("toolName").and_then(Value::as_str) != Some("todo")
        || message.get("isError").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let [block] = message.get("content")?.as_array()?.as_slice() else {
        return None;
    };
    if block.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    let text = block.get("text")?.as_str()?;
    let details = message.get("details")?;
    if matches!(
        details.get("op").and_then(Value::as_str),
        None | Some("" | "view")
    ) {
        return None;
    }
    let receipt = details.get("todoReceipt")?;
    let receipt_text = receipt.get("text")?.as_str()?;
    if receipt.get("sourceHash").and_then(Value::as_str) != Some(digest(text).as_str()) {
        return None;
    }
    Some(receipt_text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn projects_only_an_intact_successful_mutation_result() {
        let receipt = todo_receipt("full list", "receipt".to_owned());
        let message = json!({
            "role": "toolResult",
            "toolCallId": "call-1",
            "toolName": "todo",
            "content": [{"type": "text", "text": "full list"}],
            "details": {"op": "done", "phases": [], "storage": "session", "todoReceipt": receipt},
            "isError": false,
            "timestamp": 1,
        });
        let projected = project_todo_result(&message);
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
        let mut two_blocks = message.clone();
        two_blocks["content"] = json!([
            {"type": "text", "text": "full list"},
            {"type": "text", "text": "more"}
        ]);
        for unchanged in [edited, failed, viewed, other_tool, two_blocks] {
            assert_eq!(project_todo_result(&unchanged), unchanged);
        }
    }
}
