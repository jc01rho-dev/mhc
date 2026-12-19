//! Port of senpi packages/ai/test/tool-call-middleware/replay-recovery.test.ts.
//!
//! A model switched onto Gemini 3+ reads the historical tool calls its converter replays as prose.
//! When it copies such a call at the end of its answer, the replay recovery turns that suffix into
//! a tool event — but only on a normal stop, and never for a fenced/inline/truncated example.

use crate::google_fixtures;

use google_fixtures::text_model;
use maho_ai::types::{
    AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream, ContentBlock, DoneReason,
    Model, StopReason, Tool, ToolCall, Usage,
};
use maho_ai::wrap_stream_with_model_recovery;
use serde_json::{Map, Value, json};

const PREFIX: &str = "I will check the file.\n\n";
const READ: &str = "[Tool Call: read (id: toolu_example)]\nArguments: {\n  \"path\": \"a}b\",\n  \"offset\": 1,\n  \"limit\": 5\n}";

fn model(api: &str) -> Model {
    text_model(api, "google", "gemini-4-neon")
}

fn read_tool() -> Tool {
    Tool {
        name: "read".into(),
        description: "Read".into(),
        parameters: json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": { "type": "string" },
                "offset": { "type": "number" },
                "limit": { "type": "number" },
            },
        }),
        output_schema: None,
        freeform: None,
        constrained_sampling: None,
    }
}

fn todo_tool() -> Tool {
    Tool {
        name: "todo".into(),
        description: "Plan".into(),
        parameters: json!({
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
        output_schema: None,
        freeform: None,
        constrained_sampling: None,
    }
}

fn message(content: Vec<ContentBlock>, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        error_cause: None,
        prompt_cache_breakpoint: None,
        prompt_cache_diagnostics: None,
        thinking_level: None,
        provider_diagnostic: None,
        content,
        api: "google-generative-ai".into(),
        provider: "google".into(),
        model: "gemini-4-neon".into(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason,
        stop_details: None,
        deferred: None,
        error_message: None,
        abort_source: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: 0,
        failure_source: None,
        credential_served_recently: None,
        timing: None,
    }
}

/// The TS suite's `NativeStreamHarness`: a mutable producer for the canonical event contract.
struct NativeStreamHarness {
    inner: AssistantMessageEventStream,
    partial: AssistantMessage,
}

impl NativeStreamHarness {
    fn new() -> Self {
        Self {
            inner: AssistantMessageEventStream::assistant(),
            partial: message(vec![], StopReason::Pending),
        }
    }

    fn start(&self) {
        self.inner.push(AssistantMessageEvent::Start {
            partial: self.partial.clone(),
        });
    }

    fn start_text(&mut self) -> usize {
        let index = self.partial.content.len();
        self.partial.content.push(ContentBlock::text(""));
        self.inner.push(AssistantMessageEvent::TextStart {
            content_index: index,
            partial: self.partial.clone(),
        });
        index
    }

    fn text_delta(&mut self, index: usize, delta: &str) {
        let Some(ContentBlock::Text(block)) = self.partial.content.get_mut(index) else {
            panic!("expected a text block at {index}")
        };
        block.text.push_str(delta);
        self.inner.push(AssistantMessageEvent::TextDelta {
            content_index: index,
            delta: delta.into(),
            partial: self.partial.clone(),
        });
    }

    fn end_text(&mut self, index: usize) {
        let Some(ContentBlock::Text(block)) = self.partial.content.get(index) else {
            panic!("expected a text block at {index}")
        };
        let content = block.text.clone();
        self.inner.push(AssistantMessageEvent::TextEnd {
            content_index: index,
            content,
            partial: self.partial.clone(),
        });
    }

    fn end_native(&mut self, tool_call: ToolCall) {
        let index = self.partial.content.len();
        self.partial
            .content
            .push(ContentBlock::ToolCall(tool_call.clone()));
        self.inner.push(AssistantMessageEvent::ToolcallStart {
            content_index: index,
            partial: self.partial.clone(),
        });
        self.inner.push(AssistantMessageEvent::ToolcallDelta {
            content_index: index,
            delta: json!(tool_call.arguments).to_string(),
            partial: self.partial.clone(),
        });
        self.inner.push(AssistantMessageEvent::ToolcallEnd {
            content_index: index,
            tool_call,
            partial: self.partial.clone(),
        });
    }

    fn finish(&self, reason: DoneReason) {
        let stop_reason = match reason {
            DoneReason::Stop => StopReason::Stop,
            DoneReason::Length => StopReason::Length,
            DoneReason::ToolUse => StopReason::ToolUse,
            DoneReason::Deferred => StopReason::Pending,
        };
        let message = message(self.partial.content.clone(), stop_reason);
        self.inner
            .push(AssistantMessageEvent::Done { reason, message });
        self.inner.end(None);
    }
}

struct Outcome {
    events: Vec<AssistantMessageEvent>,
    message: AssistantMessage,
}

impl Outcome {
    fn calls(&self) -> Vec<&ToolCall> {
        self.message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolCall(call) => Some(call),
                _ => None,
            })
            .collect()
    }

    fn text(&self) -> String {
        self.message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn text_deltas(&self) -> String {
        self.events
            .iter()
            .filter_map(|event| match event {
                AssistantMessageEvent::TextDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect()
    }

    fn tool_event_types(&self) -> Vec<&'static str> {
        self.events
            .iter()
            .filter_map(|event| match event {
                AssistantMessageEvent::ToolcallStart { .. } => Some("toolcall_start"),
                AssistantMessageEvent::ToolcallDelta { .. } => Some("toolcall_delta"),
                AssistantMessageEvent::ToolcallEnd { .. } => Some("toolcall_end"),
                _ => None,
            })
            .collect()
    }
}

enum Reason {
    Stop,
    Length,
}

struct RunOptions {
    target: Option<Model>,
    reason: Reason,
    native: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            target: None,
            reason: Reason::Stop,
            native: false,
        }
    }
}

