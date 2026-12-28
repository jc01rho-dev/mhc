//! Google per-user quota (Google AI Ultra) Interactions API stream adapter.

use std::collections::HashMap;

use futures::StreamExt;
use serde_json::{Map, Value, json};

use crate::api::google_interactions_errors::{
    GoogleInteractionsErrorInput, classify_google_interactions_error,
    classify_google_interactions_stream_error,
};
use crate::api::simple_options::build_base_options;
use crate::models::{calculate_cost, clamp_thinking_level};
use crate::types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Context, DoneReason, ErrorReason,
    Message, Model, ModelThinkingLevel, SimpleStreamOptions, StopReason, StreamOptions,
    TextContent, ThinkingContent, ToolCall, ToolChoice, TranscriptContext, Usage,
};
use crate::utils::diagnostics::now_ms;
use crate::utils::error_body::{
    SdkErrorShape, ThrownProviderError, format_provider_error, normalize_provider_error,
};
use crate::utils::event_stream::AssistantMessageEventStream;
use crate::utils::headers::{headers_to_record, merge_provider_headers_to_record};
use crate::utils::json_parse::{StreamingJsonAccumulator, should_reparse_streaming_json};
use crate::utils::pi_user_agent::get_pi_user_agent;
use crate::utils::provider_retry::{
    ProviderErrorStatus, ProviderRequestError, ProviderRetryError, ProviderRetryOptions,
    retry_provider_request,
};
use crate::utils::sanitize_unicode::sanitize_surrogates;
use crate::utils::text::get_system_message_text;
use crate::utils::transcript::{
    collapse_system_messages, get_current_tools, get_initial_system_message,
    without_initial_system_message,
};

pub const TOOL_CHOICE_KEY: &str = "toolChoice";
pub const THINKING_LEVEL_KEY: &str = "thinkingLevel";

#[cfg(test)]
#[path = "google_interactions_tests.rs"]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoogleInteractionsThinkingLevel {
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

impl GoogleInteractionsThinkingLevel {
    fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }
}

fn level_for(
    model: &Model,
    level: ModelThinkingLevel,
) -> Result<GoogleInteractionsThinkingLevel, String> {
    use GoogleInteractionsThinkingLevel as G;
    let resolved = crate::api::google_shared::resolve_google_thinking_level(model, level)?;
    Ok(match resolved {
        crate::api::google_shared::ResolvedGoogleThinkingLevel::Minimal => G::Minimal,
        crate::api::google_shared::ResolvedGoogleThinkingLevel::Low => G::Low,
        crate::api::google_shared::ResolvedGoogleThinkingLevel::Medium => G::Medium,
        crate::api::google_shared::ResolvedGoogleThinkingLevel::High => G::High,
        crate::api::google_shared::ResolvedGoogleThinkingLevel::Xhigh => G::Xhigh,
    })
}

pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<StreamOptions>,
) -> AssistantMessageEventStream {
    let context = crate::types::transcript::resolve_provider_context(context, false);
    let stream = AssistantMessageEventStream::with_capture_blocks(true);
    let sink = stream.clone();
    let model = model.clone();
    let options = options.unwrap_or_default();
    tokio::spawn(async move {
        run_stream(model, context, options, sink).await;
    });
    stream
}

pub fn stream_simple(
    model: &Model,
    context: &Context,
    options: Option<SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    let context = crate::types::transcript::resolve_provider_context(context, false);
    let simple = options.unwrap_or_default();
    let mut base = match build_base_options(model, &context, Some(&simple), None) {
        Ok(base) => base,
        Err(error) => return crate::utils::lazy::error_stream(model, &error.to_string()),
    };
    if let Some(choice) = simple.tool_choice {
        base.extra.insert(
            TOOL_CHOICE_KEY.into(),
            Value::String(
                match choice {
                    ToolChoice::Auto => "auto",
                    ToolChoice::None => "none",
                }
                .into(),
            ),
        );
    }
    let level = clamp_thinking_level(
        model,
        simple
            .reasoning
            .map(Into::into)
            .unwrap_or(ModelThinkingLevel::Off),
    );
    if level != ModelThinkingLevel::Off {
        match level_for(model, level) {
            Ok(level) => {
                base.extra.insert(
                    THINKING_LEVEL_KEY.into(),
                    Value::String(level.as_str().into()),
                );
            }
            Err(error) => return crate::utils::lazy::error_stream(model, &error),
        }
    }
    stream(model, &context, Some(base))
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
        timestamp: now_ms(),
    }
}

