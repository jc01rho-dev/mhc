//! Port of senpi packages/ai/src/api/google-interactions.ts.
//!
//! Google per-user quota (Google AI Ultra plan) Interactions API:
//! `POST <baseUrl>/interactions:createPerUserQuota` with the OAuth access token as a plain Bearer
//! `Authorization` header, set by the provider's auth.
//!
//! Stateless use only: every request sends `store: false` and the whole conversation as typed
//! steps (`user_input`, `thought`, `function_call`, `function_result`, `model_output`). The
//! response is an SSE stream of step events (`step.start`, `step.delta`, `step.stop`) closed by
//! `interaction.completed`.

use futures::StreamExt;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::time::Duration;

use crate::api::constrained_sampling::get_json_schema_tool_parameters;
use crate::api::google_interactions_errors::{
    classify_google_interactions_error, classify_google_interactions_stream_error,
};
use crate::api::google_shared::{ResolvedGoogleThinkingLevel, resolve_google_thinking_level};
use crate::api::simple_options::build_base_options;
use crate::api::transform_messages::{TransformMessagesOptions, transform_messages};
use crate::models::{calculate_cost, clamp_thinking_level};
use crate::types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Context, DoneReason, ErrorReason,
    Message, Model, ModelThinkingLevel, ProviderHeaders, ProviderResponse, SimpleStreamOptions,
    StopReason, StreamOptions, ThinkingContent, ToolCall, ToolChoice, Usage,
};
use crate::utils::abort::AbortSignal;
use crate::utils::event_stream::AssistantMessageEventStream;
use crate::utils::headers::{headers_to_record, merge_provider_headers_to_record};
use crate::utils::json_parse::parse_streaming_json;
use crate::utils::pi_user_agent::get_pi_user_agent;
use crate::utils::provider_retry::{
    ProviderErrorStatus, ProviderRequestError, ProviderRetryError, ProviderRetryOptions,
    retry_provider_request,
};
use crate::utils::sanitize_unicode::sanitize_surrogates;
use crate::utils::utf8_stream::Utf8ChunkDecoder;

/// Thinking levels the Interactions API accepts in `generation_config.thinking_level`.
pub type GoogleInteractionsThinkingLevel = ResolvedGoogleThinkingLevel;

/// `GoogleInteractionsOptions.toolChoice`, carried in `StreamOptions::extra` under its TS name.
pub const TOOL_CHOICE_KEY: &str = "toolChoice";
/// `GoogleInteractionsOptions.thinkingLevel`, carried in `StreamOptions::extra` under its TS name.
pub const THINKING_LEVEL_KEY: &str = "thinkingLevel";

/// Signature value Google documents for replaying function calls the model did not sign.
const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

fn option_tool_choice(options: &StreamOptions) -> Option<String> {
    options
        .extra
        .get(TOOL_CHOICE_KEY)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn option_thinking_level(options: &StreamOptions) -> Option<String> {
    options
        .extra
        .get(THINKING_LEVEL_KEY)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn tool_choice_str(tool_choice: ToolChoice) -> &'static str {
    match tool_choice {
        ToolChoice::Auto => "auto",
        ToolChoice::None => "none",
    }
}

/// A failure the shared retry rules may retry by `status` and `headers`; final failures are plain
/// errors.
enum GoogleInteractionsFailure {
    Message(String),
    Http {
        status: u16,
        headers: reqwest::header::HeaderMap,
        message: String,
    },
}

impl GoogleInteractionsFailure {
    fn message(&self) -> String {
        match self {
            Self::Message(message) => message.clone(),
            Self::Http { message, .. } => message.clone(),
        }
    }

    fn status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } => Some(*status),
            Self::Message(_) => None,
        }
    }
}

impl std::fmt::Display for GoogleInteractionsFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl ProviderRequestError for GoogleInteractionsFailure {
    fn provider_status(&self) -> Option<ProviderErrorStatus<'_>> {
        match self {
            Self::Http {
                status, headers, ..
            } => Some(ProviderErrorStatus {
                status: Some(*status),
                headers: Some(headers),
            }),
            Self::Message(_) => None,
        }
    }
}

pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<StreamOptions>,
) -> AssistantMessageEventStream {
    let resolved_context = crate::types::transcript::resolve_provider_context(context, false);
    let stream = AssistantMessageEventStream::with_capture_blocks(true);
    let sink = stream.clone();
    let model = model.clone();
    let context = resolved_context;
    let options = options.unwrap_or_default();
    tokio::spawn(async move { run_stream(model, context, options, sink).await });
    stream
}