async fn run(text: &str, options: RunOptions) -> Outcome {
    let target = options
        .target
        .unwrap_or_else(|| model("google-generative-ai"));
    let mut source = NativeStreamHarness::new();
    let stream =
        wrap_stream_with_model_recovery(source.inner.clone(), &target, &[read_tool(), todo_tool()]);
    source.start();
    let index = source.start_text();
    for character in text.chars() {
        source.text_delta(index, &character.to_string());
    }
    source.end_text(index);
    if options.native {
        source.end_native(ToolCall {
            id: "native".into(),
            name: "read".into(),
            arguments: json!({ "path": "native" })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            incomplete: None,
            error_message: None,
            thought_signature: None,
            namespace: None,
        });
    }
    let reason = match options.reason {
        Reason::Stop if options.native => DoneReason::ToolUse,
        Reason::Stop => DoneReason::Stop,
        Reason::Length => DoneReason::Length,
    };
    source.finish(reason);

    let mut events = Vec::new();
    let mut message = None;
    while let Ok(Some(event)) = stream.next().await {
        let terminal = match &event {
            AssistantMessageEvent::Done { message: done, .. } => {
                message = Some(done.clone());
                true
            }
            AssistantMessageEvent::Error { error, .. } => {
                message = Some(error.clone());
                true
            }
            _ => false,
        };
        events.push(event);
        if terminal {
            break;
        }
    }
    Outcome {
        events,
        message: message.expect("a terminal event"),
    }
}

fn object(entries: &[(&str, Value)]) -> Map<String, Value> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