async fn run_stream(
    model: Model,
    context: Context,
    options: StreamOptions,
    sink: AssistantMessageEventStream,
) {
    let mut output = create_output(&model);
    if let Err(error) = drive(&model, &context, &options, &mut output, &sink).await {
        let aborted = options
            .request
            .signal
            .as_ref()
            .is_some_and(|signal| signal.aborted());
        output.stop_reason = if aborted {
            StopReason::Aborted
        } else {
            StopReason::Error
        };
        output.error_message = Some(format_provider_error(
            &normalize_provider_error(&ThrownProviderError::Error(Box::new(SdkErrorShape {
                message: error.to_string(),
                ..Default::default()
            }))),
            None,
        ));
        sink.push(AssistantMessageEvent::Error {
            reason: if aborted {
                ErrorReason::Aborted
            } else {
                ErrorReason::Error
            },
            error: output,
        });
    }
}

#[derive(Debug)]
enum InteractionError {
    Message(String),
    Http {
        status: u16,
        headers: reqwest::header::HeaderMap,
        message: String,
    },
}
impl std::fmt::Display for InteractionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(s) => f.write_str(s),
            Self::Http { message, .. } => f.write_str(message),
        }
    }
}
impl ProviderRequestError for InteractionError {
    fn provider_status(&self) -> Option<ProviderErrorStatus<'_>> {
        match self {
            Self::Http {
                status, headers, ..
            } => Some(ProviderErrorStatus {
                status: Some(*status),
                headers: Some(headers),
            }),
            _ => None,
        }
    }
}

