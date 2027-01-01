//! Port of senpi packages/ai/src/api/devin-agent/stream-state.ts.
//!
//! Cascade delta bookkeeping. One Cascade response frame can carry a thinking delta, a text delta
//! and a finished tool call at once, and blocks are implicit: the server never opens or closes them.
//! This module owns the open-block state so the adapter emits senpi's start/delta/end triples in the
//! right order.

use std::collections::HashMap;

use crate::api::devin_agent::r#gen::cascade_pb::{
    ChatToolCall, GetChatMessageResponse, StopReason,
};
use crate::types::{AssistantMessage, ContentBlock, StopReason as MessageStopReason, ToolCall};
use crate::utils::event_stream::AssistantMessageEventStream;
use crate::utils::json_parse::{StreamingJsonAccumulator, finalize_tool_arguments};

/// `DevinToolCallState`.
pub struct DevinToolCallState {
    pub content_index: usize,
    /// Raw JSON accumulated across chunks; the content block holds the parsed view.
    pub arguments_json: String,
}

/// `DevinStreamState`.
#[derive(Default)]
pub struct DevinStreamState {
    pub text_index: Option<usize>,
    pub thinking_index: Option<usize>,
    pub tool_calls: HashMap<String, DevinToolCallState>,
    /// Chunks after the first arrive without an id; they belong to this call.
    pub active_tool_call_id: Option<String>,
}

/// `createDevinStreamState`.
pub fn create_devin_stream_state() -> DevinStreamState {
    DevinStreamState::default()
}

/// `applyDevinResponse`.
pub fn apply_devin_response(
    message: &GetChatMessageResponse,
    output: &mut AssistantMessage,
    events: &AssistantMessageEventStream,
    state: &mut DevinStreamState,
) {
    apply_devin_response_with_parsers(message, output, events, state, &mut HashMap::new());
}

pub(super) fn apply_devin_response_with_parsers(
    message: &GetChatMessageResponse,
    output: &mut AssistantMessage,
    events: &AssistantMessageEventStream,
    state: &mut DevinStreamState,
    parsers: &mut HashMap<usize, StreamingJsonAccumulator>,
) {
    if !message.message_id.is_empty() && output.response_id.is_none() {
        output.response_id = Some(message.message_id.clone());
    }
    if let Some(actual_model_uid) = message.actual_model_uid.as_ref() {
        output.response_model = Some(actual_model_uid.clone());
    }

    if !message.delta_thinking.is_empty() {
        append_thinking(message, output, events, state);
    }
    if !message.delta_text.is_empty() {
        append_text(&message.delta_text, output, events, state);
    }
    for call in &message.delta_tool_calls {
        append_tool_call(call, output, events, state, parsers);
    }
    if let Some(usage) = message.usage.as_ref() {
        output.usage.input = usage.input_tokens;
        output.usage.output = usage.output_tokens;
        output.usage.cache_read = usage.cache_read_tokens;
        output.usage.cache_write = usage.cache_write_tokens;
        output.usage.total_tokens = output.usage.input
            + output.usage.output
            + output.usage.cache_read
            + output.usage.cache_write;
    }
    if message.stop_reason != StopReason::Unspecified as i32
        && let Ok(reason) = StopReason::try_from(message.stop_reason)
    {
        output.stop_reason = map_stop_reason(reason);
    }
}

fn append_thinking(
    message: &GetChatMessageResponse,
    output: &mut AssistantMessage,
    events: &AssistantMessageEventStream,
    state: &mut DevinStreamState,
) {
    // A thinking block interleaved after text starts a new block, matching the order Cascade
    // streamed it in.
    if state.text_index.is_some() {
        close_text(output, events, state);
    }
    if state.thinking_index.is_none() {
        output
            .content
            .push(ContentBlock::Thinking(crate::types::ThinkingContent {
                thinking: String::new(),
                started_at: None,
                ended_at: None,
                thinking_signature: None,
                redacted: message.thinking_redacted.then_some(true),
            }));
        let index = output.content.len() - 1;
        state.thinking_index = Some(index);
        events.push(crate::types::AssistantMessageEvent::ThinkingStart {
            content_index: index,
            partial: output.clone(),
        });
    }
    let index = state.thinking_index.expect("thinking index is set");
    let ContentBlock::Thinking(block) = &mut output.content[index] else {
        return;
    };
    block.thinking.push_str(&message.delta_thinking);
    crate::utils::assistant_capture::push_assistant_signature(
        events,
        index,
        &output.content[index],
        Some(&message.delta_signature),
    );
    let ContentBlock::Thinking(block) = &mut output.content[index] else {
        return;
    };
    if !message.delta_signature.is_empty() {
        block.thinking_signature = Some(message.delta_signature.clone());
    }
    events.push(crate::types::AssistantMessageEvent::ThinkingDelta {
        content_index: index,
        delta: message.delta_thinking.clone(),
        partial: output.clone(),
    });
}

