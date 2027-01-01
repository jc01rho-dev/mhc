//! `runners/message-text.ts`: how the engine reads the text of a parent's message to its child.

/// How the engine reads the text of a prompt, in-process and over RPC.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MessageTextOptions {
    /// `false`: a leading `/` neither runs a command nor expands a saved prompt.
    pub expand_prompt_templates: Option<bool>,
    /// A leading `/name` that names nothing goes to the model instead of being refused.
    pub unknown_command_as_text: bool,
}

/// A parent's message to its child is text for the model: it never runs a command of the child's own session, such as
/// `/goal pause`. These are the prompt options that say so, or `None` for a text the engine cannot take for a
/// command: it looks for one only when the first character is `/`. Skills (`/skill:name`, `$name`) stay expanded. A
/// task's first prompt is not a message and keeps the engine's defaults.
pub fn slash_text_options(text: &str) -> Option<MessageTextOptions> {
    if !text.starts_with('/') {
        return None;
    }
    if text.starts_with("/skill:") {
        Some(MessageTextOptions {
            expand_prompt_templates: None,
            unknown_command_as_text: true,
        })
    } else {
        Some(MessageTextOptions {
            expand_prompt_templates: Some(false),
            unknown_command_as_text: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_leading_slash_asks_for_text_options() {
        assert_eq!(slash_text_options("plain text"), None);
        assert_eq!(slash_text_options(" /goal pause"), None);
    }

    #[test]
    fn a_slash_message_keeps_templates_off_and_a_skill_stays_expanded() {
        assert_eq!(
            slash_text_options("/goal pause"),
            Some(MessageTextOptions {
                expand_prompt_templates: Some(false),
                unknown_command_as_text: false,
            })
        );
        assert_eq!(
            slash_text_options("/skill:ulw-loop"),
            Some(MessageTextOptions {
                expand_prompt_templates: None,
                unknown_command_as_text: true,
            })
        );
    }
}
