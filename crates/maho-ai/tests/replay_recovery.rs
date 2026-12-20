//! Port of senpi packages/ai/test/tool-call-middleware/replay-recovery.test.ts.
//!
//! A model switched onto Gemini 3+ reads the historical tool calls its converter replays as prose.
//! When it copies such a call at the end of its answer, the replay recovery turns that suffix into
//! a tool event — but only on a normal stop, and never for a fenced/inline/truncated example.

use crate::google_fixtures;

use google_fixtures::{assistant, text, text_model, tool_call};
use maho_ai::types::{
    AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream, ContentBlock, DoneReason,
    ErrorReason, Model, ProviderNativeContent, StopReason, TextContent, Tool, ToolCall, Usage,
};
use maho_ai::wrap_stream_with_model_recovery;
use serde_json::{Map, Value, json};

const PREFIX: &str = "I will check the file.\n\n";
const READ: &str = "[Tool Call: read (id: toolu_example)]\nArguments: {\n  \"path\": \"a}b\",\n  \"offset\": 1,\n  \"limit\": 5\n}";

fn model(api: &str) -> Model {
    text_model(api, "google", "gemini-4-neon")
}

fn claude_model() -> Model {
    text_model("anthropic-messages", "anthropic", "claude-sonnet-4-5")
}

fn fixture_message_model() -> Model {
    text_model("anthropic-messages", "anthropic", "claude-test")
}