fn append_text(
    delta: &str,
    output: &mut AssistantMessage,
    events: &AssistantMessageEventStream,
    state: &mut DevinStreamState,
) {
    if state.thinking_index.is_some() {
        close_thinking(output, events, state);
    }
    if state.text_index.is_none() {
        output
            .content
            .push(ContentBlock::Text(crate::types::TextContent {
                text: String::new(),
                audience: None,
                text_signature: None,
            }));
        let index = output.content.len() - 1;
        state.text_index = Some(index);
        events.push(crate::types::AssistantMessageEvent::TextStart {
            content_index: index,
            partial: output.clone(),
        });
    }
    let index = state.text_index.expect("text index is set");
    let ContentBlock::Text(block) = &mut output.content[index] else {
        return;
    };
    block.text.push_str(delta);
    events.push(crate::types::AssistantMessageEvent::TextDelta {
        content_index: index,
        delta: delta.to_owned(),
        partial: output.clone(),
    });
}

fn append_tool_call(
    call: &ChatToolCall,
    output: &mut AssistantMessage,
    events: &AssistantMessageEventStream,
    state: &mut DevinStreamState,
    parsers: &mut HashMap<usize, StreamingJsonAccumulator>,
) {
    if state.text_index.is_some() {
        close_text(output, events, state);
    }
    if state.thinking_index.is_some() {
        close_thinking(output, events, state);
    }
    let tool_call_id = if !call.id.is_empty() {
        Some(call.id.clone())
    } else {
        state.active_tool_call_id.clone()
    };
    let Some(tool_call_id) = tool_call_id else {
        return;
    };
    state.active_tool_call_id = Some(tool_call_id.clone());
    if !state.tool_calls.contains_key(&tool_call_id) {
        output.content.push(ContentBlock::ToolCall(ToolCall {
            id: tool_call_id.clone(),
            name: call.name.clone(),
            arguments: serde_json::Map::new(),
            incomplete: None,
            error_message: None,
            thought_signature: None,
            namespace: None,
            open_ai_completions_google_thought_signature: None,
        }));
        let content_index = output.content.len() - 1;
        state.tool_calls.insert(
            tool_call_id.clone(),
            DevinToolCallState {
                content_index,
                arguments_json: String::new(),
            },
        );
        events.push(crate::types::AssistantMessageEvent::ToolcallStart {
            content_index,
            partial: output.clone(),
        });
    }
    let entry = state
        .tool_calls
        .get_mut(&tool_call_id)
        .expect("tool call entry exists");
    let content_index = entry.content_index;
    let ContentBlock::ToolCall(block) = &mut output.content[content_index] else {
        return;
    };
    if !call.name.is_empty() && call.name != block.name {
        crate::utils::assistant_capture::push_assistant_progress(
            events,
            crate::utils::assistant_capture::AssistantProgress::metadata(
                crate::utils::assistant_capture::BlockMetadata {
                    content_index,
                    name: Some(call.name.clone()),
                    ..Default::default()
                },
            ),
        );
    }
    if !call.name.is_empty() {
        block.name = call.name.clone();
    }
    if call.arguments_json.is_empty() {
        return;
    }
    // A chunk either repeats everything so far plus new bytes, or carries only the new bytes.
    let delta = call
        .arguments_json
        .strip_prefix(&entry.arguments_json)
        .unwrap_or(&call.arguments_json);
    if delta.is_empty() {
        return;
    }
    // Only the stream driver retains parsers across frames. Public callers can resume from raw JSON.
    let parser = parsers.entry(content_index).or_insert_with(|| {
        let mut parser = StreamingJsonAccumulator::new();
        parser.append(&entry.arguments_json);
        parser
    });
    entry.arguments_json.push_str(delta);
    block.arguments = parser
        .append(delta)
        .as_object()
        .cloned()
        .unwrap_or_default();
    events.push(crate::types::AssistantMessageEvent::ToolcallDelta {
        content_index,
        delta: delta.to_owned(),
        partial: output.clone(),
    });
}

