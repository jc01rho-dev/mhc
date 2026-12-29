//! Port of senpi packages/agent/src/empty-thinking-run.ts.

use maho_ai::types::AssistantMessageEvent;
use maho_ai::utils::empty_response_errors::{EMPTY_THINKING_RUN_ERROR, MAX_EMPTY_THINKING_BLOCKS};
use maho_ai::utils::event_stream::StreamError;
use maho_ai::utils::visible_text::has_visible_text;

/// Counts the empty thinking blocks a reply produced in a row. A model that got stuck there made more than 1,300 of
/// them, and nothing else ended such a reply (oh-my-openagent#18035).
#[derive(Default)]
pub(crate) struct EmptyThinkingRun(usize);

impl EmptyThinkingRun {
    /// Fails at the limit.
    pub(crate) fn note(&mut self, event: &AssistantMessageEvent) -> Result<(), StreamError> {
        match event {
            AssistantMessageEvent::ThinkingEnd { content, .. } if !has_visible_text(content) => {
                self.0 += 1;
            }
            AssistantMessageEvent::ThinkingEnd { .. }
            | AssistantMessageEvent::ToolcallStart { .. } => self.0 = 0,
            AssistantMessageEvent::TextDelta { delta, .. } if has_visible_text(delta) => self.0 = 0,
            _ => {}
        }
        if self.0 >= MAX_EMPTY_THINKING_BLOCKS {
            return Err(StreamError::new(EMPTY_THINKING_RUN_ERROR));
        }
        Ok(())
    }
}