async fn drive(
    model: &Model,
    context: &Context,
    options: &StreamOptions,
    output: &mut AssistantMessage,
    sink: &AssistantMessageEventStream,
) -> Result<(), InteractionError> {
    let defaults = [
        ("User-Agent".to_owned(), Some(get_pi_user_agent())),
        ("accept".to_owned(), Some("text/event-stream".to_owned())),
        (
            "content-type".to_owned(),
            Some("application/json".to_owned()),
        ),
    ]
    .into_iter()
    .collect();
    let model_headers = model.headers.as_ref().map(|headers| {
        headers
            .iter()
            .map(|(name, value)| (name.clone(), Some(value.clone())))
            .collect()
    });
    let headers = merge_provider_headers_to_record(&[
        Some(&defaults),
        model_headers.as_ref(),
        options.request.headers.as_ref(),
    ])
    .unwrap_or_default();
    // The credential is the Authorization the request is sent with: model headers count, and a
    // request header set to `None` deletes theirs.
    if !headers
        .iter()
        .any(|(name, value)| name.eq_ignore_ascii_case("authorization") && !value.is_empty())
    {
        return Err(InteractionError::Message(format!(
            "No credentials for provider: {}",
            model.provider
        )));
    }
    let context = collapse_system_messages(&crate::types::transcript::normalize_context(context));
    let mut payload = build_request(model, &context, options)?;
    if let Some(next) = options
        .request
        .apply_payload_hook(&payload, model, None)
        .await
        .map_err(InteractionError::Message)?
    {
        payload = next;
    }
    let url = format!(
        "{}/interactions:createPerUserQuota",
        model.base_url.trim_end_matches('/')
    );
    let client = options
        .request
        .fetch
        .clone()
        .unwrap_or_else(crate::utils::http_client::shared_http_client);
    let response = retry_provider_request(|| {
        let client = client.clone(); let url = url.clone(); let payload = payload.clone(); let headers = headers.clone();
        async move {
            let mut request = client.post(url).json(&payload);
            for (name, value) in headers { request = request.header(name, value); }
            let send = async {
                match options.request.timeout_ms.filter(|timeout| *timeout > 0) {
                    Some(timeout_ms) => tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), request.send())
                        .await
                        .map_err(|_| InteractionError::Message(format!("Google response headers timed out after {timeout_ms}ms")))?
                        .map_err(|error| InteractionError::Message(error.to_string())),
                    None => request.send().await.map_err(|error| InteractionError::Message(error.to_string())),
                }
            };
            let response = match &options.request.signal {
                Some(signal) => tokio::select! {
                    biased;
                    () = signal.cancelled() => return Err(InteractionError::Message("Request was aborted".into())),
                    result = send => result?,
                },
                None => send.await?,
            };
            options.request.apply_response_hook(&crate::types::ProviderResponse { status: response.status().as_u16(), headers: headers_to_record(response.headers()) }, model).await.map_err(InteractionError::Message)?;
            if !response.status().is_success() {
                let status = response.status().as_u16(); let headers = response.headers().clone();
                let body = match &options.request.signal {
                    Some(signal) => tokio::select! {
                        biased;
                        () = signal.cancelled() => return Err(InteractionError::Message("Request was aborted".into())),
                        body = response.text() => body,
                    },
                    None => response.text().await,
                }.map_err(|e| InteractionError::Message(e.to_string()))?;
                let classified = classify_google_interactions_error(GoogleInteractionsErrorInput { status, headers: Some(&headers), body: &body, model_id: &model.id });
                return if classified.is_final { Err(InteractionError::Message(classified.message)) } else { Err(InteractionError::Http { status, headers, message: classified.message }) };
            }
            Ok(response)
        }
    }, &ProviderRetryOptions { max_retries: options.request.max_retries, max_retry_delay_ms: options.request.max_retry_delay_ms, signal: options.request.signal.clone() }).await.map_err(|error| match error { ProviderRetryError::Request(error) => error, ProviderRetryError::RetryDelay { message, .. } => InteractionError::Message(message), ProviderRetryError::Aborted => InteractionError::Message("Request was aborted".into()) })?;
    sink.push(AssistantMessageEvent::Start {
        partial: output.clone(),
    });
    let mut converter = StepConverter::new(model, output, sink);
    let result: Result<(String, StopReason), InteractionError> = async {
        let mut body = response.bytes_stream();
        let mut decoder = crate::utils::utf8_stream::Utf8ChunkDecoder::default();
        let mut buffer = String::new();
        loop {
            let chunk = match &options.request.signal {
                Some(signal) => tokio::select! {
                    biased;
                    () = signal.cancelled() => return Err(InteractionError::Message("Request was aborted".into())),
                    chunk = body.next() => chunk,
                },
                None => body.next().await,
            };
            let Some(chunk) = chunk else { break };
            let chunk = chunk.map_err(|error| InteractionError::Message(error.to_string()))?;
            sink.note_provider_chunk();
            decoder.push(&chunk, &mut buffer);
            while let Some((index, length)) = find_sse_boundary(&buffer) {
                let raw = buffer[..index].to_owned();
                buffer.drain(..index + length);
                if let Some(event) = parse_sse_event(&raw)? {
                    options
                        .observe_provider_stream_event(&event, model)
                        .await
                        .map_err(InteractionError::Message)?;
                    converter.handle(&event)?;
                    if converter.status.is_some() {
                        break;
                    }
                }
            }
            if converter.status.is_some() {
                break;
            }
        }
        decoder.finish(&mut buffer);
        if converter.status.is_none()
            && !buffer.trim().is_empty()
            && let Some(event) = parse_sse_event(&buffer)?
        {
            options
                .observe_provider_stream_event(&event, model)
                .await
                .map_err(InteractionError::Message)?;
            converter.handle(&event)?;
        }
        if options
            .request
            .signal
            .as_ref()
            .is_some_and(|signal| signal.aborted())
        {
            return Err(InteractionError::Message("Request was aborted".into()));
        }
        let Some(status) = converter.status.clone() else {
            return Err(InteractionError::Message(
                "Google stream ended before interaction.completed".into(),
            ));
        };
        let stop_reason = match status.as_str() {
            "completed" => StopReason::Stop,
            "requires_action" => StopReason::ToolUse,
            "incomplete" => StopReason::Length,
            _ => StopReason::Error,
        };
        if stop_reason == StopReason::Error {
            return Err(InteractionError::Message(format!(
                "Interaction ended with status {status}"
            )));
        }
        Ok((status, stop_reason))
    }
    .await;
    converter.settle_open_tool_calls();
    let (status, stop_reason) = result?;
    output.raw_stop_reason = Some(status);
    output.stop_reason = stop_reason;
    sink.push(AssistantMessageEvent::Done {
        reason: match stop_reason {
            StopReason::ToolUse => DoneReason::ToolUse,
            StopReason::Length => DoneReason::Length,
            _ => DoneReason::Stop,
        },
        message: output.clone(),
    });
    Ok(())
}

