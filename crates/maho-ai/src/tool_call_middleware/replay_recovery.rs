//! Port of senpi packages/ai/src/tool-call-middleware/replay-recovery.ts.
//!
//! A model switched onto Gemini 3+ reads the historical tool calls its converter replays as prose
//! (`Previously used read (id: toolu_…) with input {...}.`). When it copies such a call back at the
//! end of its answer, that suffix is a real tool invocation the user's next turn would otherwise
//! lose, so this parser turns it into a tool event — and only when the answer stops normally.

use std::collections::HashSet;

use crate::tool_call_middleware::protocols::anthropic_xml::recovery_stream::RecoveryStreamParser;
use crate::tool_call_middleware::types::{StreamParser, StreamParserEvent};
use crate::types::{ContentBlock, Message, Tool, ToolCall, UserContent};
use crate::utils::replay_header::{
    REPLAY_HEADER, REPLAY_MARKER, replay_call_key, replay_call_keys,
};
use crate::utils::validation::validate_tool_arguments;

const MAX_LENGTH: usize = 64 * 1024;

fn split_batch(text: &str) -> Vec<&str> {
    let needle = "\n[Tool Call: ";
    let mut parts = Vec::new();
    let mut start = 0;
    for (index, _) in text.match_indices(needle) {
        parts.push(&text[start..index]);
        start = index + 1;
    }
    parts.push(&text[start..]);
    parts
}

fn collect_text_block_keys(keys: &mut HashSet<String>, blocks: &[ContentBlock]) {
    for block in blocks {
        if let ContentBlock::Text(text) = block {
            keys.extend(replay_call_keys(&text.text));
        }
    }
}

fn collect_user_content_keys(keys: &mut HashSet<String>, content: &UserContent) {
    match content {
        UserContent::Text(text) => keys.extend(replay_call_keys(text)),
        UserContent::Blocks(blocks) => collect_text_block_keys(keys, blocks),
    }
}

/// Headers the request itself showed the model as text: a document, a tool result or a user message.
/// Repeating one is a quotation of that source, not a request to act (#8682).
pub fn quoted_replay_calls(history: &[Message]) -> HashSet<String> {
    let mut keys = HashSet::new();
    for message in history {
        match message {
            Message::System(system) => collect_user_content_keys(&mut keys, &system.content),
            Message::User(user) => collect_user_content_keys(&mut keys, &user.content),
            Message::Assistant(assistant) => collect_text_block_keys(&mut keys, &assistant.content),
            Message::ToolResult(result) => collect_text_block_keys(&mut keys, &result.content),
            Message::ConfigurationUpdate(update) => {
                collect_text_block_keys(&mut keys, &update.content);
            }
        }
    }
    keys
}

/// A raw line break cannot occur inside a JSON string. Validate the entire batch before emitting any call.
fn parse_batch(
    text: &str,
    tools: &[Tool],
    quoted: &HashSet<String>,
) -> Option<Vec<StreamParserEvent>> {
    let mut events = Vec::new();
    let mut ids: HashSet<String> = HashSet::new();
    for part in split_batch(text) {
        let captures = REPLAY_HEADER.captures(part)?;
        let matched = captures.get(0)?;
        if matched.start() != 0 {
            return None;
        }
        let prefix = matched.as_str();
        let name = captures.get(1)?.as_str().to_owned();
        let source_id = captures.get(2)?.as_str().to_owned();
        let matches: Vec<&Tool> = tools.iter().filter(|tool| tool.name == name).collect();
        let [tool] = matches.as_slice() else {
            return None;
        };
        if ids.contains(&source_id) || quoted.contains(&replay_call_key(&name, &source_id)) {
            return None;
        }
        let index = ids.len();
        ids.insert(source_id);
        let json = part[prefix.len()..].trim().to_owned();
        let id = "replay".to_owned();
        let serde_json::Value::Object(arguments) =
            serde_json::from_str::<serde_json::Value>(&json).ok()?
        else {
            return None;
        };
        let tool_call = ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
            incomplete: None,
            error_message: None,
            thought_signature: None,
            namespace: None,
            open_ai_completions_google_thought_signature: None,
        };
        if validate_tool_arguments(tool, &tool_call).is_err() {
            return None;
        }
        events.push(StreamParserEvent::ToolcallStart {
            index,
            name: name.clone(),
            id: id.clone(),
        });
        events.push(StreamParserEvent::ToolcallDelta {
            index,
            arguments_delta: json,
        });
        events.push(StreamParserEvent::ToolcallEnd {
            index,
            name,
            id,
            arguments,
            incomplete: false,
            error_message: None,
        });
    }
    Some(events)
}

/// Hold only a possible line-start suffix. Never feed its JSON through a second tool grammar.
pub fn create_replay_recovery_parser(
    tools: Vec<Tool>,
    quoted: HashSet<String>,
    primary: Option<Box<dyn RecoveryStreamParser + Send>>,
) -> Box<dyn RecoveryStreamParser + Send> {
    Box::new(ReplayRecoveryParser {
        tools,
        quoted,
        primary,
        line_start: true,
        pending: String::new(),
        pending_len: 0,
        primary_call: false,
        overflowed: false,
    })
}

