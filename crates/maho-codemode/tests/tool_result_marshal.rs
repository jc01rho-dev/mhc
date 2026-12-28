use maho_ai::types::{TextAudience, TextContent};
use maho_codemode::tool::tool_result_marshal::{marshal_tool_result, tool_result_is_error};
use maho_ext_api::{AgentToolResult, ContentBlock, ImageContent};
use serde_json::{Value, json};

fn model_only(text: &str) -> ContentBlock {
    ContentBlock::Text(TextContent {
        text: text.to_owned(),
        audience: Some(TextAudience::Model),
        text_signature: None,
    })
}

#[test]
fn empty_details_and_text_use_compact_shape() {
    let mut result = AgentToolResult::text("first");
    result.content.push(ContentBlock::text("second"));
    assert_eq!(
        marshal_tool_result(&result),
        json!({"text":"first\nsecond"})
    );
}

#[test]
fn images_use_kernel_display_shape() {
    let mut result = AgentToolResult::text("image");
    result.content.push(ContentBlock::Image(ImageContent {
        data: "aGVsbG8=".into(),
        mime_type: "image/png".into(),
    }));
    assert_eq!(
        marshal_tool_result(&result),
        json!({"text":"image", "images":[{"mimeType":"image/png", "dataBase64":"aGVsbG8="}], "hasError":false})
    );
}

#[test]
fn nonempty_details_survive_marshaling() {
    let mut result = AgentToolResult::text("receipt");
    result.details = json!({"task_id":"st_abc"});
    assert_eq!(
        marshal_tool_result(&result),
        json!({"text":"receipt", "details":{"task_id":"st_abc"}, "images":[], "hasError":false})
    );
}

#[test]
fn null_and_array_details_are_not_empty_objects() {
    let mut result = AgentToolResult::text("value");
    for details in [Value::Null, json!([])] {
        result.details = details.clone();
        assert_eq!(marshal_tool_result(&result)["details"], details);
        assert!(marshal_tool_result(&result).get("images").is_some());
    }
}

#[test]
fn error_flag_requires_boolean_true_in_details() {
    let mut result = AgentToolResult::text("error");
    result.is_error = Some(false);
    assert!(!tool_result_is_error(&result));
    result.details = json!({"isError":"true"});
    assert!(!tool_result_is_error(&result));
    result.details = json!({"isError":true});
    assert!(tool_result_is_error(&result));
    assert_eq!(marshal_tool_result(&result)["hasError"], true);
}

#[test]
fn a_top_level_tool_failure_reaches_the_worker_without_details() {
    let mut result = AgentToolResult::text("kill not confirmed");
    result.is_error = Some(true);
    assert!(tool_result_is_error(&result));
    assert_eq!(marshal_tool_result(&result)["hasError"], true);
}

/// senpi#7209: a bash run with no output marshals to empty `.text` for a programmatic caller, while the
/// model-only placeholder still reaches the model through the tool message.
#[test]
fn empty_output_placeholder_marshals_to_empty_text() {
    let result = AgentToolResult {
        content: vec![maho_tools::model_only_text::empty_output_placeholder_block()],
        ..AgentToolResult::text("")
    };
    assert_eq!(marshal_tool_result(&result), json!({"text":""}));
}

/// A command that literally prints `(no output)` as visible text keeps it: only the model-only part is the
/// placeholder (senpi#7209).
#[test]
fn literal_no_output_text_is_not_the_placeholder() {
    let result = AgentToolResult::text("(no output)");
    assert_eq!(marshal_tool_result(&result), json!({"text":"(no output)"}));
}

/// A read's injected AGENTS.md and project rules stay in `.text`: they are model-only but not placeholders, and
/// the cell's text is how they reach the model (senpi#7227).
#[test]
fn model_only_injected_context_stays_in_text() {
    let mut result = AgentToolResult::text("file body");
    result
        .content
        .push(model_only("<nested-agents>sub/AGENTS.md</nested-agents>"));
    result
        .content
        .push(model_only("<project-rules>rule</project-rules>"));
    assert_eq!(
        marshal_tool_result(&result),
        json!({"text":"file body\n<nested-agents>sub/AGENTS.md</nested-agents>\n<project-rules>rule</project-rules>"})
    );
}

/// Visible output and a model-only truncation notice both stay, as upstream marshals them.
#[test]
fn visible_output_and_model_only_notice_both_marshal() {
    let mut result = AgentToolResult::text("line 1\nline 2");
    result.content.push(model_only("[earlier output dropped]"));
    assert_eq!(
        marshal_tool_result(&result),
        json!({"text":"line 1\nline 2\n[earlier output dropped]"})
    );
}