fn build_request(
    model: &Model,
    context: &TranscriptContext,
    options: &StreamOptions,
) -> Result<Value, InteractionError> {
    let system = get_initial_system_message(&context.messages)
        .map(|message| get_system_message_text(&message.content, &message.sections))
        .unwrap_or_default();
    let tools = get_current_tools(&context.messages);
    let mut generation = Map::new();
    if let Some(level) = options
        .extra
        .get(THINKING_LEVEL_KEY)
        .and_then(Value::as_str)
    {
        generation.insert("thinking_level".into(), Value::String(level.into()));
        generation.insert("thinking_summaries".into(), Value::String("auto".into()));
    }
    if let Some(tokens) = options.max_tokens {
        generation.insert("max_output_tokens".into(), json!(tokens));
    }
    if !tools.is_empty()
        && let Some(choice) = options.extra.get(TOOL_CHOICE_KEY).and_then(Value::as_str)
    {
        generation.insert("tool_choice".into(), Value::String(choice.into()));
    }
    let tool_values = tools.iter().map(|tool| Ok(json!({"type":"function", "name":tool.name, "description":tool.description, "parameters":crate::api::constrained_sampling::get_json_schema_tool_parameters(tool, Some(false)).map_err(|e| InteractionError::Message(e.to_string()))?}))).collect::<Result<Vec<_>, InteractionError>>()?;
    let mut request = Map::new();
    request.insert("model".into(), Value::String(model.id.clone()));
    request.insert("store".into(), Value::Bool(false));
    request.insert("stream".into(), Value::Bool(true));
    request.insert(
        "input".into(),
        Value::Array(convert_messages(model, context)?),
    );
    if !system.is_empty() {
        request.insert(
            "system_instruction".into(),
            Value::String(sanitize_surrogates(&system).into_owned()),
        );
    }
    if !tools.is_empty() {
        request.insert("tools".into(), Value::Array(tool_values));
    }
    if !generation.is_empty() {
        request.insert("generation_config".into(), Value::Object(generation));
    }
    Ok(Value::Object(request))
}