#[tokio::test]
async fn recovers_only_the_suffix_across_arbitrary_deltas() {
    for (api, text, name, arguments) in [
        (
            "google-generative-ai",
            format!("{PREFIX}{READ}"),
            "read",
            object(&[
                ("path", json!("a}b")),
                ("offset", json!(1)),
                ("limit", json!(5)),
            ]),
        ),
        (
            "google-vertex",
            format!(
                "{PREFIX}[Tool Call: todo (id: toolu_example)]\nArguments: {{\n  \"op\": \"init\",\n  \"list\": [{{\"phase\":\"check\",\"items\":[\"one\",\"two\"]}}]\n}}"
            ),
            "todo",
            object(&[
                ("op", json!("init")),
                (
                    "list",
                    json!([{ "phase": "check", "items": ["one", "two"] }]),
                ),
            ]),
        ),
    ] {
        let outcome = run(
            &text,
            RunOptions {
                target: Some(model(api)),
                ..RunOptions::default()
            },
        )
        .await;
        assert_eq!(outcome.message.stop_reason, StopReason::ToolUse, "{api}");
        assert_eq!(outcome.text(), PREFIX, "{api}");
        assert_eq!(outcome.text_deltas(), PREFIX, "{api}");
        let calls = outcome.calls();
        assert_eq!(calls.len(), 1, "{api}");
        assert_eq!(calls[0].name, name, "{api}");
        assert_eq!(calls[0].arguments, arguments, "{api}");
        assert_ne!(calls[0].id, "toolu_example", "{api}");
        assert_eq!(
            outcome.tool_event_types(),
            ["toolcall_start", "toolcall_delta", "toolcall_end"],
            "{api}"
        );
        assert!(
            matches!(
                outcome.events.last(),
                Some(AssistantMessageEvent::Done {
                    reason: DoneReason::ToolUse,
                    ..
                })
            ),
            "{api}"
        );
    }
}

#[tokio::test]
async fn recovers_a_standalone_call_with_a_fresh_id_each_time() {
    let first = run(READ, RunOptions::default()).await;
    assert_eq!(first.calls().len(), 1);
    let second = run(READ, RunOptions::default()).await;
    assert_ne!(second.calls()[0].id, first.calls()[0].id);
}

#[tokio::test]
async fn allows_backticks_in_json_strings_and_crlf_delimiters() {
    let outcome = run(
        &READ.replace("a}b", "a`b").replace('\n', "\r\n"),
        RunOptions::default(),
    )
    .await;
    assert_eq!(outcome.calls().len(), 1);
    assert_eq!(
        outcome.calls()[0].arguments.get("path"),
        Some(&json!("a`b"))
    );
}

#[tokio::test]
async fn keeps_examples_and_invalid_calls_literal() {
    let cases = [
        format!("```text\n{READ}\n```"),
        format!("`{READ}`"),
        format!("> {READ}"),
        format!("{READ}\nExplanation"),
        READ[..READ.len() - 1].to_owned(),
        READ.replace("read", "missing"),
        READ.replace("path", "wrong"),
        format!(
            "{}[]",
            READ.split('{')
                .next()
                .expect("a prefix before the arguments")
        ),
        format!("{READ}\n{READ}"),
    ];
    for text in cases {
        let outcome = run(&text, RunOptions::default()).await;
        assert!(outcome.calls().is_empty(), "{text}");
        assert_eq!(outcome.text(), text, "{text}");
    }
}

#[tokio::test]
async fn does_not_promote_a_length_stop_an_opt_out_or_a_duplicate_beside_a_native_call() {
    let length = run(
        READ,
        RunOptions {
            reason: Reason::Length,
            ..RunOptions::default()
        },
    )
    .await;
    assert!(length.calls().is_empty());

    let older = run(
        READ,
        RunOptions {
            target: Some(text_model(
                "google-generative-ai",
                "google",
                "gemini-2.5-pro",
            )),
            ..RunOptions::default()
        },
    )
    .await;
    assert!(older.calls().is_empty());

    let mut opted_out = model("google-generative-ai");
    opted_out.recover_text_tool_calls = Some(false);
    let opt_out = run(
        READ,
        RunOptions {
            target: Some(opted_out),
            ..RunOptions::default()
        },
    )
    .await;
    assert!(opt_out.calls().is_empty());

    let native = run(
        READ,
        RunOptions {
            native: true,
            ..RunOptions::default()
        },
    )
    .await;
    let calls = native.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "native");
}