fn close_text(
    output: &mut AssistantMessage,
    events: &AssistantMessageEventStream,
    state: &mut DevinStreamState,
) {
    let Some(index) = state.text_index.take() else {
        return;
    };
    if let ContentBlock::Text(block) = &output.content[index] {
        events.push(crate::types::AssistantMessageEvent::TextEnd {
            content_index: index,
            content: block.text.clone(),
            partial: output.clone(),
        });
    }
}

fn close_thinking(
    output: &mut AssistantMessage,
    events: &AssistantMessageEventStream,
    state: &mut DevinStreamState,
) {
    let Some(index) = state.thinking_index.take() else {
        return;
    };
    if let ContentBlock::Thinking(block) = &output.content[index] {
        events.push(crate::types::AssistantMessageEvent::ThinkingEnd {
            content_index: index,
            content: block.thinking.clone(),
            partial: output.clone(),
        });
    }
}

/// `finalizeBlocks`.
pub fn finalize_blocks(
    output: &mut AssistantMessage,
    events: &AssistantMessageEventStream,
    state: &mut DevinStreamState,
) {
    if let Some(index) = state.thinking_index.take()
        && let ContentBlock::Thinking(block) = &output.content[index]
    {
        events.push(crate::types::AssistantMessageEvent::ThinkingEnd {
            content_index: index,
            content: block.thinking.clone(),
            partial: output.clone(),
        });
    }
    if let Some(index) = state.text_index.take()
        && let ContentBlock::Text(block) = &output.content[index]
    {
        events.push(crate::types::AssistantMessageEvent::TextEnd {
            content_index: index,
            content: block.text.clone(),
            partial: output.clone(),
        });
    }
    for entry in state.tool_calls.values() {
        let ContentBlock::ToolCall(block) = &mut output.content[entry.content_index] else {
            continue;
        };
        finalize_tool_arguments(block, &entry.arguments_json);
        let tool_call = block.clone();
        events.push(crate::types::AssistantMessageEvent::ToolcallEnd {
            content_index: entry.content_index,
            tool_call,
            partial: output.clone(),
        });
    }
    state.tool_calls.clear();
}