fn responses_model() -> Model {
    let mut target = model("google-generative-ai");
    target.api = "openai-responses".into();
    target.id = "gpt-5".into();
    target.compat = None;
    target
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

fn default_tools() -> Vec<Tool> {
    vec![read_tool(), todo_tool()]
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

fn native_call(id: &str, path: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "read".into(),
        arguments: json!({ "path": path })
            .as_object()
            .cloned()
            .unwrap_or_default(),
        incomplete: None,
        error_message: None,
        thought_signature: None,
        namespace: None,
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

    fn start_native(&mut self, tool_call: &ToolCall) -> usize {
        let index = self.partial.content.len();
        self.partial
            .content
            .push(ContentBlock::ToolCall(tool_call.clone()));
        self.inner.push(AssistantMessageEvent::ToolcallStart {
            content_index: index,
            partial: self.partial.clone(),
        });
        index
    }

    fn end_native(&mut self, index: usize, tool_call: ToolCall) {
        self.partial.content[index] = ContentBlock::ToolCall(tool_call);
        let Some(ContentBlock::ToolCall(block)) = self.partial.content.get(index) else {
            panic!("expected a tool call block at {index}")
        };
        self.inner.push(AssistantMessageEvent::ToolcallEnd {
            content_index: index,
            tool_call: block.clone(),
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
        text_from(&self.message)
    }

    fn text_deltas(&self) -> String {
        deltas_of(&self.events)
    }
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

fn deltas_of(events: &[AssistantMessageEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            AssistantMessageEvent::TextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect()
}

enum Reason {
    Stop,
    Length,
}

struct RunOptions {
    target: Option<Model>,
    reason: Option<Reason>,
    native: bool,
    declared: Option<Vec<Tool>>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            target: None,
            reason: None,
            native: false,
            declared: None,
        }
    }
}

async fn run(text: &str, options: RunOptions) -> Outcome {
    let target = options
        .target
        .unwrap_or_else(|| model("google-generative-ai"));
    let declared = options.declared.unwrap_or_else(default_tools);
    let mut source = NativeStreamHarness::new();
    let stream = wrap_stream_with_model_recovery(source.inner.clone(), &target, &declared, None);
    source.start();
    let index = source.start_text();
    for character in text.chars() {
        source.text_delta(index, &character.to_string());
    }
    source.end_text(index);
    if options.native {
        let call = native_call("native", "native");
        let native_index = source.start_native(&call);
        source.end_native(native_index, call);
    }
    let reason = match options.reason {
        Some(Reason::Stop) => DoneReason::Stop,
        Some(Reason::Length) => DoneReason::Length,
        None if options.native => DoneReason::ToolUse,
        None => DoneReason::Stop,
    };
    source.finish(reason);

    let events = collect_events(stream.clone()).await;
    let message = stream.result().await.expect("a result");
    Outcome { events, message }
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
        let tool_event_types: Vec<&'static str> = outcome
            .events
            .iter()
            .filter_map(|event| match event {
                AssistantMessageEvent::ToolcallStart { .. } => Some("toolcall_start"),
                AssistantMessageEvent::ToolcallDelta { .. } => Some("toolcall_delta"),
                AssistantMessageEvent::ToolcallEnd { .. } => Some("toolcall_end"),
                _ => None,
            })
            .collect();
        assert_eq!(
            tool_event_types,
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
        format!("~~~text\n{READ}"),
        format!("~~~text\n~~~`\n{READ}"),
        format!("```text\n```   `\n{READ}"),
        format!("~~~text\n~~~`\n\n{READ}"),
        format!("```text\n```   `\n\n{READ}"),
        format!("```text\n{READ}\n~~~\n{READ}"),
        format!("~~~text\n{READ}\n```\n{READ}"),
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
            reason: Some(Reason::Length),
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

#[tokio::test]
async fn keeps_the_native_stream_for_a_fresh_turn_or_a_model_switch_without_tool_history() {
    let responses = responses_model();
    let text_message = assistant(&responses, vec![text("ordinary answer")], StopReason::Stop);
    let same = assistant(
        &responses,
        vec![tool_call("same", "read", json!({ "path": "x" }))],
        StopReason::Stop,
    );
    for history in [vec![], vec![text_message], vec![same]] {
        let source = NativeStreamHarness::new();
        let stream = wrap_stream_with_model_recovery(
            source.inner.clone(),
            &responses,
            &default_tools(),
            Some(&history),
        );
        assert!(stream.ptr_eq(&source.inner));
    }
}

#[tokio::test]
async fn honors_an_sdk_end_result_without_synthesizing_a_transport_failure_after_a_switch() {
    let responses = responses_model();
    let previous = assistant(
        &fixture_message_model(),
        vec![tool_call("old", "read", json!({ "path": "x" }))],
        StopReason::Stop,
    );
    let source = NativeStreamHarness::new();
    let stream = wrap_stream_with_model_recovery(
        source.inner.clone(),
        &responses,
        &default_tools(),
        Some(&[previous]),
    );
    let answer = message(vec![text("completed")], StopReason::Stop);
    source.inner.end(Some(answer.clone()));
    assert_eq!(stream.result().await.expect("a result"), answer);
    let events = collect_events(stream).await;
    assert!(events.is_empty());
}

#[tokio::test]
async fn does_not_turn_a_native_length_or_error_into_an_execution() {
    for reason in ["length", "error"] {
        let target = responses_model();
        let mut source = NativeStreamHarness::new();
        let stream =
            wrap_stream_with_model_recovery(source.inner.clone(), &target, &default_tools(), None);
        let call = native_call("native", "partial");
        source.start();
        let index = source.start_native(&call);
        source.end_native(index, call);
        if reason == "length" {
            source.finish(DoneReason::Length);
        } else {
            let error = message(source.partial.content.clone(), StopReason::Error);
            source.inner.push(AssistantMessageEvent::Error {
                reason: ErrorReason::Error,
                error,
            });
        }
        let events = collect_events(stream.clone()).await;
        match (reason, events.last()) {
            ("length", Some(AssistantMessageEvent::Done { reason, .. })) => {
                assert_eq!(*reason, DoneReason::Length)
            }
            ("error", Some(AssistantMessageEvent::Error { reason, .. })) => {
                assert_eq!(*reason, ErrorReason::Error)
            }
            (_, terminal) => panic!("unexpected terminal event for {reason}: {terminal:?}"),
        }
        let result = stream.result().await.expect("a result");
        assert_eq!(
            result.stop_reason,
            if reason == "length" {
                StopReason::Length
            } else {
                StopReason::Error
            },
            "{reason}"
        );
    }
}

#[tokio::test]
async fn requires_all_survivors_to_close_even_if_the_error_omits_the_last() {
    for omit in [true, false] {
        let target = claude_model();
        let mut source = NativeStreamHarness::new();
        let stream =
            wrap_stream_with_model_recovery(source.inner.clone(), &target, &default_tools(), None);
        source.start();
        source
            .partial
            .content
            .push(ContentBlock::ProviderNative(ProviderNativeContent {
                subtype: "fallback".into(),
                raw: json!({ "type": "fallback", "from": { "model": "old" }, "to": { "model": "new" } }),
            }));
        let closed = native_call("closed", "one");
        let closed_index = source.start_native(&closed);
        source.end_native(closed_index, closed);
        let unclosed = native_call("unclosed", "one");
        source.start_native(&unclosed);
        let mut content = source.partial.content.clone();
        if omit {
            content.pop();
        }
        let error = message(content, StopReason::Error);
        source.inner.push(AssistantMessageEvent::Error {
            reason: ErrorReason::Error,
            error,
        });
        let events = collect_events(stream.clone()).await;
        assert!(
            matches!(
                events.last(),
                Some(AssistantMessageEvent::Error {
                    reason: ErrorReason::Error,
                    ..
                })
            ),
            "omit={omit}"
        );
        let result = stream.result().await.expect("a result");
        assert_eq!(result.stop_reason, StopReason::Error, "omit={omit}");
    }
}

#[tokio::test]
async fn does_not_double_execute_a_suffix_when_the_provider_reports_stop_after_a_native_call() {
    let outcome = run(
        READ,
        RunOptions {
            target: Some(responses_model()),
            native: true,
            reason: Some(Reason::Stop),
            ..RunOptions::default()
        },
    )
    .await;
    let calls = outcome.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "native");
}

#[tokio::test]
async fn keeps_opted_out_externally_executed_and_ambiguous_calls_literal() {
    let mut opted_out = responses_model();
    opted_out.recover_text_tool_calls = Some(false);
    let mut cursor = responses_model();
    cursor.api = "cursor-agent".into();
    for target in [opted_out, cursor] {
        let outcome = run(
            READ,
            RunOptions {
                target: Some(target),
                ..RunOptions::default()
            },
        )
        .await;
        assert!(outcome.calls().is_empty());
        assert_eq!(outcome.text(), READ);
    }
    let mut declared = default_tools();
    declared.extend(default_tools());
    let outcome = run(
        READ,
        RunOptions {
            target: Some(responses_model()),
            declared: Some(declared),
            ..RunOptions::default()
        },
    )
    .await;
    assert!(outcome.calls().is_empty());
}

#[tokio::test]
async fn keeps_text_supplied_only_at_text_end_after_prefix() {
    for prefix in ["", "ans"] {
        let target = responses_model();
        let mut source = NativeStreamHarness::new();
        let stream =
            wrap_stream_with_model_recovery(source.inner.clone(), &target, &default_tools(), None);
        source.start();
        let index = source.start_text();
        if !prefix.is_empty() {
            source.text_delta(index, prefix);
        }
        source.partial.content[index] = ContentBlock::Text(TextContent {
            text: "answer".into(),
            text_signature: Some("final-id".into()),
            ..TextContent::default()
        });
        source.end_text(index);
        source.finish(DoneReason::Stop);
        let events = collect_events(stream.clone()).await;
        assert_eq!(deltas_of(&events), "answer", "{prefix:?}");
        let result = stream.result().await.expect("a result");
        assert_eq!(
            result.content,
            vec![ContentBlock::Text(TextContent {
                text: "answer".into(),
                text_signature: Some("final-id".into()),
                ..TextContent::default()
            })],
            "{prefix:?}"
        );
    }
}

#[tokio::test]
async fn withholds_a_split_candidate_and_emits_one_executable_call_on_every_target_api() {
    for (api, id) in [
        ("anthropic-messages", "claude-fable-5"),
        ("openai-responses", "gpt-5"),
        ("openai-completions", "gpt-5"),
        ("openai-codex-responses", "gpt-5-codex"),
        ("google-interactions", "gemini-4-neon"),
        ("openai-completions", "kimi-k3"),
    ] {
        let mut target = model("google-generative-ai");
        target.api = api.into();
        target.id = id.into();
        target.compat = None;
        let text = format!("{PREFIX}{READ}");
        let outcome = run(
            &text,
            RunOptions {
                target: Some(target.clone()),
                ..RunOptions::default()
            },
        )
        .await;
        assert_eq!(
            outcome.message.stop_reason,
            StopReason::ToolUse,
            "{api} {id}"
        );
        let calls = outcome.calls();
        assert_eq!(calls.len(), 1, "{api} {id}");
        assert_eq!(calls[0].name, "read", "{api} {id}");
        assert_eq!(
            calls[0].arguments.get("path"),
            Some(&json!("a}b")),
            "{api} {id}"
        );
        assert_eq!(outcome.text_deltas(), PREFIX, "{api} {id}");
        let ends = outcome
            .events
            .iter()
            .filter(|event| matches!(event, AssistantMessageEvent::ToolcallEnd { .. }))
            .count();
        assert_eq!(ends, 1, "{api} {id}");

        let native = run(
            READ,
            RunOptions {
                target: Some(target.clone()),
                native: true,
                ..RunOptions::default()
            },
        )
        .await;
        let native_calls = native.calls();
        assert_eq!(native_calls.len(), 1, "{api} {id}");
        assert_eq!(native_calls[0].id, "native", "{api} {id}");

        let length = run(
            READ,
            RunOptions {
                target: Some(target.clone()),
                reason: Some(Reason::Length),
                ..RunOptions::default()
            },
        )
        .await;
        assert!(length.calls().is_empty(), "{api} {id}");

        let fenced = run(
            &format!("```\n{READ}\n```"),
            RunOptions {
                target: Some(target),
                ..RunOptions::default()
            },
        )
        .await;
        assert!(fenced.calls().is_empty(), "{api} {id}");
    }
}

#[tokio::test]
async fn commits_a_batch_only_if_every_call_validates_and_the_historical_ids_are_distinct() {
    let second = READ
        .replace("toolu_example", "toolu_second")
        .replace("a}b", "second");
    let outcome = run(&format!("{READ}\n\n{second}"), RunOptions::default()).await;
    let calls = outcome.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].arguments.get("path"), Some(&json!("a}b")));
    assert_eq!(calls[1].arguments.get("path"), Some(&json!("second")));
    assert_ne!(calls[0].id, calls[1].id);
    assert_eq!(outcome.text(), "");

    let invalid = run(
        &format!("{READ}\n{}", second.replace("path", "wrong")),
        RunOptions::default(),
    )
    .await;
    assert!(invalid.calls().is_empty());
}

#[tokio::test]
async fn recovers_a_call_on_the_first_line_outside_a_closed_fence() {
    let example = format!("~~~text\n{READ}\n~~~\n");
    let outcome = run(&format!("{example}{READ}"), RunOptions::default()).await;
    assert_eq!(outcome.text(), example);
    assert_eq!(outcome.calls().len(), 1);
}

#[tokio::test]
async fn cannot_promote_a_valid_tail_after_the_batch_exceeded_its_bound() {
    let target = claude_model();
    let mut source = NativeStreamHarness::new();
    let stream =
        wrap_stream_with_model_recovery(source.inner.clone(), &target, &default_tools(), None);
    let text = format!("{}\n{READ}", READ.replace("a}b", &"x".repeat(65536)));
    source.start();
    let index = source.start_text();
    source.text_delta(index, &text);
    source.end_text(index);
    source.finish(DoneReason::Stop);
    let result = stream.result().await.expect("a result");
    assert_eq!(result.stop_reason, StopReason::Stop);
    assert_eq!(text_from(&result), text);
}

#[tokio::test]
async fn keeps_the_sources_pending_local_work_visible_to_the_idle_watchdog() {
    let source = NativeStreamHarness::new();
    let stream = wrap_stream_with_model_recovery(
        source.inner.clone(),
        &responses_model(),
        &default_tools(),
        None,
    );
    {
        let inner = source.inner.clone();
        let work = inner.track_local_work(std::future::pending::<()>());
        tokio::pin!(work);
        tokio::select! {
            biased;
            () = &mut work => unreachable!("pending work never completes"),
            () = std::future::ready(()) => {}
        }
        assert!(stream.has_pending_local_work());
    }
    assert!(!stream.has_pending_local_work());
    source.start();
    source.finish(DoneReason::Stop);
    stream.result().await.expect("a result");
}