type Step = Value;
const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";
fn convert_messages(
    model: &Model,
    context: &TranscriptContext,
) -> Result<Vec<Step>, InteractionError> {
    let messages = crate::api::transform_messages::transform_messages(
        without_initial_system_message(&context.messages),
        model,
        None,
        &crate::api::transform_messages::TransformMessagesOptions {
            preserve_thinking: Some(true),
            ..Default::default()
        },
    );
    let mut steps = Vec::new();
    for message in messages {
        match message {
            Message::User(message) => {
                let content = match message.content {
                    crate::types::UserContent::Text(text) => {
                        vec![json!({"type":"text","text":sanitize_surrogates(&text).into_owned()})]
                    }
                    crate::types::UserContent::Blocks(blocks) => blocks
                        .into_iter()
                        .map(|block| crate::utils::text::text_or_image(&block))
                        .filter_map(|block| match block {
                            ContentBlock::Text(text) => {
                                Some(json!({"type":"text","text":sanitize_surrogates(&text.text).into_owned()}))
                            }
                            ContentBlock::Image(image) => {
                                Some(json!({"type":"image","mime_type":image.mime_type,"data":image.data}))
                            }
                            _ => None,
                        })
                        .collect(),
                };
                if !content.is_empty() {
                    steps.push(json!({"type":"user_input","content":content}));
                }
            }
            Message::Assistant(message) => {
                let mut signed = false;
                for block in &message.content {
                    match block {
                        ContentBlock::Thinking(thinking) => {
                            signed |= thinking
                                .thinking_signature
                                .as_ref()
                                .is_some_and(|s| !s.is_empty());
                            let mut step = json!({"type":"thought"});
                            if let Some(signature) = &thinking.thinking_signature {
                                step["signature"] = json!(signature);
                            }
                            if !thinking.thinking.trim().is_empty() {
                                step["summary"] = json!([{"type":"text","text":sanitize_surrogates(&thinking.thinking).into_owned()}]);
                            }
                            steps.push(step);
                        }
                        ContentBlock::Text(text) if !text.text.is_empty() => {
                            if let Some(Value::Object(last)) = steps
                                .last_mut()
                                .filter(|last| last["type"] == "model_output")
                            {
                                if let Some(Value::Array(content)) = last.get_mut("content") {
                                    content.push(json!({"type":"text","text":sanitize_surrogates(&text.text).into_owned()}));
                                }
                            } else {
                                steps.push(json!({"type":"model_output","content":[{"type":"text","text":sanitize_surrogates(&text.text).into_owned()}]}));
                            }
                        }
                        ContentBlock::ToolCall(call) => {
                            if !signed {
                                steps.push(
                                    json!({"type":"thought","signature":SKIP_THOUGHT_SIGNATURE}),
                                );
                                signed = true;
                            }
                            steps.push(json!({"type":"function_call","id":call.id,"name":call.name,"arguments":call.arguments}));
                        }
                        _ => {}
                    }
                }
            }
            Message::ToolResult(message) => {
                let mut content = Vec::new();
                let mut text = Vec::new();
                let mut images = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Text(block) => text.push(block.text.clone()),
                        ContentBlock::Image(image) => images.push(
                            json!({"type":"image","mime_type":image.mime_type,"data":image.data}),
                        ),
                        _ => {}
                    }
                }
                if !images.is_empty() {
                    if !text.is_empty() {
                        content.push(json!({"type":"text","text":sanitize_surrogates(&text.join("\n")).into_owned()}));
                    }
                    content.extend(images);
                    let mut step = json!({"type":"function_result","call_id":message.tool_call_id,"name":message.tool_name,"result":content});
                    if message.is_error {
                        step["is_error"] = Value::Bool(true);
                    }
                    steps.push(step);
                } else {
                    let mut step = json!({"type":"function_result","call_id":message.tool_call_id,"name":message.tool_name,"result":sanitize_surrogates(&text.join("\n")).into_owned()});
                    if message.is_error {
                        step["is_error"] = Value::Bool(true);
                    }
                    steps.push(step);
                }
            }
            _ => {}
        }
    }
    Ok(steps)
}

fn find_sse_boundary(buffer: &str) -> Option<(usize, usize)> {
    ["\r\n\r\n", "\n\n", "\r\r"]
        .into_iter()
        .filter_map(|delimiter| buffer.find(delimiter).map(|index| (index, delimiter.len())))
        .min_by_key(|(index, _)| *index)
}
fn parse_sse_event(raw: &str) -> Result<Option<Value>, InteractionError> {
    let data = raw
        .split(['\r', '\n'])
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n");
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return Ok(None);
    }
    serde_json::from_str(data)
        .map(Some)
        .map_err(|error| InteractionError::Message(error.to_string()))
}