pub fn stream_simple(
    model: &Model,
    context: &Context,
    options: Option<SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    let resolved_context = crate::types::transcript::resolve_provider_context(context, false);
    let context = &resolved_context;
    let simple = options.unwrap_or_default();
    let mut base = match build_base_options(model, context, Some(&simple), None) {
        Ok(base) => base,
        Err(error) => return crate::utils::lazy::error_stream(model, &error.to_string()),
    };
    if let Some(tool_choice) = simple.tool_choice {
        base.extra
            .insert(TOOL_CHOICE_KEY.into(), json!(tool_choice_str(tool_choice)));
    }
    let requested = simple
        .reasoning
        .map(ModelThinkingLevel::from)
        .unwrap_or(ModelThinkingLevel::Off);
    let level = clamp_thinking_level(model, requested);
    if level == ModelThinkingLevel::Off {
        return stream(model, context, Some(base));
    }
    let thinking_level = match resolve_google_thinking_level(model, level) {
        Ok(thinking_level) => thinking_level,
        Err(message) => return crate::utils::lazy::error_stream(model, &message),
    };
    base.extra.insert(
        THINKING_LEVEL_KEY.into(),
        Value::String(thinking_level.as_str().to_owned()),
    );
    stream(model, context, Some(base))
}

fn create_output(model: &Model) -> AssistantMessage {
    AssistantMessage {
        failure_source: None,
        credential_served_recently: None,
        timing: None,
        error_cause: None,
        prompt_cache_breakpoint: None,
        prompt_cache_diagnostics: None,
        thinking_level: None,
        provider_diagnostic: None,
        content: Vec::new(),
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason: StopReason::Pending,
        stop_details: None,
        deferred: None,
        error_message: None,
        abort_source: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: crate::utils::diagnostics::now_ms(),
    }
}

fn build_request(
    model: &Model,
    context: &Context,
    options: &StreamOptions,
) -> Result<Value, String> {
    let system_instruction = context.system_prompt.clone().unwrap_or_default();
    let tools = context.tools.clone().unwrap_or_default();
    let thinking_level = option_thinking_level(options);

    let mut generation_config = Map::new();
    if let Some(level) = &thinking_level {
        generation_config.insert("thinking_level".into(), Value::String(level.clone()));
        generation_config.insert("thinking_summaries".into(), Value::String("auto".into()));
    }
    if let Some(max_tokens) = options.max_tokens {
        generation_config.insert("max_output_tokens".into(), Value::from(max_tokens));
    }
    if !tools.is_empty()
        && let Some(tool_choice) = option_tool_choice(options)
    {
        generation_config.insert("tool_choice".into(), Value::String(tool_choice));
    }

    let mut request = Map::new();
    request.insert("model".into(), Value::String(model.id.clone()));
    request.insert("store".into(), Value::Bool(false));
    request.insert("stream".into(), Value::Bool(true));
    if !system_instruction.is_empty() {
        request.insert(
            "system_instruction".into(),
            Value::String(sanitize_surrogates(&system_instruction).into_owned()),
        );
    }
    if !tools.is_empty() {
        let mut declarations = Vec::with_capacity(tools.len());
        for tool in &tools {
            let parameters = get_json_schema_tool_parameters(tool, Some(false))
                .map_err(|error| error.to_string())?;
            declarations.push(json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": parameters,
            }));
        }
        request.insert("tools".into(), Value::Array(declarations));
    }
    if !generation_config.is_empty() {
        request.insert("generation_config".into(), Value::Object(generation_config));
    }
    request.insert(
        "input".into(),
        Value::Array(convert_messages(model, context)?),
    );
    Ok(Value::Object(request))
}

