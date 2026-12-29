//! Port of senpi packages/ai/src/utils/empty-response-errors.ts.

pub const EMPTY_RESPONSE_ERROR: &str = "Model returned an empty response twice";
pub const EMPTY_TOOL_USE_ERROR: &str = "Model returned tool_use without a tool call twice";
pub const FORWARDED_EMPTY_RESPONSE_ERROR: &str =
    "Model returned an empty response after streaming thinking";
pub const FORWARDED_EMPTY_TOOL_USE_ERROR: &str =
    "Model returned tool_use without a tool call after streaming thinking";

/// A reply is ended after this many empty thinking blocks in a row; the error below names the same number. Real replies
/// had at most 2 in a row (oh-my-openagent#18035).
pub const MAX_EMPTY_THINKING_BLOCKS: usize = 100;
pub const EMPTY_THINKING_RUN_ERROR: &str =
    "The model produced 100 empty thinking blocks in a row, so this reply was stopped.";