/// One streaming ToolCall's argument parser, keyed by its content slot: a step that never gets
/// `step.stop` can lose its wire index to a later one, but its block keeps its slot.
struct ToolArgumentStream {
    accumulator: StreamingJsonAccumulator,
    /// Length of the buffer last copied into the ToolCall block.
    published_len: usize,
}
impl ToolArgumentStream {
    /// Copies the parsed value into `output`'s block when the buffer is due a publish, or always
    /// when `force` is set (the call ended).
    fn publish(&mut self, output: &mut AssistantMessage, slot: usize, force: bool) {
        let total_len = self.accumulator.raw().len();
        if !force && !should_reparse_streaming_json(total_len, self.published_len) {
            return;
        }
        self.published_len = total_len;
        if let Some(ContentBlock::ToolCall(call)) = output.content.get_mut(slot) {
            call.arguments = self
                .accumulator
                .value()
                .as_object()
                .cloned()
                .unwrap_or_default();
        }
    }
}

struct StepConverter<'a> {
    model: &'a Model,
    output: &'a mut AssistantMessage,
    sink: &'a AssistantMessageEventStream,
    blocks: HashMap<usize, usize>,
    tool_arguments: HashMap<usize, ToolArgumentStream>,
    status: Option<String>,
}
impl<'a> StepConverter<'a> {
    fn new(
        model: &'a Model,
        output: &'a mut AssistantMessage,
        sink: &'a AssistantMessageEventStream,
    ) -> Self {
        Self {
            model,
            output,
            sink,
            blocks: HashMap::new(),
            tool_arguments: HashMap::new(),
            status: None,
        }
    }
    /// Gives the calls that never got `step.stop` the arguments a full parse of their text gives.
    fn settle_open_tool_calls(&mut self) {
        for (slot, mut stream) in self.tool_arguments.drain() {
            stream.publish(self.output, slot, true);
        }
    }
    fn handle(&mut self, event: &Value) -> Result<(), InteractionError> {
        match event
            .get("event_type")
            .and_then(Value::as_str)
            .unwrap_or("")
        {
            "step.start" => self.start(
                event["index"].as_u64().unwrap_or(0) as usize,
                &event["step"],
            ),
            "step.delta" => self.delta(
                event["index"].as_u64().unwrap_or(0) as usize,
                &event["delta"],
            ),
            "step.stop" => self.stop(event["index"].as_u64().unwrap_or(0) as usize),
            "interaction.completed" => {
                let interaction = &event["interaction"];
                if let Some(id) = interaction["id"].as_str().filter(|id| !id.is_empty()) {
                    self.output.response_id.get_or_insert(id.to_owned());
                }
                if let Some(usage) = interaction.get("usage") {
                    self.set_usage(usage);
                }
                self.status = interaction["status"].as_str().map(str::to_owned);
            }
            "error" => {
                let error = event.get("error");
                let classified = classify_google_interactions_stream_error(error, &self.model.id);
                return Err(InteractionError::Message(classified.message));
            }
            _ => {}
        }
        Ok(())
    }
    fn start(&mut self, index: usize, step: &Value) {
        let slot = self.output.content.len();
        match step["type"].as_str().unwrap_or("") {
            "thought" => {
                self.output
                    .content
                    .push(ContentBlock::Thinking(ThinkingContent {
                        thinking: String::new(),
                        thinking_signature: step["signature"].as_str().map(str::to_owned),
                        ..Default::default()
                    }));
                self.blocks.insert(index, slot);
            }
            "model_output" => {
                self.output
                    .content
                    .push(ContentBlock::Text(TextContent::default()));
                self.blocks.insert(index, slot);
            }
            "function_call" => {
                self.output.content.push(ContentBlock::ToolCall(ToolCall {
                    id: step["id"].as_str().unwrap_or("").into(),
                    name: step["name"].as_str().unwrap_or("").into(),
                    ..Default::default()
                }));
                self.blocks.insert(index, slot);
                self.tool_arguments.insert(
                    slot,
                    ToolArgumentStream {
                        accumulator: StreamingJsonAccumulator::new(),
                        published_len: 0,
                    },
                );
            }
            _ => {}
        }
        let event = match self.output.content.get(slot) {
            Some(ContentBlock::Thinking(_)) => Some(AssistantMessageEvent::ThinkingStart {
                content_index: slot,
                partial: self.output.clone(),
            }),
            Some(ContentBlock::Text(_)) => Some(AssistantMessageEvent::TextStart {
                content_index: slot,
                partial: self.output.clone(),
            }),
            Some(ContentBlock::ToolCall(_)) => Some(AssistantMessageEvent::ToolcallStart {
                content_index: slot,
                partial: self.output.clone(),
            }),
            _ => None,
        };
        if let Some(event) = event {
            self.emit(event);
        }
    }
    fn emit(&self, event: AssistantMessageEvent) {
        self.sink.push(event);
    }
    fn delta(&mut self, index: usize, delta: &Value) {
        let Some(slot) = self.blocks.get(&index).copied() else {
            return;
        };
        let kind = delta["type"].as_str().unwrap_or("");
        let mut emitted = None;
        if kind == "text"
            && let Some(text) = delta["text"].as_str()
        {
            if let Some(ContentBlock::Text(block)) = self.output.content.get_mut(slot) {
                block.text.push_str(text);
            }
            emitted = Some(AssistantMessageEvent::TextDelta {
                content_index: slot,
                delta: text.to_owned(),
                partial: self.output.clone(),
            });
        } else if kind == "thought_summary"
            && let Some(text) = delta["content"]["text"].as_str()
        {
            if let Some(ContentBlock::Thinking(block)) = self.output.content.get_mut(slot) {
                block.thinking.push_str(text);
            }
            emitted = Some(AssistantMessageEvent::ThinkingDelta {
                content_index: slot,
                delta: text.to_owned(),
                partial: self.output.clone(),
            });
        } else if kind == "thought_signature"
            && let Some(signature) = delta["signature"].as_str()
        {
            if let Some(ContentBlock::Thinking(block)) = self.output.content.get_mut(slot) {
                block
                    .thinking_signature
                    .get_or_insert_with(String::new)
                    .push_str(signature);
            }
        } else if kind == "arguments_delta"
            && let Some(arguments) = delta["arguments"].as_str()
        {
            let Some(stream) = self.tool_arguments.get_mut(&slot) else {
                return;
            };
            stream.accumulator.append(arguments);
            stream.publish(self.output, slot, false);
            emitted = Some(AssistantMessageEvent::ToolcallDelta {
                content_index: slot,
                delta: arguments.to_owned(),
                partial: self.output.clone(),
            });
        }
        if let Some(event) = emitted {
            self.emit(event);
        }
    }
    fn stop(&mut self, index: usize) {
        let Some(slot) = self.blocks.remove(&index) else {
            return;
        };
        if let Some(mut stream) = self.tool_arguments.remove(&slot) {
            stream.publish(self.output, slot, true);
        }
        let event = match self.output.content.get(slot) {
            Some(ContentBlock::Text(block)) => Some(AssistantMessageEvent::TextEnd {
                content_index: slot,
                content: block.text.clone(),
                partial: self.output.clone(),
            }),
            Some(ContentBlock::Thinking(block)) => Some(AssistantMessageEvent::ThinkingEnd {
                content_index: slot,
                content: block.thinking.clone(),
                partial: self.output.clone(),
            }),
            Some(ContentBlock::ToolCall(call)) => Some(AssistantMessageEvent::ToolcallEnd {
                content_index: slot,
                tool_call: call.clone(),
                partial: self.output.clone(),
            }),
            _ => None,
        };
        if let Some(event) = event {
            self.emit(event);
        }
    }
    fn set_usage(&mut self, usage: &Value) {
        let cached = usage["total_cached_tokens"].as_u64().unwrap_or(0);
        let thought = usage["total_thought_tokens"].as_u64().unwrap_or(0);
        self.output.usage.input = usage["total_input_tokens"]
            .as_u64()
            .unwrap_or(0)
            .saturating_sub(cached);
        self.output.usage.output = usage["total_output_tokens"]
            .as_u64()
            .unwrap_or(0)
            .saturating_add(thought);
        self.output.usage.cache_read = cached;
        self.output.usage.total_tokens = usage["total_tokens"].as_u64().unwrap_or(0);
        calculate_cost(self.model, &mut self.output.usage);
    }
}