/// The transcript as Interactions steps. Signed thought steps are kept only for the same model.
fn convert_messages(model: &Model, context: &Context) -> Result<Vec<Value>, String> {
    let messages = transform_messages(
        crate::types::transcript::without_initial_system_message(&context.messages),
        model,
        None,
        &TransformMessagesOptions::default(),
    );
    let mut steps: Vec<Value> = Vec::new();
    for message in &messages {
        match message {
            Message::User(user) => {
                let content: Vec<Value> = match &user.content {
                    crate::types::UserContent::Text(text) => {
                        vec![
                            json!({ "type": "text", "text": sanitize_surrogates(text).into_owned() }),
                        ]
                    }
                    crate::types::UserContent::Blocks(blocks) => {
                        blocks.iter().filter_map(convert_content).collect()
                    }
                };
                if !content.is_empty() {
                    steps.push(json!({ "type": "user_input", "content": content }));
                }
            }
            Message::Assistant(assistant) => {
                let mut signed = false;
                for block in &assistant.content {
                    match block {
                        ContentBlock::Thinking(thinking) => {
                            signed |= thinking
                                .thinking_signature
                                .as_deref()
                                .is_some_and(|signature| !signature.is_empty());
                            let mut step = Map::new();
                            step.insert("type".into(), Value::String("thought".into()));
                            if let Some(signature) = thinking
                                .thinking_signature
                                .as_deref()
                                .filter(|signature| !signature.is_empty())
                            {
                                step.insert(
                                    "signature".into(),
                                    Value::String(signature.to_owned()),
                                );
                            }
                            if !thinking.thinking.trim().is_empty() {
                                step.insert(
                                    "summary".into(),
                                    json!([{
                                        "type": "text",
                                        "text": sanitize_surrogates(&thinking.thinking).into_owned(),
                                    }]),
                                );
                            }
                            steps.push(Value::Object(step));
                        }
                        ContentBlock::Text(text) => {
                            if text.text.is_empty() {
                                continue;
                            }
                            let part = json!({ "type": "text", "text": sanitize_surrogates(&text.text).into_owned() });
                            if let Some(Value::Object(previous)) = steps.last_mut()
                                && previous.get("type").and_then(Value::as_str)
                                    == Some("model_output")
                            {
                                if let Some(Value::Array(content)) = previous.get_mut("content") {
                                    content.push(part);
                                }
                            } else {
                                steps.push(json!({ "type": "model_output", "content": [part] }));
                            }
                        }
                        ContentBlock::ToolCall(tool_call) => {
                            // A function call of the current turn needs a signed thought step
                            // before it, e.g. after a switch from another model mid tool loop;
                            // Google's sentinel skips that check.
                            if !signed {
                                steps.push(json!({ "type": "thought", "signature": SKIP_THOUGHT_SIGNATURE }));
                                signed = true;
                            }
                            steps.push(json!({
                                "type": "function_call",
                                "id": tool_call.id,
                                "name": tool_call.name,
                                "arguments": Value::Object(tool_call.arguments.clone()),
                            }));
                        }
                        _ => {}
                    }
                }
            }
            Message::ToolResult(result) => {
                let images: Vec<Value> = result
                    .content
                    .iter()
                    .filter(|block| matches!(block, ContentBlock::Image(_)))
                    .filter_map(convert_content)
                    .collect();
                let text = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let value = if images.is_empty() {
                    Value::String(sanitize_surrogates(&text).into_owned())
                } else {
                    let mut parts = Vec::with_capacity(images.len() + 1);
                    if !text.is_empty() {
                        parts.push(json!({ "type": "text", "text": sanitize_surrogates(&text).into_owned() }));
                    }
                    parts.extend(images);
                    Value::Array(parts)
                };
                let mut step = Map::new();
                step.insert("type".into(), Value::String("function_result".into()));
                step.insert("call_id".into(), Value::String(result.tool_call_id.clone()));
                step.insert("name".into(), Value::String(result.tool_name.clone()));
                step.insert("result".into(), value);
                if result.is_error {
                    step.insert("is_error".into(), Value::Bool(true));
                }
                steps.push(Value::Object(step));
            }
            _ => {}
        }
    }
    Ok(steps)
}

fn convert_content(block: &ContentBlock) -> Option<Value> {
    match block {
        ContentBlock::Text(text) => {
            Some(json!({ "type": "text", "text": sanitize_surrogates(&text.text).into_owned() }))
        }
        ContentBlock::Image(image) => Some(json!({
            "type": "image",
            "mime_type": image.mime_type,
            "data": image.data,
        })),
        _ => None,
    }
}

/// Builds the assistant message from step events and emits the stream events.
struct StepConverter {
    /// Final interaction status, set by `interaction.completed`.
    status: Option<String>,
    /// Content index of each open step, keyed by the step index on the wire.
    blocks: HashMap<i64, usize>,
    tool_arguments: HashMap<i64, String>,
}

impl StepConverter {
    fn new() -> Self {
        Self {
            status: None,
            blocks: HashMap::new(),
            tool_arguments: HashMap::new(),
        }
    }