/// Cascade's stop vocabulary reduced to senpi's.
fn map_stop_reason(reason: StopReason) -> MessageStopReason {
    match reason {
        StopReason::FunctionCall => MessageStopReason::ToolUse,
        StopReason::MaxTokens | StopReason::MaxNewlines => MessageStopReason::Length,
        StopReason::Error | StopReason::ContentFilter => MessageStopReason::Error,
        _ => MessageStopReason::Stop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AssistantMessageEvent;
    use serde_json::json;

    fn response(part: &str) -> GetChatMessageResponse {
        GetChatMessageResponse {
            message_id: "m1".into(),
            delta_tool_calls: vec![ChatToolCall {
                id: "call-1".into(),
                name: "edit".into(),
                arguments_json: part.into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn tool_call(output: &AssistantMessage) -> &ToolCall {
        let ContentBlock::ToolCall(call) = &output.content[0] else {
            panic!("expected a tool call block");
        };
        call
    }

    fn assistant_message() -> AssistantMessage {
        serde_json::from_value(json!({
            "role": "assistant",
            "api": "devin-agent",
            "provider": "devin",
            "model": "swe-1-6",
            "content": [],
            "usage": {
                "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 }
            },
            "stopReason": "stop",
            "timestamp": 1
        }))
        .expect("assistant message")
    }

    #[test]
    fn publishes_each_argument_suffix_and_snapshot_across_the_reparse_threshold() {
        let mut output = assistant_message();
        let events = AssistantMessageEventStream::with_capture_blocks(true);
        let mut state = create_devin_stream_state();
        let mut parsers = HashMap::new();
        let blob = "x".repeat(8192 - r#"{"blob":""#.len());
        let prefix = format!(r#"{{"blob":"{blob}"#);
        let cumulative = format!("{prefix}y");
        for part in [prefix.as_str(), &cumulative, &cumulative, "z"] {
            apply_devin_response_with_parsers(
                &response(part),
                &mut output,
                &events,
                &mut state,
                &mut parsers,
            );
        }
        assert_eq!(
            state.tool_calls["call-1"].arguments_json,
            format!("{cumulative}z")
        );
        let queue = events.queue();
        let mut deltas = queue.iter().filter_map(|event| match event {
            AssistantMessageEvent::ToolcallDelta { delta, partial, .. } => {
                Some((delta.as_str(), tool_call(partial)))
            }
            _ => None,
        });
        for (suffix, expected) in [(prefix.as_str(), ""), ("y", "y"), ("z", "yz")] {
            let (delta, call) = deltas.next().expect("tool call delta");
            assert_eq!(delta, suffix);
            assert_eq!(call.arguments["blob"], format!("{blob}{expected}"));
        }
        assert!(deltas.next().is_none());
    }

    #[test]
    fn rejects_overdeep_arguments_in_the_end_event_and_output() {
        let mut output = assistant_message();
        let events = AssistantMessageEventStream::with_capture_blocks(true);
        let mut state = create_devin_stream_state();
        let raw = format!(
            r#"{{"items":{}0{},"dryRun":true}}"#,
            "[".repeat(160),
            "]".repeat(160)
        );
        apply_devin_response_with_parsers(
            &response(&raw),
            &mut output,
            &events,
            &mut state,
            &mut HashMap::new(),
        );
        finalize_blocks(&mut output, &events, &mut state);

        let finished = tool_call(&output);
        assert!(finished.arguments.is_empty());
        assert_eq!(finished.incomplete, Some(true));
        assert!(finished.error_message.is_some());
        let queue = events.queue();
        let Some(AssistantMessageEvent::ToolcallEnd {
            tool_call: ended,
            partial,
            ..
        }) = queue.last()
        else {
            panic!("expected a tool call end");
        };
        assert_eq!(ended, finished);
        assert_eq!(tool_call(partial), finished);
    }

    #[test]
    fn accumulates_split_nested_arguments_and_publishes_the_final_value() {
        let mut output = assistant_message();
        let events = AssistantMessageEventStream::with_capture_blocks(true);
        let mut state = create_devin_stream_state();
        let blob = "x".repeat(9_000);
        let parts = [
            String::from(r#"{"path":"src/app.rs","meta":{"count":4,"#),
            format!(r#""tags":["a","b"]}},"blob":"{blob}""#),
            String::from(r#","ok":true}"#),
        ];

        for part in &parts {
            apply_devin_response(&response(part), &mut output, &events, &mut state);
        }
        let partial = tool_call(&output);
        assert_eq!(partial.arguments.get("path"), Some(&json!("src/app.rs")));
        assert_eq!(
            partial.arguments.get("meta"),
            Some(&json!({"count": 4, "tags": ["a", "b"]}))
        );

        finalize_blocks(&mut output, &events, &mut state);
        let finished = tool_call(&output);
        assert_eq!(
            serde_json::Value::Object(finished.arguments.clone()),
            json!({
                "path": "src/app.rs",
                "meta": { "count": 4, "tags": ["a", "b"] },
                "blob": blob,
                "ok": true
            })
        );
        let deltas: Vec<String> = events
            .queue()
            .into_iter()
            .filter_map(|event| match event {
                AssistantMessageEvent::ToolcallDelta { delta, .. } => Some(delta),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, parts);
        let serialized = serde_json::to_value(finished).expect("tool call json");
        assert!(serialized.get("partialJson").is_none());
        assert!(serialized.get("argumentParser").is_none());
        assert!(serialized.get("parsedLen").is_none());
    }
}
