use maho_ai::{
    model::Model,
    types::{
        AssistantMessage, AssistantMessageEvent as Event, ContentBlock, TextContent,
        ThinkingContent, ToolCall,
    },
    utils::json_parse::{StreamingJsonAccumulator, finalize_tool_arguments},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Diagnostic on the assistant message when one query streamed more than one Anthropic response.
pub const RESPONSE_RESTART_DIAGNOSTIC: &str = "claude_sdk_oauth_response_restart";

pub struct StreamEventContext {
    pub model: Model,
    pub output: AssistantMessage,
    pub custom_tool_name_to_pi: BTreeMap<String, String>,
    indices: Vec<Option<u64>>,
    tool_arguments: BTreeMap<usize, StreamingJsonAccumulator>,
    /// The Anthropic responses this query streamed (senpi `SdkResponseTracker`). Claude Code runs a second response
    /// inside the same query when the first stops at its output cap (its output-limit recovery appends a nudge and
    /// queries again) and when it retries a request; each response numbers its blocks from zero and reports usage
    /// from zero. Kept across attempts, as senpi's tracker outlives `onAttemptStart`.
    responses: usize,
}
impl StreamEventContext {
    pub fn new(model: Model, now: i64, custom: BTreeMap<String, String>) -> Self {
        Self {
            output: crate::stream_protocol::empty_output(&model, now),
            model,
            custom_tool_name_to_pi: custom,
            indices: Vec::new(),
            tool_arguments: BTreeMap::new(),
            responses: 0,
        }
    }
    /// Turn identity: the first non-empty Anthropic message id wins on every lane.
    pub fn note_response_id(&mut self, id: Option<&str>) {
        if self.output.response_id.is_none() {
            self.output.response_id = id.filter(|id| !id.is_empty()).map(str::to_owned);
        }
    }
    /// senpi `onAttemptStart` (senpi#4152): a retried attempt owns its own response id and usage, so the
    /// previous attempt's identity never outlives it.
    pub fn begin_attempt(&mut self) {
        self.output.response_id = None;
        self.output.usage = maho_ai::types::Usage::default();
        self.indices.clear();
        self.tool_arguments.clear();
    }
    /// Ends every block the SDK left open, oldest first, appending their end events, and returns how many. The
    /// provider's own event protocol must stay sequential (one open block, indices that only grow): the text-tool-call
    /// recovery middleware ends the turn with "Invalid assistant content event order" otherwise. The SDK breaks that
    /// protocol when Claude Code restarts a response inside the query (its output-limit continuation, a retried
    /// request) or re-emits a block: the next `content_block_start` arrives without the open block's stop.
    fn close_open_blocks(&mut self, events: &mut Vec<Event>) -> usize {
        let open: Vec<usize> = self
            .indices
            .iter()
            .enumerate()
            .filter_map(|(position, index)| index.map(|_| position))
            .collect();
        for &position in &open {
            events.extend(self.close_content_block(position));
        }
        open.len()
    }
    fn start_response(&mut self, event: &Value, events: &mut Vec<Event>) {
        self.responses += 1;
        if self.responses > 1 {
            // A later response continues the same assistant message: its blocks append after the earlier ones (they
            // are numbered by position); its usage counts from zero again (the request-start scope resets the
            // per-request counters; the SDK's terminal result usage restores the cumulative billing).
            let closed_blocks = self.close_open_blocks(events);
            let details = json!({
                "response": self.responses,
                "closedBlocks": closed_blocks,
                "previousStopReason": self.output.stop_reason.as_str(),
            });
            self.output.diagnostics.get_or_insert_with(Vec::new).push(
                maho_ai::utils::diagnostics::AssistantMessageDiagnostic {
                    kind: RESPONSE_RESTART_DIAGNOSTIC.into(),
                    timestamp: maho_ai::utils::diagnostics::now_ms(),
                    error: None,
                    details: details.as_object().cloned(),
                },
            );
        }
        self.note_response_id(event["message"]["id"].as_str());
        crate::stream_protocol::update_usage(
            &self.model,
            &mut self.output,
            &event["message"]["usage"],
            crate::stream_protocol::UsageScope::RequestStart,
        );
    }
    /// The events one SDK stream event produces: usually one, none for bookkeeping events, and first the end of every
    /// block the SDK left open when a response restarts or a block starts without the open one's stop.
    pub fn apply_stream_event(&mut self, event: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        match event["type"].as_str() {
            Some("message_start") => self.start_response(event, &mut events),
            Some("message_delta") => {
                self.output.stop_reason =
                    crate::stream_protocol::map_stop_reason(event["delta"]["stop_reason"].as_str());
                crate::stream_protocol::update_usage(
                    &self.model,
                    &mut self.output,
                    &event["usage"],
                    crate::stream_protocol::UsageScope::RequestDelta,
                );
            }
            Some("content_block_start") => {
                self.close_open_blocks(&mut events);
                events.extend(self.start_content_block(event));
            }
            Some("content_block_delta") => events.extend(self.apply_delta(event)),
            Some("content_block_stop") => {
                if let Some(position) = self.open_position(event) {
                    events.extend(self.close_content_block(position));
                }
            }
            _ => {}
        }
        events
    }
    /// Gives the calls a cut query left open the arguments a full parse of their text gives, and returns the content
    /// indices of those calls (senpi `settleOpenToolArguments`).
    pub fn settle_open_tool_arguments(&mut self) -> Vec<usize> {
        for (position, arguments) in &self.tool_arguments {
            if let Some(ContentBlock::ToolCall(block)) = self.output.content.get_mut(*position) {
                finalize_tool_arguments(block, arguments.raw());
            }
        }
        self.tool_arguments.keys().copied().collect()
    }
    /// The position of the open block an SDK event's `index` names.
    fn open_position(&self, event: &Value) -> Option<usize> {
        self.indices
            .iter()
            .position(|index| index.is_some() && *index == event["index"].as_u64())
    }
    fn start_content_block(&mut self, event: &Value) -> Option<Event> {
        let block = &event["content_block"];
        let index = self.output.content.len();
        let content = match block["type"].as_str() {
            Some("text") => ContentBlock::Text(TextContent::default()),
            Some("thinking") => ContentBlock::Thinking(ThinkingContent {
                thinking_signature: Some(String::new()),
                ..Default::default()
            }),
            Some("tool_use") => ContentBlock::ToolCall(ToolCall {
                id: block["id"].as_str()?.into(),
                name: crate::tools::map_sdk_tool_name(
                    block["name"].as_str()?,
                    &self.custom_tool_name_to_pi,
                ),
                arguments: block["input"].as_object().cloned().unwrap_or_default(),
                ..Default::default()
            }),
            _ => return None,
        };
        let kind = content.type_name();
        self.output.content.push(content.clone());
        self.indices.push(event["index"].as_u64());
        match kind {
            "text" => Some(Event::TextStart {
                content_index: index,
                partial: self.output.clone(),
            }),
            "thinking" => Some(Event::ThinkingStart {
                content_index: index,
                partial: self.output.clone(),
            }),
            _ => Some(Event::ToolcallStart {
                content_index: index,
                partial: self.output.clone(),
            }),
        }
    }
    fn apply_delta(&mut self, event: &Value) -> Option<Event> {
        let index = self.open_position(event)?;
        let delta = &event["delta"];
        match (delta["type"].as_str(), &mut self.output.content[index]) {
            (Some("text_delta"), ContentBlock::Text(block)) => {
                let text = delta["text"].as_str()?;
                block.text.push_str(text);
                Some(Event::TextDelta {
                    content_index: index,
                    delta: text.into(),
                    partial: self.output.clone(),
                })
            }
            (Some("thinking_delta"), ContentBlock::Thinking(block)) => {
                let text = delta["thinking"].as_str()?;
                block.thinking.push_str(text);
                Some(Event::ThinkingDelta {
                    content_index: index,
                    delta: text.into(),
                    partial: self.output.clone(),
                })
            }
            (Some("signature_delta"), ContentBlock::Thinking(block)) => {
                block
                    .thinking_signature
                    .get_or_insert_default()
                    .push_str(delta["signature"].as_str()?);
                None
            }
            (Some("input_json_delta"), ContentBlock::ToolCall(block)) => {
                let text = delta["partial_json"].as_str()?;
                let arguments = self.tool_arguments.entry(index).or_default();
                block.arguments = arguments
                    .append(text)
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                Some(Event::ToolcallDelta {
                    content_index: index,
                    delta: text.into(),
                    partial: self.output.clone(),
                })
            }
            _ => None,
        }
    }
    /// Ends the block at `position`: its end event, after which the block answers to no SDK index.
    fn close_content_block(&mut self, position: usize) -> Option<Event> {
        let event = match &mut self.output.content[position] {
            ContentBlock::Text(block) => Some(Event::TextEnd {
                content_index: position,
                content: block.text.clone(),
                partial: self.output.clone(),
            }),
            ContentBlock::Thinking(block) => Some(Event::ThinkingEnd {
                content_index: position,
                content: block.thinking.clone(),
                partial: self.output.clone(),
            }),
            ContentBlock::ToolCall(block) => {
                if let Some(arguments) = self.tool_arguments.remove(&position) {
                    finalize_tool_arguments(block, arguments.raw());
                }
                if block.incomplete != Some(true) {
                    block.arguments =
                        crate::tools::map_tool_args(&block.name, Some(&block.arguments));
                }
                Some(Event::ToolcallEnd {
                    content_index: position,
                    tool_call: block.clone(),
                    partial: self.output.clone(),
                })
            }
            ContentBlock::Image(_)
            | ContentBlock::Audio(_)
            | ContentBlock::Video(_)
            | ContentBlock::ProviderNative(_) => None,
        };
        self.indices[position] = None;
        event
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::utils::json_parse::parse_streaming_json;
    use serde_json::json;
    fn context() -> StreamEventContext {
        StreamEventContext::new(
            maho_ai::models_generated::MODELS["anthropic"]
                .values()
                .next()
                .expect("model")
                .clone(),
            1,
            BTreeMap::new(),
        )
    }
    /// The one event an SDK event must produce here.
    fn single(events: Vec<Event>) -> Event {
        assert_eq!(events.len(), 1, "expected exactly one event");
        events.into_iter().next().expect("one event")
    }
    #[test]
    fn first_message_id_wins_across_lanes() {
        let mut context = context();
        assert!(
            context
                .apply_stream_event(&json!({"type":"message_start","message":{"id":"","usage":{}}}))
                .is_empty()
        );
        assert_eq!(context.output.response_id, None);
        context.apply_stream_event(
            &json!({"type":"message_start","message":{"id":"msg_1","usage":{}}}),
        );
        context.note_response_id(Some("msg_2"));
        context.apply_stream_event(
            &json!({"type":"message_start","message":{"id":"msg_3","usage":{}}}),
        );
        assert_eq!(context.output.response_id.as_deref(), Some("msg_1"));
        let mut result_only = self::context();
        result_only.note_response_id(Some("msg_9"));
        assert_eq!(result_only.output.response_id.as_deref(), Some("msg_9"));
    }
    #[test]
    fn text_and_thinking_blocks_follow_sdk_indices_and_signatures() {
        let mut context = context();
        single(context.apply_stream_event(
            &json!({"type":"content_block_start","index":4,"content_block":{"type":"thinking"}}),
        ));
        single(context.apply_stream_event(&json!({"type":"content_block_delta","index":4,"delta":{"type":"thinking_delta","thinking":"why"}})));
        assert!(context.apply_stream_event(&json!({"type":"content_block_delta","index":4,"delta":{"type":"signature_delta","signature":"sig"}})).is_empty());
        single(context.apply_stream_event(&json!({"type":"content_block_stop","index":4})));
        single(context.apply_stream_event(&json!({"type":"content_block_start","index":7,"content_block":{"type":"text","text":"ignored"}})));
        single(context.apply_stream_event(&json!({"type":"content_block_delta","index":7,"delta":{"type":"text_delta","text":"hello"}})));
        let event =
            single(context.apply_stream_event(&json!({"type":"content_block_stop","index":7})));
        assert!(matches!(event,Event::TextEnd {content_index:1,content,..} if content=="hello"));
        let ContentBlock::Thinking(block) = &context.output.content[0] else {
            panic!("thinking");
        };
        assert_eq!(block.thinking_signature.as_deref(), Some("sig"));
        assert!(context.apply_stream_event(&json!({"type":"content_block_delta","index":4,"delta":{"type":"thinking_delta","thinking":"late"}})).is_empty());
    }
    #[test]
    fn tool_json_is_incremental_and_arguments_are_mapped_on_close() {
        let mut context = context();
        single(context.apply_stream_event(&json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"Read","input":{}}})));
        for partial in ["{\"file_path\":\"", "src\"}"] {
            single(context.apply_stream_event(&json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":partial}})));
        }
        let event =
            single(context.apply_stream_event(&json!({"type":"content_block_stop","index":0})));
        let Event::ToolcallEnd { tool_call, .. } = event else {
            panic!("tool");
        };
        assert_eq!(tool_call.name, "read");
        assert_eq!(tool_call.arguments["path"], "src");
    }
    #[test]
    fn every_tool_delta_publishes_its_raw_text_and_latest_large_snapshot() {
        let mut context = context();
        single(context.apply_stream_event(&json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"Read","input":{}}})));
        let prefix = "{\"file_path\":\"";
        let path = "x".repeat(8192 - prefix.len());
        let first = format!("{prefix}{path}");
        let mut expected = path;
        for (chunk, suffix) in [(first.as_str(), ""), ("a", "a"), ("b\"}", "b")] {
            expected.push_str(suffix);
            let event = single(context.apply_stream_event(&json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":chunk}})));
            let Event::ToolcallDelta { delta, partial, .. } = event else {
                panic!("tool delta");
            };
            assert_eq!(delta, chunk);
            let ContentBlock::ToolCall(call) = &partial.content[0] else {
                panic!("tool call");
            };
            assert_eq!(call.arguments["file_path"], expected);
        }
    }
    #[test]
    fn structured_tool_input_is_mapped_on_close_without_deltas() {
        let mut context = context();
        single(context.apply_stream_event(&json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"Read","input":{"file_path":"src"}}})));
        let event =
            single(context.apply_stream_event(&json!({"type":"content_block_stop","index":0})));
        let Event::ToolcallEnd { tool_call, .. } = event else {
            panic!("tool end");
        };
        assert_eq!(tool_call.arguments["path"], "src");
        assert_eq!(tool_call.incomplete, None);
        assert_eq!(tool_call.error_message, None);
    }
    #[test]
    fn split_tool_json_deltas_accumulate_nested_arguments_and_final_value() {
        let payload = r#"{"title":"a","body":"x\n\t\"q\"\u00e9한😀","count":42,"ok":true,"tags":["a",{"b":null}]}"#;
        let expected: Value = serde_json::from_str(payload).expect("expected json");
        let mut context = context();
        single(context.apply_stream_event(&json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"publish","input":{}}})));
        let chars: Vec<char> = payload.chars().collect();
        let mut raw = String::new();
        for chunk in chars.chunks(3) {
            let delta: String = chunk.iter().collect();
            raw.push_str(&delta);
            let event = single(context.apply_stream_event(&json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":delta}})));
            let Event::ToolcallDelta { partial, .. } = event else {
                panic!("tool delta");
            };
            let ContentBlock::ToolCall(block) = &partial.content[0] else {
                panic!("tool call");
            };
            assert_eq!(
                Value::Object(block.arguments.clone()),
                parse_streaming_json(Some(&raw)),
                "{raw}"
            );
        }
        let event =
            single(context.apply_stream_event(&json!({"type":"content_block_stop","index":0})));
        let Event::ToolcallEnd { tool_call, .. } = event else {
            panic!("tool end");
        };
        assert_eq!(Value::Object(tool_call.arguments.clone()), expected);
        assert_eq!(
            serde_json::to_value(&tool_call).expect("block"),
            json!({"id": "call", "name": "publish", "arguments": expected})
        );
        assert!(context.settle_open_tool_arguments().is_empty());
        single(context.apply_stream_event(&json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call2","name":"publish","input":{}}})));
        for partial in ["{\"title\":\"a\",\"body\":\"cut", "\\u12"] {
            single(context.apply_stream_event(&json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":partial}})));
        }
        assert_eq!(context.settle_open_tool_arguments(), vec![1]);
        let ContentBlock::ToolCall(block) = &context.output.content[1] else {
            panic!("open tool call");
        };
        assert_eq!(
            Value::Object(block.arguments.clone()),
            parse_streaming_json(Some("{\"title\":\"a\",\"body\":\"cut\\u12"))
        );
    }
    #[test]
    fn a_block_restarted_without_its_stop_is_ended_before_the_next_starts() {
        // senpi a204138bf9: the SDK re-emits a block at the same index without the open block's stop.
        let mut context = context();
        assert!(
            context
                .apply_stream_event(
                    &json!({"type":"message_start","message":{"id":"msg_1","usage":{}}})
                )
                .is_empty()
        );
        single(context.apply_stream_event(
            &json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}),
        ));
        single(context.apply_stream_event(&json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"first"}})));
        let events = context.apply_stream_event(
            &json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}),
        );
        assert!(
            matches!(&events[..], [Event::ThinkingEnd { content_index: 0, content, .. }, Event::ThinkingStart { content_index: 1, .. }] if content == "first"),
            "{events:?}"
        );
        single(context.apply_stream_event(&json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"second"}})));
        let end =
            single(context.apply_stream_event(&json!({"type":"content_block_stop","index":0})));
        assert!(
            matches!(end, Event::ThinkingEnd { content_index: 1, content, .. } if content == "second")
        );
        assert!(
            context.output.diagnostics.is_none(),
            "one response is no restart"
        );
    }
    #[test]
    fn a_second_response_ends_open_blocks_and_records_one_restart_diagnostic() {
        // senpi a204138bf9: Claude Code's output-limit continuation streams a second response inside the same query
        // while the first response's block is still open.
        let mut context = context();
        context.apply_stream_event(
            &json!({"type":"message_start","message":{"id":"msg_1","usage":{}}}),
        );
        single(context.apply_stream_event(
            &json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}),
        ));
        single(context.apply_stream_event(&json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"cut mid-"}})));
        assert!(context.apply_stream_event(&json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":64_000}})).is_empty());
        let events = context.apply_stream_event(
            &json!({"type":"message_start","message":{"id":"msg_2","usage":{}}}),
        );
        assert!(
            matches!(&events[..], [Event::ThinkingEnd { content_index: 0, content, .. }] if content == "cut mid-"),
            "{events:?}"
        );
        assert_eq!(
            context.output.response_id.as_deref(),
            Some("msg_1"),
            "the first response id wins"
        );
        let diagnostics = context
            .output
            .diagnostics
            .as_deref()
            .expect("restart diagnostic");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].kind, RESPONSE_RESTART_DIAGNOSTIC);
        assert_eq!(
            diagnostics[0].details.clone().map(Value::Object),
            Some(json!({"response": 2, "closedBlocks": 1, "previousStopReason": "length"}))
        );
        let start = single(context.apply_stream_event(
            &json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}),
        ));
        assert!(
            matches!(
                start,
                Event::ThinkingStart {
                    content_index: 1,
                    ..
                }
            ),
            "the later response's blocks append after the earlier ones"
        );
    }
    #[test]
    fn a_restarted_response_counts_its_own_usage_as_the_request_context() {
        // senpi a204138bf9: each response reports its usage from zero, so the message carries the latest response's
        // numbers as the request context; the SDK's terminal result restores the billing (tests/stream.rs).
        let mut context = context();
        let start = |id: &str, cache_read: u64| json!({"type":"message_start","message":{"id":id,"usage":{"input_tokens":2,"output_tokens":0,"cache_read_input_tokens":cache_read,"cache_creation_input_tokens":100}}});
        context.apply_stream_event(&start("msg-1", 488_121));
        context.apply_stream_event(&json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":64_000}}));
        context.apply_stream_event(&start("msg-2", 515_000));
        context.apply_stream_event(&json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":50}}));
        let usage = &context.output.usage;
        assert_eq!(
            (
                usage.input,
                usage.output,
                usage.cache_read,
                usage.cache_write
            ),
            (2, 50, 515_000, 100)
        );
        assert_eq!(usage.total_tokens, 2 + 50 + 515_000 + 100);
        let Some(Some(request)) = &usage.context_usage else {
            panic!("request context usage");
        };
        assert_eq!((request.input, request.output), (2 + 515_000 + 100, 50));
    }
    #[test]
    fn begin_attempt_resets_response_id_and_usage() {
        let mut context = context();
        context.apply_stream_event(&json!({"type":"message_start","message":{"id":"msg_attempt_1","usage":{"input_tokens":12,"output_tokens":3}}}));
        assert_eq!(context.output.response_id.as_deref(), Some("msg_attempt_1"));
        assert_eq!(context.output.usage.input, 12);
        context.begin_attempt();
        assert_eq!(context.output.response_id, None);
        assert_eq!(context.output.usage.input, 0);
        context.note_response_id(Some("msg_attempt_2"));
        assert_eq!(context.output.response_id.as_deref(), Some("msg_attempt_2"));
    }
}