    fn handle(
        &mut self,
        event: &Value,
        model: &Model,
        output: &mut AssistantMessage,
        sink: &AssistantMessageEventStream,
    ) -> Result<(), GoogleInteractionsFailure> {
        let event_type = event
            .get("event_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        match event_type {
            "step.start" => {
                let index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                if let Some(step) = event.get("step").filter(|step| step.is_object()) {
                    self.start(index, step, output, sink);
                }
            }
            "step.delta" => {
                let index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                if let Some(delta) = event.get("delta").filter(|delta| delta.is_object()) {
                    self.delta(index, delta, output, sink);
                }
            }
            "step.stop" => {
                let index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                self.stop(index, output, sink);
            }
            "interaction.completed" => {
                let interaction = event.get("interaction").cloned().unwrap_or(Value::Null);
                if let Some(id) = interaction
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    && output.response_id.is_none()
                {
                    output.response_id = Some(id.to_owned());
                }
                if let Some(usage) = interaction.get("usage").filter(|usage| usage.is_object()) {
                    self.set_usage(usage, model, output);
                }
                self.status = interaction
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            "error" => {
                let error =
                    classify_google_interactions_stream_error(event.get("error"), &model.id);
                return Err(GoogleInteractionsFailure::Message(error.message));
            }
            _ => {}
        }
        Ok(())
    }

    fn start(
        &mut self,
        index: i64,
        step: &Value,
        output: &mut AssistantMessage,
        sink: &AssistantMessageEventStream,
    ) {
        let step_type = step.get("type").and_then(Value::as_str).unwrap_or("");
        if step_type == "thought" {
            let signature = step
                .get("signature")
                .and_then(Value::as_str)
                .filter(|signature| !signature.is_empty())
                .map(str::to_owned);
            output.content.push(ContentBlock::Thinking(ThinkingContent {
                thinking: String::new(),
                thinking_signature: signature,
                ..Default::default()
            }));
            let content_index = output.content.len() - 1;
            self.blocks.insert(index, content_index);
            sink.push(AssistantMessageEvent::ThinkingStart {
                content_index,
                partial: output.clone(),
            });
        } else if step_type == "model_output" {
            output.content.push(ContentBlock::text(""));
            let content_index = output.content.len() - 1;
            self.blocks.insert(index, content_index);
            sink.push(AssistantMessageEvent::TextStart {
                content_index,
                partial: output.clone(),
            });
        } else if step_type == "function_call" {
            output.content.push(ContentBlock::ToolCall(ToolCall {
                id: step
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                name: step
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                arguments: Map::new(),
                ..Default::default()
            }));
            let content_index = output.content.len() - 1;
            self.blocks.insert(index, content_index);
            self.tool_arguments.insert(index, String::new());
            sink.push(AssistantMessageEvent::ToolcallStart {
                content_index,
                partial: output.clone(),
            });
        }
        // Server-side tool steps are never requested, so they are not shown.
    }

    fn delta(
        &mut self,
        index: i64,
        delta: &Value,
        output: &mut AssistantMessage,
        sink: &AssistantMessageEventStream,
    ) {
        let Some(&content_index) = self.blocks.get(&index) else {
            return;
        };
        let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
        if delta_type == "text" {
            let piece = delta
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if let Some(ContentBlock::Text(text)) = output.content.get_mut(content_index) {
                text.text.push_str(&piece);
            }
            sink.push(AssistantMessageEvent::TextDelta {
                content_index,
                delta: piece,
                partial: output.clone(),
            });
        } else if delta_type == "thought_summary" {
            let text = delta
                .get("content")
                .and_then(|content| {
                    if content.get("type").and_then(Value::as_str) == Some("text") {
                        content.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .unwrap_or("")
                .to_owned();
            if text.is_empty() {
                return;
            }
            if let Some(ContentBlock::Thinking(thinking)) = output.content.get_mut(content_index) {
                thinking.thinking.push_str(&text);
            }
            sink.push(AssistantMessageEvent::ThinkingDelta {
                content_index,
                delta: text,
                partial: output.clone(),
            });
        } else if delta_type == "thought_signature" {
            if let Some(ContentBlock::Thinking(thinking)) = output.content.get_mut(content_index) {
                let piece = delta.get("signature").and_then(Value::as_str).unwrap_or("");
                let current = thinking.thinking_signature.take().unwrap_or_default();
                thinking.thinking_signature = Some(format!("{current}{piece}"));
            }
        } else if delta_type == "arguments_delta" {
            let arguments = delta
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if arguments.is_empty() {
                return;
            }
            let text = format!(
                "{}{arguments}",
                self.tool_arguments.get(&index).cloned().unwrap_or_default()
            );
            self.tool_arguments.insert(index, text.clone());
            let parsed = parse_streaming_json(Some(&text));
            if let Some(ContentBlock::ToolCall(call)) = output.content.get_mut(content_index) {
                call.arguments = parsed.as_object().cloned().unwrap_or_default();
            }
            sink.push(AssistantMessageEvent::ToolcallDelta {
                content_index,
                delta: arguments,
                partial: output.clone(),
            });
        }
    }

    fn stop(
        &mut self,
        index: i64,
        output: &mut AssistantMessage,
        sink: &AssistantMessageEventStream,
    ) {
        let Some(content_index) = self.blocks.remove(&index) else {
            return;
        };
        let Some(block) = output.content.get(content_index).cloned() else {
            return;
        };
        match block {
            ContentBlock::Text(text) => {
                sink.push(AssistantMessageEvent::TextEnd {
                    content_index,
                    content: text.text,
                    partial: output.clone(),
                });
            }
            ContentBlock::Thinking(thinking) => {
                sink.push(AssistantMessageEvent::ThinkingEnd {
                    content_index,
                    content: thinking.thinking,
                    partial: output.clone(),
                });
            }
            ContentBlock::ToolCall(mut call) => {
                let accumulated = self.tool_arguments.remove(&index);
                let parsed = parse_streaming_json(accumulated.as_deref());
                call.arguments = parsed.as_object().cloned().unwrap_or_default();
                if let Some(ContentBlock::ToolCall(target)) = output.content.get_mut(content_index)
                {
                    target.arguments = call.arguments.clone();
                }
                sink.push(AssistantMessageEvent::ToolcallEnd {
                    content_index,
                    tool_call: call,
                    partial: output.clone(),
                });
            }
            _ => {}
        }
    }

    fn set_usage(&self, usage: &Value, model: &Model, output: &mut AssistantMessage) {
        let cached = usage
            .get("total_cached_tokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(0.0) as u64;
        let thought = usage
            .get("total_thought_tokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(0.0) as u64;
        let total_input = usage
            .get("total_input_tokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(0.0) as u64;
        let total_output = usage
            .get("total_output_tokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(0.0) as u64;
        let mut next = Usage {
            input: total_input.saturating_sub(cached),
            output: total_output.saturating_add(thought),
            cache_read: cached,
            cache_write: 0,
            total_tokens: usage
                .get("total_tokens")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .max(0.0) as u64,
            ..Usage::default()
        };
        calculate_cost(model, &mut next);
        output.usage = next;
    }
}

fn map_status(status: &str) -> StopReason {
    match status {
        "completed" => StopReason::Stop,
        "requires_action" => StopReason::ToolUse,
        "incomplete" => StopReason::Length,
        _ => StopReason::Error,
    }
}

fn done_reason(stop_reason: StopReason) -> DoneReason {
    match stop_reason {
        StopReason::Length => DoneReason::Length,
        StopReason::ToolUse => DoneReason::ToolUse,
        StopReason::Deferred => DoneReason::Deferred,
        _ => DoneReason::Stop,
    }
}

fn find_event_boundary(buffer: &str) -> Option<(usize, usize)> {
    let bytes = buffer.as_bytes();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == b'\r'
            && bytes[index + 1] == b'\n'
            && index + 3 < bytes.len()
            && bytes[index + 2] == b'\r'
            && bytes[index + 3] == b'\n'
        {
            return Some((index, 4));
        }
        if bytes[index] == b'\n' && bytes[index + 1] == b'\n' {
            return Some((index, 2));
        }
        if bytes[index] == b'\r' && bytes[index + 1] == b'\r' {
            return Some((index, 2));
        }
        index += 1;
    }
    None
}

fn parse_sse_event(raw: &str) -> Result<Option<Value>, GoogleInteractionsFailure> {
    let data = raw
        .split(['\r', '\n'])
        .filter(|line| line.starts_with("data:"))
        .map(|line| line[5..].trim_start())
        .collect::<Vec<_>>()
        .join("\n");
    let data = data.trim();
    // Google sends `[DONE]` after `interaction.completed`.
    if data.is_empty() || data == "[DONE]" {
        return Ok(None);
    }
    serde_json::from_str::<Value>(data)
        .map(Some)
        .map_err(|error| GoogleInteractionsFailure::Message(error.to_string()))
}

async fn process_sse_raw(
    raw: &str,
    converter: &mut StepConverter,
    model: &Model,
    options: &StreamOptions,
    output: &mut AssistantMessage,
    sink: &AssistantMessageEventStream,
) -> Result<(), GoogleInteractionsFailure> {
    let Some(event) = parse_sse_event(raw)? else {
        return Ok(());
    };
    options
        .observe_provider_stream_event(&event, model)
        .await
        .map_err(GoogleInteractionsFailure::Message)?;
    converter.handle(&event, model, output, sink)
}

async fn run_stream(
    model: Model,
    context: Context,
    options: StreamOptions,
    sink: AssistantMessageEventStream,
) {
    let mut output = create_output(&model);
    let outcome = drive(&model, &context, &options, &mut output, &sink).await;
    if let Err(error) = outcome {
        let aborted = options
            .request
            .signal
            .as_ref()
            .is_some_and(AbortSignal::aborted);
        output.stop_reason = if aborted {
            StopReason::Aborted
        } else {
            StopReason::Error
        };
        output.error_message = Some(error.message());
        if output.provider_diagnostic.is_none() {
            output.provider_diagnostic =
                crate::utils::event_stream::StreamError::diagnostic_from_status(error.status());
        }
        sink.push(AssistantMessageEvent::Error {
            reason: if aborted {
                ErrorReason::Aborted
            } else {
                ErrorReason::Error
            },
            error: output.clone(),
        });
        sink.end(None);
    }
}

async fn drive(
    model: &Model,
    context: &Context,
    options: &StreamOptions,
    output: &mut AssistantMessage,
    sink: &AssistantMessageEventStream,
) -> Result<(), GoogleInteractionsFailure> {
    let has_authorization = options.request.headers.as_ref().is_some_and(|headers| {
        headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("authorization"))
    });
    if !has_authorization {
        return Err(GoogleInteractionsFailure::Message(format!(
            "No credentials for provider: {}",
            model.provider
        )));
    }
    let url = format!(
        "{}/interactions:createPerUserQuota",
        model.base_url.trim_end_matches('/')
    );
    let mut payload =
        build_request(model, context, options).map_err(GoogleInteractionsFailure::Message)?;
    if let Some(next_payload) = options
        .request
        .apply_payload_hook(&payload, model, None)
        .await
        .map_err(GoogleInteractionsFailure::Message)?
    {
        payload = next_payload;
    }
    let body = serde_json::to_string(&payload)
        .map_err(|error| GoogleInteractionsFailure::Message(error.to_string()))?;

    let mut headers = ProviderHeaders::new();
    headers.insert("User-Agent".to_owned(), Some(get_pi_user_agent()));
    for (name, value) in model.headers.iter().flatten() {
        headers.insert(name.clone(), Some(value.clone()));
    }
    headers.insert("accept".to_owned(), Some("text/event-stream".to_owned()));
    headers.insert(
        "content-type".to_owned(),
        Some("application/json".to_owned()),
    );
    let record =
        merge_provider_headers_to_record(&[Some(&headers), options.request.headers.as_ref()])
            .unwrap_or_default();
    let mut request_headers = reqwest::header::HeaderMap::new();
    for (name, value) in record {
        if let Ok(name) = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            && let Ok(value) = reqwest::header::HeaderValue::from_str(&value)
        {
            request_headers.insert(name, value);
        }
    }

    let client = options
        .request
        .fetch
        .clone()
        .unwrap_or_else(crate::utils::http_client::shared_http_client);
    let attempt_url = url.clone();
    let attempt_body = body.clone();
    let attempt_headers = request_headers.clone();
    let request_options = options.request.clone();
    let attempt_model = model.clone();
    let model_id = model.id.clone();
    let response = retry_provider_request(
        move || {
            let client = client.clone();
            let url = attempt_url.clone();
            let body = attempt_body.clone();
            let headers = attempt_headers.clone();
            let request_options = request_options.clone();
            let attempt_model = attempt_model.clone();
            let model_id = model_id.clone();
            async move {
                let request = client.post(&url).headers(headers).body(body);
                let header_timeout_ms = request_options
                    .timeout_ms
                    .filter(|timeout| *timeout > 0);
                let send = async {
                    match header_timeout_ms {
                        Some(timeout_ms) => tokio::time::timeout(
                            Duration::from_millis(timeout_ms),
                            request.send(),
                        )
                        .await
                        .map_err(|_| {
                            GoogleInteractionsFailure::Message(format!(
                                "Google response headers timed out after {timeout_ms}ms"
                            ))
                        })?
                        .map_err(|error| GoogleInteractionsFailure::Message(error.to_string())),
                        None => request
                            .send()
                            .await
                            .map_err(|error| GoogleInteractionsFailure::Message(error.to_string())),
                    }
                };
                let response = match &request_options.signal {
                    Some(signal) => {
                        tokio::select! {
                            biased;
                            () = signal.cancelled() => return Err(GoogleInteractionsFailure::Message("Request was aborted".to_owned())),
                            result = send => result?,
                        }
                    }
                    None => send.await?,
                };
                request_options
                    .apply_response_hook(
                        &ProviderResponse {
                            status: response.status().as_u16(),
                            headers: headers_to_record(response.headers()),
                        },
                        &attempt_model,
                    )
                    .await
                    .map_err(GoogleInteractionsFailure::Message)?;
                if !response.status().is_success() {
                    let status = response.status().as_u16();
                    let response_headers = response.headers().clone();
                    let response_body = response
                        .text()
                        .await
                        .map_err(|error| GoogleInteractionsFailure::Message(error.to_string()))?;
                    let error = classify_google_interactions_error(
                        status,
                        &response_headers,
                        &response_body,
                        &model_id,
                    );
                    return Err(if error.is_final {
                        GoogleInteractionsFailure::Message(error.message)
                    } else {
                        GoogleInteractionsFailure::Http {
                            status,
                            headers: response_headers,
                            message: error.message,
                        }
                    });
                }
                Ok(response)
            }
        },
        &ProviderRetryOptions {
            max_retries: options.request.max_retries,
            max_retry_delay_ms: options.request.max_retry_delay_ms,
            signal: options.request.signal.clone(),
        },
    )
    .await
    .map_err(|error| match error {
        ProviderRetryError::Request(error) => error,
        ProviderRetryError::RetryDelay { message, .. } => {
            GoogleInteractionsFailure::Message(message)
        }
        ProviderRetryError::Aborted => {
            GoogleInteractionsFailure::Message("Request was aborted".to_owned())
        }
    })?;

    sink.push(AssistantMessageEvent::Start {
        partial: output.clone(),
    });
    let mut converter = StepConverter::new();
    let mut stream = response.bytes_stream();
    let mut decoder = Utf8ChunkDecoder::default();
    let mut buffer = String::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| GoogleInteractionsFailure::Message(error.to_string()))?;
        // A keepalive frame decodes to no event; the count keeps the idle bound re-armed while the
        // provider is still sending bytes.
        sink.note_provider_chunk();
        decoder.push(&chunk, &mut buffer);
        while converter.status.is_none() {
            let Some((index, length)) = find_event_boundary(&buffer) else {
                break;
            };
            let raw: String = buffer[..index].to_owned();
            buffer = buffer[index + length..].to_owned();
            process_sse_raw(&raw, &mut converter, model, options, output, sink).await?;
        }
        if converter.status.is_some() {
            break;
        }
    }
    if converter.status.is_none() {
        decoder.finish(&mut buffer);
        while converter.status.is_none() {
            let Some((index, length)) = find_event_boundary(&buffer) else {
                break;
            };
            let raw: String = buffer[..index].to_owned();
            buffer = buffer[index + length..].to_owned();
            process_sse_raw(&raw, &mut converter, model, options, output, sink).await?;
        }
        if converter.status.is_none() && !buffer.trim().is_empty() {
            process_sse_raw(&buffer, &mut converter, model, options, output, sink).await?;
        }
    }

    if options
        .request
        .signal
        .as_ref()
        .is_some_and(AbortSignal::aborted)
    {
        return Err(GoogleInteractionsFailure::Message(
            "Request was aborted".to_owned(),
        ));
    }
    // A stream that closes before interaction.completed is an interrupted turn, not a short
    // answer.
    let Some(status) = converter.status.clone() else {
        return Err(GoogleInteractionsFailure::Message(
            "Google stream ended before interaction.completed".to_owned(),
        ));
    };
    output.raw_stop_reason = Some(status.clone());
    let reason = map_status(&status);
    if reason == StopReason::Error {
        return Err(GoogleInteractionsFailure::Message(format!(
            "Interaction ended with status {status}"
        )));
    }
    output.stop_reason = reason;
    sink.push(AssistantMessageEvent::Done {
        reason: done_reason(reason),
        message: output.clone(),
    });
    sink.end(Some(output.clone()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        TextContent, ThinkingLevel, Tool, ToolResultMessage, UserContent, UserMessage,
    };
    use std::sync::{Arc, Mutex};

    struct RecordedRequest {
        body: Value,
    }

    async fn start_api(events: Vec<Value>) -> (String, Arc<Mutex<Vec<RecordedRequest>>>) {
        let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let mut sse = String::new();
        for event in events {
            sse.push_str(&format!("data: {event}\n\n"));
        }
        sse.push_str("data: [DONE]\n\n");
        let sse = Arc::new(sse);
        let sink = requests.clone();
        let router = axum::Router::new().fallback(axum::routing::post(
            move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let sink = sink.clone();
                let sse = sse.clone();
                async move {
                    let parsed: Value = serde_json::from_slice(&body).expect("JSON request body");
                    assert_eq!(
                        headers
                            .get("content-type")
                            .and_then(|value| value.to_str().ok()),
                        Some("application/json")
                    );
                    sink.lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(RecordedRequest { body: parsed });
                    ([("content-type", "text/event-stream")], (*sse).clone())
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind api");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (format!("http://{address}/v1beta"), requests)
    }

    fn plan_model(base_url: &str) -> Model {
        let mut model = crate::models_generated::get_builtin_provider_models("google")
            .expect("models")[0]
            .clone();
        model.id = "gemini-4-neon".into();
        model.api = "google-interactions".into();
        model.provider = "google-per-user-quota".into();
        model.base_url = base_url.into();
        model.reasoning = true;
        model.thinking_level_map = Some(
            [
                (ModelThinkingLevel::Off, None),
                (ModelThinkingLevel::Minimal, None),
                (ModelThinkingLevel::Low, Some("LOW".to_owned())),
                (ModelThinkingLevel::Xhigh, Some("XHIGH".to_owned())),
                (ModelThinkingLevel::Max, None),
            ]
            .into_iter()
            .collect(),
        );
        model
    }

    fn claude_tool_turn_context(model: &Model) -> Context {
        let mut assistant = create_output(model);
        assistant.api = "anthropic-messages".into();
        assistant.provider = "anthropic".into();
        assistant.model = "claude".into();
        assistant.content = vec![
            ContentBlock::Thinking(ThinkingContent {
                thinking: "private plan".into(),
                thinking_signature: Some("foreign".into()),
                ..Default::default()
            }),
            ContentBlock::ToolCall(ToolCall {
                id: "t1".into(),
                name: "read".into(),
                arguments: Map::new(),
                thought_signature: Some("foreign".into()),
                ..Default::default()
            }),
        ];
        assistant.stop_reason = StopReason::ToolUse;
        assistant.timestamp = 2;
        Context {
            system_prompt: Some("Be brief.".into()),
            tools: Some(vec![Tool {
                name: "read".into(),
                description: "Read a file".into(),
                parameters: json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"],
                }),
                output_schema: None,
                freeform: None,
                constrained_sampling: None,
            }]),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Read a.txt".into()),
                    timestamp: 1,
                    client_message_id: None,
                    details: None,
                }),
                Message::Assistant(Arc::new(assistant)),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "t1".into(),
                    tool_name: "read".into(),
                    content: vec![ContentBlock::Text(TextContent {
                        text: "file contents".into(),
                        ..Default::default()
                    })],
                    details: None,
                    usage: None,
                    nested_calls: None,
                    added_tool_names: None,
                    is_error: false,
                    timestamp: 3,
                }),
            ],
            active_tool_names: None,
        }
    }

    // senpi#8812: switch mid-tool loop without exposing Claude's reasoning as model output.
    #[tokio::test]
    async fn replays_a_claude_tool_turn_with_the_target_effort() {
        for (reasoning, expected) in [(None, "low"), (Some(ThinkingLevel::Max), "xhigh")] {
            let (base_url, requests) = start_api(vec![json!({
                "event_type": "interaction.completed",
                "interaction": { "id": "i-1", "status": "completed" },
            })])
            .await;
            let model = plan_model(&base_url);
            let context = claude_tool_turn_context(&model);
            let mut headers = ProviderHeaders::new();
            headers.insert("Authorization".into(), Some("Bearer test-token".into()));
            let stream_options = StreamOptions {
                request: crate::types::ProviderRequestOptions {
                    headers: Some(headers),
                    max_retries: Some(0),
                    ..Default::default()
                },
                ..Default::default()
            };
            let message = tokio::time::timeout(
                Duration::from_secs(10),
                stream_simple(
                    &model,
                    &context,
                    Some(SimpleStreamOptions {
                        stream: stream_options,
                        reasoning,
                        ..Default::default()
                    }),
                )
                .result(),
            )
            .await
            .expect("bounded result")
            .expect("result");
            assert_eq!(message.stop_reason, StopReason::Stop, "{expected}");
            let requests = requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let request = &requests.first().expect("request").body;
            assert_eq!(
                request["generation_config"]["thinking_level"],
                json!(expected)
            );
            let input = request["input"].as_array().expect("input array");
            assert_eq!(input.len(), 4, "{expected}");
            assert_eq!(input[0]["type"], "user_input");
            assert_eq!(
                input[1],
                json!({ "type": "thought", "signature": SKIP_THOUGHT_SIGNATURE })
            );
            assert_eq!(input[2]["type"], "function_call");
            assert_eq!(input[2]["id"], "t1");
            assert_eq!(input[3]["type"], "function_result");
            assert_eq!(input[3]["call_id"], "t1");
            assert_eq!(input[3]["result"], "file contents");
        }
    }
}
