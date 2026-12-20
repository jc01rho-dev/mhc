//! Port of senpi packages/ai/src/utils/replay-header.ts.

use std::sync::LazyLock;

use regex::Regex;

use crate::tool_call_middleware::recovery_code_mask::create_recovery_code_mask;
use crate::types::{AssistantMessage, ContentBlock, TextContent};

// Old unsigned-history rendering (#8575). Only the output parser may promote a call.
pub const REPLAY_MARKER: &str = "[Tool Call: ";

/// A saved action header at a line start, through its `Arguments:` label.
pub static REPLAY_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\[Tool Call: ([A-Za-z0-9_.-]+) \(id: ([^\s()\[\]]+)\)\]\r?\nArguments:[ \t]*")
        .expect("replay header is a valid fixed regex")
});

/// Keep the input for context, but do not present a saved text-only turn as an executed action.
pub fn describe_replay_text(text: &str) -> String {
    if !text.contains(REPLAY_MARKER) {
        return text.to_owned();
    }
    let mut mask = create_recovery_code_mask();
    let mut segments = mask.feed(text, None);
    segments.extend(mask.finish());
    segments
        .into_iter()
        .map(|part| {
            if part.scan {
                REPLAY_HEADER
                    .replace_all(&part.text, "The ${1} call did not run. Proposed input: ")
                    .into_owned()
            } else {
                part.text
            }
        })
        .collect()
}

pub fn describe_replay_history(message: &AssistantMessage) -> AssistantMessage {
    if !message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text(text) if text.text.contains(REPLAY_MARKER)))
    {
        return message.clone();
    }
    let mut described = message.clone();
    described.content = message
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => {
                let rewritten = describe_replay_text(&text.text);
                // A signature describes the original bytes, not the rewritten note.
                if rewritten == text.text {
                    block.clone()
                } else {
                    ContentBlock::Text(TextContent {
                        text: rewritten,
                        ..TextContent::default()
                    })
                }
            }
            other => other.clone(),
        })
        .collect();
    described
}
