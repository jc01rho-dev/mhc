use crate::definition::ToolContent;
pub fn model_only_text(text: impl Into<String>) -> ToolContent {
    ToolContent::Text {
        text: text.into(),
        audience: Some("model".into()),
    }
}
pub fn is_model_only_text(part: &ToolContent) -> bool {
    matches!(part, ToolContent::Text { audience: Some(audience), .. } if audience == "model")
}

/// What stands in for a run that printed nothing (senpi#7209): providers need a non-empty block, but it is
/// not output, so a programmatic caller drops it while model-only context and notices stay.
pub const EMPTY_OUTPUT_PLACEHOLDER: &str = "(no output)";

/// senpi `emptyOutputPlaceholder()`: the placeholder part, marked model-only.
pub fn empty_output_placeholder() -> ToolContent {
    model_only_text(EMPTY_OUTPUT_PLACEHOLDER)
}

/// senpi `isEmptyOutputPlaceholder(part)`: only the model-only placeholder, never a command that literally
/// printed `(no output)` as visible text.
pub fn is_empty_output_placeholder(part: &ToolContent) -> bool {
    matches!(part, ToolContent::Text { text, audience: Some(audience) } if audience == "model" && text == EMPTY_OUTPUT_PLACEHOLDER)
}

/// The same test against a [`maho_ai::types::ContentBlock`], the shape a tool result reaches codemode in.
pub fn block_is_empty_output_placeholder(part: &maho_ai::types::ContentBlock) -> bool {
    matches!(
        part,
        maho_ai::types::ContentBlock::Text(text)
            if text.audience == Some(maho_ai::types::TextAudience::Model)
                && text.text == EMPTY_OUTPUT_PLACEHOLDER
    )
}

/// [`empty_output_placeholder`] as the [`maho_ai::types::ContentBlock`] a tool result carries.
pub fn empty_output_placeholder_block() -> maho_ai::types::ContentBlock {
    maho_ai::types::ContentBlock::Text(maho_ai::types::TextContent {
        text: EMPTY_OUTPUT_PLACEHOLDER.to_owned(),
        audience: Some(maho_ai::types::TextAudience::Model),
        text_signature: None,
    })
}