struct ReplayRecoveryParser {
    tools: Vec<Tool>,
    quoted: HashSet<String>,
    primary: Option<Box<dyn RecoveryStreamParser + Send>>,
    line_start: bool,
    pending: String,
    /// `pending.length` in the TS original: UTF-16 code units, tracked so the per-character check
    /// stays constant time.
    pending_len: usize,
    primary_call: bool,
    overflowed: bool,
}

impl ReplayRecoveryParser {
    fn literal(&mut self) -> Vec<StreamParserEvent> {
        let text = std::mem::take(&mut self.pending);
        self.pending_len = 0;
        if text.is_empty() {
            Vec::new()
        } else {
            vec![StreamParserEvent::Text { text }]
        }
    }

    fn clear_pending(&mut self) {
        self.pending.clear();
        self.pending_len = 0;
    }
}

impl StreamParser for ReplayRecoveryParser {
    fn feed(&mut self, text_delta: &str) -> Vec<StreamParserEvent> {
        if self.overflowed {
            return vec![StreamParserEvent::Text {
                text: text_delta.to_owned(),
            }];
        }
        if self.primary_call
            && let Some(primary) = self.primary.as_mut()
        {
            return primary.feed(text_delta);
        }
        let mut visible = String::new();
        for character in text_delta.chars() {
            if self.overflowed {
                visible.push(character);
                continue;
            }
            if self.pending_len > 0 || (self.line_start && character == '[') {
                self.pending.push(character);
                self.pending_len += character.len_utf16();
                if self.pending_len > MAX_LENGTH {
                    // No suffix of an oversized batch may execute on its own.
                    self.overflowed = true;
                    visible.push_str(&self.pending);
                    self.clear_pending();
                }
                if self.pending_len <= REPLAY_MARKER.len()
                    && !REPLAY_MARKER.starts_with(self.pending.as_str())
                {
                    visible.push_str(&self.pending);
                    self.clear_pending();
                }
            } else {
                visible.push(character);
            }
            self.line_start = character == '\n';
        }
        if visible.is_empty() {
            return Vec::new();
        }
        if self.overflowed {
            return vec![StreamParserEvent::Text { text: visible }];
        }
        let Some(primary) = self.primary.as_mut() else {
            return vec![StreamParserEvent::Text { text: visible }];
        };
        let events = primary.feed(&visible);
        self.primary_call = events
            .iter()
            .any(|event| matches!(event, StreamParserEvent::ToolcallStart { .. }));
        events
    }

    fn finish(&mut self) -> Vec<StreamParserEvent> {
        let mut events = match self.primary.as_mut() {
            Some(primary) => primary.finish(),
            None => Vec::new(),
        };
        if self.pending.is_empty() {
            return events;
        }
        let recovered = if !self.primary_call
            && !events
                .iter()
                .any(|event| !matches!(event, StreamParserEvent::Text { .. }))
        {
            parse_batch(&self.pending, &self.tools, &self.quoted)
        } else {
            None
        };
        match recovered {
            Some(recovered) => events.extend(recovered),
            None => {
                let literal = self.literal();
                events.extend(literal);
            }
        }
        events
    }
}

impl RecoveryStreamParser for ReplayRecoveryParser {
    fn in_arguments(&self) -> bool {
        self.pending_len >= REPLAY_MARKER.len()
    }

    fn interrupt(&mut self) -> Vec<StreamParserEvent> {
        self.line_start = false;
        let mut events = match self.primary.as_mut() {
            Some(primary) => primary.interrupt(),
            None => Vec::new(),
        };
        let literal = self.literal();
        events.extend(literal);
        events
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tool(name: &str, parameters: serde_json::Value) -> Tool {
        Tool {
            name: name.into(),
            description: "d".into(),
            parameters,
            output_schema: None,
            freeform: None,
            constrained_sampling: None,
        }
    }

    fn read_tool() -> Tool {
        tool(
            "read",
            json!({
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string" },
                    "offset": { "type": "number" },
                    "limit": { "type": "number" },
                },
            }),
        )
    }

