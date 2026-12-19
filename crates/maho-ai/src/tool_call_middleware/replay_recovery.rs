//! Port of senpi packages/ai/src/tool-call-middleware/replay-recovery.ts.
//!
//! A model switched onto Gemini 3+ reads the historical tool calls its converter replays as prose
//! (`Previously used read (id: toolu_…) with input {...}.`). When it copies such a call back at the
//! end of its answer, that suffix is a real tool invocation the user's next turn would otherwise
//! lose, so this parser turns it into a tool event — and only when the answer stops normally.

use std::sync::LazyLock;

use regex::Regex;

use crate::tool_call_middleware::protocols::anthropic_xml::recovery_stream::RecoveryStreamParser;
use crate::tool_call_middleware::types::{StreamParser, StreamParserEvent};
use crate::types::{Tool, ToolCall};
use crate::utils::validation::validate_tool_arguments;

const MARKER: &str = "[Tool Call: ";
const MAX_LENGTH: usize = 64 * 1024;

/// `[\w.-]` with JavaScript's ASCII-only `\w`, then `(id: …)` up to the line break and the
/// `Arguments:` label. `\w` is written out so a Unicode tool name cannot widen the match.
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[Tool Call: ([A-Za-z0-9_.-]+) \(id: [^\s()\[\]]+\)\]\r?\nArguments:[ \t]*")
        .expect("replay header is a valid fixed regex")
});

/// A copied transcript is ambiguous until a normal stop confirms it is the entire suffix.
pub fn create_replay_recovery_parser(tools: Vec<Tool>) -> Box<dyn RecoveryStreamParser + Send> {
    Box::new(ReplayRecoveryParser {
        tools,
        line_start: true,
        pending: String::new(),
        pending_len: 0,
        next_tool_call_index: 0,
    })
}

struct ReplayRecoveryParser {
    tools: Vec<Tool>,
    line_start: bool,
    pending: String,
    /// `pending.length` in the TS original: UTF-16 code units, tracked so the per-character check
    /// stays constant time.
    pending_len: usize,
    next_tool_call_index: usize,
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
        let mut visible = String::new();
        for character in text_delta.chars() {
            if self.pending_len > 0 || (self.line_start && character == '[') {
                self.pending.push(character);
                self.pending_len += character.len_utf16();
                if self.pending_len > MAX_LENGTH
                    || (self.pending_len <= MARKER.len()
                        && !MARKER.starts_with(self.pending.as_str()))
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
            Vec::new()
        } else {
            vec![StreamParserEvent::Text { text: visible }]
        }
    }

    fn finish(&mut self) -> Vec<StreamParserEvent> {
        let Some(captures) = HEADER.captures(&self.pending) else {
            return self.literal();
        };
        let prefix = captures.get(0).expect("the header matched").as_str();
        let name = captures
            .get(1)
            .expect("the header always captures a name")
            .as_str()
            .to_owned();
        let matches: Vec<&Tool> = self.tools.iter().filter(|tool| tool.name == name).collect();
        let [tool] = matches.as_slice() else {
            return self.literal();
        };
        let json = self.pending[prefix.len()..].trim().to_owned();
        let arguments = match serde_json::from_str::<serde_json::Value>(&json) {
            Ok(serde_json::Value::Object(arguments)) => arguments,
            Ok(_) => return self.literal(),
            Err(_) => return self.literal(),
        };
        // The historical ID belongs to a different execution. Projection allocates a fresh one.
        let id = "replay".to_owned();
        let tool_call = ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
            incomplete: None,
            error_message: None,
            thought_signature: None,
            namespace: None,
        };
        if validate_tool_arguments(tool, &tool_call).is_err() {
            return self.literal();
        }
        let index = self.next_tool_call_index;
        self.next_tool_call_index += 1;
        self.clear_pending();
        vec![
            StreamParserEvent::ToolcallStart {
                index,
                name: name.clone(),
                id: id.clone(),
            },
            StreamParserEvent::ToolcallDelta {
                index,
                arguments_delta: json,
            },
            StreamParserEvent::ToolcallEnd {
                index,
                name,
                id,
                arguments,
                incomplete: false,
                error_message: None,
            },
        ]
    }
}

impl RecoveryStreamParser for ReplayRecoveryParser {
    fn in_arguments(&self) -> bool {
        self.pending_len >= MARKER.len()
    }

    fn interrupt(&mut self) -> Vec<StreamParserEvent> {
        self.line_start = false;
        self.literal()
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
        let mut parser = create_replay_recovery_parser(vec![read_tool()]);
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
            let mut parser = create_replay_recovery_parser(vec![read_tool()]);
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
            let mut parser = create_replay_recovery_parser(vec![read_tool()]);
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
        let mut parser = create_replay_recovery_parser(vec![read_tool()]);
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
        let mut parser = create_replay_recovery_parser(vec![read_tool()]);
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
        let mut parser = create_replay_recovery_parser(vec![todo_tool()]);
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
