use maho_ext_api::{AgentToolResult, ContentBlock};
use serde_json::{Value, json};

pub fn tool_result_is_error(result: &AgentToolResult) -> bool {
    result.is_error == Some(true)
        || result.details.get("isError").and_then(Value::as_bool) == Some(true)
}

pub fn marshal_tool_result(result: &AgentToolResult) -> Value {
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for part in &result.content {
        match part {
            // The empty-output placeholder is not output (senpi#7209). Other model-only parts stay: a read's
            // injected AGENTS.md and project rules are recorded as delivered, and the cell's text is how they
            // reach the model.
            ContentBlock::Text(content)
                if !maho_tools::model_only_text::block_is_empty_output_placeholder(part) =>
            {
                texts.push(content.text.as_str());
            }
            ContentBlock::Image(content) => {
                images.push(json!({"mimeType": content.mime_type, "dataBase64": content.data}))
            }
            ContentBlock::Text(_)
            | ContentBlock::Thinking(_)
            | ContentBlock::Audio(_)
            | ContentBlock::Video(_)
            | ContentBlock::ToolCall(_)
            | ContentBlock::ProviderNative(_) => {}
        }
    }
    let details = match result.details.as_object() {
        Some(object) if object.is_empty() => None,
        _ => Some(&result.details),
    };
    let has_error = tool_result_is_error(result);
    let mut marshalled = json!({"text": texts.join("\n")});
    if !images.is_empty() || details.is_some() || has_error {
        if let Some(details) = details {
            marshalled["details"] = details.clone();
        }
        marshalled["images"] = Value::Array(images);
        marshalled["hasError"] = Value::Bool(has_error);
    }
    marshalled
}