    fn todo_tool() -> Tool {
        tool(
            "todo",
            json!({
                "type": "object",
                "required": ["op", "list"],
                "properties": {
                    "op": { "const": "init" },
                    "list": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["phase", "items"],
                            "properties": {
                                "phase": { "type": "string" },
                                "items": { "type": "array", "items": { "type": "string" } },
                            },
                        },
                    },
                },
            }),
        )
    }

    fn parser(tools: Vec<Tool>) -> Box<dyn RecoveryStreamParser + Send> {
        create_replay_recovery_parser(tools, HashSet::new(), None)
    }

    fn feed_all(parser: &mut dyn RecoveryStreamParser, text: &str) -> Vec<StreamParserEvent> {
        let mut events = Vec::new();
        for character in text.chars() {
            events.extend(parser.feed(&character.to_string()));
        }
        events
    }

    fn text_of(events: &[StreamParserEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                StreamParserEvent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn recovers_a_complete_suffix_and_keeps_the_prose_before_it() {
        let text = "I will check the file.\n\n[Tool Call: read (id: toolu_example)]\nArguments: {\n  \"path\": \"a}b\",\n  \"offset\": 1,\n  \"limit\": 5\n}";
        let mut parser = parser(vec![read_tool()]);
        let mut events = feed_all(parser.as_mut(), text);
        events.extend(parser.finish());
        assert_eq!(text_of(&events), "I will check the file.\n\n");
        // `feed_all` feeds one character at a time, so the prose arrives as one text event per
        // character; locate the tool events by type instead of by position.
        let (index, name) = events
            .iter()
            .find_map(|event| match event {
                StreamParserEvent::ToolcallStart { index, name, .. } => Some((index, name)),
                _ => None,
            })
            .expect("a tool call start");
        assert_eq!(*index, 0);
        assert_eq!(name, "read");
        let arguments_delta = events
            .iter()
            .find_map(|event| match event {
                StreamParserEvent::ToolcallDelta {
                    arguments_delta, ..
                } => Some(arguments_delta),
                _ => None,
            })
            .expect("a tool call delta");
        assert_eq!(
            arguments_delta,
            "{\n  \"path\": \"a}b\",\n  \"offset\": 1,\n  \"limit\": 5\n}"
        );
        let arguments = events
            .iter()
            .find_map(|event| match event {
                StreamParserEvent::ToolcallEnd { arguments, .. } => Some(arguments),
                _ => None,
            })
            .expect("a tool call end");
        assert_eq!(
            arguments,
            &json!({ "path": "a}b", "offset": 1, "limit": 5 })
                .as_object()
                .cloned()
                .expect("an object")
        );
    }

    #[test]
    fn recovers_a_standalone_call_and_allows_backticks_and_crlf() {
        for text in [
            "[Tool Call: read (id: toolu_example)]\nArguments: {\"path\": \"a}b\"}",
            "[Tool Call: read (id: toolu_example)]\r\nArguments: {\"path\": \"a`b\"}",
        ] {
            let mut parser = parser(vec![read_tool()]);
            let mut events = feed_all(parser.as_mut(), text);
            events.extend(parser.finish());
            assert_eq!(text_of(&events), "", "{text}");
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, StreamParserEvent::ToolcallStart { .. }))
                    .count(),
                1,
                "{text}"
            );
        }
    }

    #[test]
    fn keeps_examples_and_invalid_calls_literal() {
        let read = "[Tool Call: read (id: toolu_example)]\nArguments: {\"path\": \"a}b\"}";
        let cases = [
            format!("```text\n{read}\n```"),
            format!("`{read}`"),
            format!("> {read}"),
            format!("{read}\nExplanation"),
            read[..read.len() - 1].to_owned(),
            read.replace("read", "missing"),
            read.replace("path", "wrong"),
            format!("{}{}", read.split('{').next().expect("a prefix"), "[]"),
            format!("{read}\n{read}"),
        ];
        for text in cases {
            let mut parser = parser(vec![read_tool()]);
            let mut events = feed_all(parser.as_mut(), &text);
            events.extend(parser.finish());
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, StreamParserEvent::ToolcallStart { .. })),
                "{text}"
            );
            assert_eq!(text_of(&events), text);
        }
    }

    #[test]
    fn interrupt_flushes_the_copied_call_as_text() {
        let text = "[Tool Call: read (id: toolu_example)]\nArguments: {\"path\": \"a}b\"}";
        let mut parser = parser(vec![read_tool()]);
        let mut events = feed_all(parser.as_mut(), text);
        events.extend(parser.interrupt());
        events.extend(parser.finish());
        assert_eq!(text_of(&events), text);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StreamParserEvent::ToolcallStart { .. }))
        );
    }

    #[test]
    fn in_arguments_turns_on_once_the_marker_is_pending() {
        let mut parser = parser(vec![read_tool()]);
        assert!(!parser.in_arguments());
        parser.feed("[Tool Call");
        assert!(!parser.in_arguments());
        parser.feed(": ");
        assert!(parser.in_arguments());
        parser.interrupt();
        assert!(!parser.in_arguments());
    }

    #[test]
    fn recovers_a_nested_argument_object_for_an_active_tool() {
        let text = "[Tool Call: todo (id: toolu_example)]\nArguments: {\n  \"op\": \"init\",\n  \"list\": [{\"phase\":\"check\",\"items\":[\"one\",\"two\"]}]\n}";
        let mut parser = parser(vec![todo_tool()]);
        let mut events = feed_all(parser.as_mut(), text);
        events.extend(parser.finish());
        let StreamParserEvent::ToolcallEnd { arguments, .. } = events
            .iter()
            .find(|event| matches!(event, StreamParserEvent::ToolcallEnd { .. }))
            .expect("a tool call end")
        else {
            panic!("expected a tool call end")
        };
        assert_eq!(
            arguments,
            &json!({ "op": "init", "list": [{ "phase": "check", "items": ["one", "two"] }] })
                .as_object()
                .cloned()
                .expect("an object")
        );
    }
}
