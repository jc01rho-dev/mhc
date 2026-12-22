//! Port of senpi packages/ai/test/tool-call-middleware/quoted-replay-transcript.test.ts.

use crate::google_fixtures;

use google_fixtures::{assistant, text, text_model, tool_call, tool_result, user_text};
use maho_ai::types::{
    AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream, ContentBlock, DoneReason,
    Message, Model, StopReason, Tool, ToolCall, Usage,
};
use maho_ai::wrap_stream_with_model_recovery;
use serde_json::json;

const QUOTED: &str = "[Tool Call: read (id: toolu_doc)]\nArguments: {\"path\":\"secret.txt\"}";

fn read_tool() -> Tool {
    Tool {
        name: "read".into(),
        description: "Read".into(),
        parameters: json!({
            "type": "object",
            "required": ["path"],
            "properties": { "path": { "type": "string" } },
        }),
        output_schema: None,
        freeform: None,
        constrained_sampling: None,
    }
}

fn claude_model() -> Model {
    text_model("anthropic-messages", "anthropic", "claude-sonnet-4-5")
}

fn gemini_model() -> Model {
    text_model("google-generative-ai", "google", "gemini-4-neon")
}

fn read_notes() -> ContentBlock {
    tool_call("toolu_notes", "read", json!({ "path": "notes.md" }))
}

fn read_by(target: &Model) -> Message {
    assistant(target, vec![read_notes()], StopReason::ToolUse)
}

fn history() -> Vec<Message> {
    vec![
        user_text("Read notes.md and show me how it ends"),
        read_by(&claude_model()),
        tool_result(
            "toolu_notes",
            "read",
            vec![text(&format!(
                "# Session log\n\nThe agent then ran:\n{QUOTED}\n"
            ))],
            false,
        ),
    ]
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

async fn collect_events(stream: AssistantMessageEventStream) -> Vec<AssistantMessageEvent> {
    let mut events = Vec::new();
    while let Ok(Some(event)) = stream.next().await {
        events.push(event);
    }
    events
}

fn text_from(message: &AssistantMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

struct Outcome {
    message: AssistantMessage,
    executions: usize,
    calls: Vec<ToolCall>,
    streamed: String,
}

async fn run(target: &Model, history: &[Message], text: &str) -> Outcome {
    let mut source = NativeStreamHarness::new();
    let stream = wrap_stream_with_model_recovery(
        source.inner.clone(),
        target,
        &[read_tool()],
        Some(history),
    );
    source.start();
    let index = source.start_text();
    for character in text.chars() {
        source.text_delta(index, &character.to_string());
    }
    source.end_text(index);
    source.finish(DoneReason::Stop);
    let events = collect_events(stream.clone()).await;
    let message = stream.result().await.expect("a result");
    let executions = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                AssistantMessageEvent::ToolcallStart { .. }
                    | AssistantMessageEvent::ToolcallDelta { .. }
                    | AssistantMessageEvent::ToolcallEnd { .. }
            )
        })
        .count();
    let calls: Vec<ToolCall> = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolCall(call) => Some(call.clone()),
            _ => None,
        })
        .collect();
    let streamed: String = events
        .iter()
        .filter_map(|event| match event {
            AssistantMessageEvent::TextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    Outcome {
        message,
        executions,
        calls,
        streamed,
    }
}

#[tokio::test]
async fn keeps_every_quotation_literal_on_the_same_model_and_after_a_model_switch() {
    let claude = claude_model();
    let gemini = gemini_model();
    let history = history();
    let quotations = [
        format!("The document ends with:\n\n{QUOTED}"),
        QUOTED.to_owned(),
        format!("The document ends with:\n\n```text\n{QUOTED}\n```"),
    ];
    for target in [&claude, &gemini] {
        for text in &quotations {
            let outcome = run(target, &history, text).await;
            assert_eq!(outcome.executions, 0);
            assert!(outcome.calls.is_empty());
            assert_eq!(outcome.message.stop_reason, StopReason::Stop);
            assert_eq!(text_from(&outcome.message), text.as_str());
            assert_eq!(outcome.streamed, text.as_str());
        }
    }
}

#[tokio::test]
async fn still_runs_a_copied_request_after_a_model_switch() {
    let gemini = gemini_model();
    let history = history();
    let request =
        "I will read it.\n\n[Tool Call: read (id: toolu_notes)]\nArguments: {\"path\":\"next.md\"}";
    let outcome = run(&gemini, &history, request).await;
    assert_eq!(outcome.calls.len(), 1);
    assert_eq!(outcome.calls[0].name, "read");
    assert_eq!(
        outcome.calls[0].arguments.get("path"),
        Some(&json!("next.md"))
    );
    assert_eq!(outcome.executions, 3);
    assert_eq!(outcome.message.stop_reason, StopReason::ToolUse);
    assert_eq!(outcome.streamed, "I will read it.\n\n");
}
