//! Port of senpi packages/agent/src/proxy.ts.
//!
//! Proxy stream function for apps that route LLM calls through a server.
//! The server manages auth and proxies requests to LLM providers.

use std::collections::BTreeMap;

use futures::StreamExt;
use maho_ai::model::Model;
use maho_ai::types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Context, ErrorReason, StopReason,
    TextContent, ThinkingContent, ToolCall, Usage,
};
use maho_ai::utils::abort::AbortSignal;
use maho_ai::utils::assistant_capture::{AssistantProgress, push_assistant_progress, utf16_len};
use maho_ai::utils::event_stream::AssistantMessageEventStream;
use maho_ai::utils::json_parse::{StreamingJsonAccumulator, finalize_tool_arguments};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::assistant_terminal_state::now_ms;

/// Proxy event types - server sends these with partial field stripped to reduce bandwidth.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ProxyAssistantMessageEvent {
    Start,
    TextStart {
        content_index: usize,
    },
    TextDelta {
        content_index: usize,
        delta: String,
    },
    TextEnd {
        content_index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_signature: Option<String>,
    },
    ThinkingStart {
        content_index: usize,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
    },
    ThinkingEnd {
        content_index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_signature: Option<String>,
    },
    ToolcallStart {
        content_index: usize,
        id: String,
        tool_name: String,
    },
    ToolcallDelta {
        content_index: usize,
        delta: String,
    },
    MessageToolArgumentsReset {
        content_index: usize,
        raw_argument_prefix: String,
    },
    /// Servers SHOULD send the final ToolCall; flagged incomplete calls emit no argument deltas, so
    /// delta reconstruction alone cannot represent them, and metadata such as `namespace` only
    /// exists on the final call.
    ToolcallEnd {
        content_index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call: Option<ToolCall>,
    },
    Done {
        reason: StopReason,
        #[serde(deserialize_with = "deserialize_proxy_usage")]
        usage: Usage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_thinking_level: Option<String>,
    },
    Error {
        reason: ErrorReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_cause: Option<maho_ai::types::AssistantErrorCause>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
        #[serde(deserialize_with = "deserialize_proxy_usage")]
        usage: Usage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_thinking_level: Option<String>,
    },
}

fn deserialize_proxy_usage<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Usage, D::Error> {
    // Internally tagged enums buffer fields through serde's Content. With arbitrary_precision,
    // decimal costs become private Number maps there; Value restores those to JSON numbers before
    // Usage's f64 fields are decoded. This also covers callers deserializing the public event type.
    let value = Value::deserialize(deserializer)?;
    serde_json::from_value(value).map_err(serde::de::Error::custom)
}

/// `ProxySerializableStreamOptions`.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxySerializableStreamOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<maho_ai::types::ThinkingLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_selection: Option<maho_ai::types::ThinkingSelection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<maho_ai::types::CacheRetention>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<maho_ai::types::ProviderHeaders>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<maho_ai::types::Transport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_budgets: Option<maho_ai::types::ThinkingBudgets>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<u64>,
}

impl ProxySerializableStreamOptions {
    /// The subset of a simple request the proxy accepts, taken field-for-field.
    pub fn from_simple(options: &maho_ai::types::SimpleStreamOptions) -> Self {
        Self {
            temperature: options.stream.temperature,
            sampling_params: options.stream.sampling_params.clone(),
            max_tokens: options.stream.max_tokens,
            reasoning: options.reasoning,
            thinking_selection: options.thinking_selection.clone(),
            cache_retention: options.stream.cache_retention,
            session_id: options.stream.session_id.clone(),
            headers: options.stream.request.headers.clone(),
            metadata: options.stream.metadata.clone(),
            transport: options.stream.transport,
            thinking_budgets: options.thinking_budgets.clone(),
            max_retry_delay_ms: options.stream.request.max_retry_delay_ms,
        }
    }
}

/// `ProxyStreamOptions`.
#[derive(Debug, Clone, Default)]
pub struct ProxyStreamOptions {
    pub serializable: ProxySerializableStreamOptions,
    /// Local abort signal for the proxy request
    pub signal: Option<AbortSignal>,
    /// Auth token for the proxy server
    pub auth_token: String,
    /// Proxy server URL (e.g., "https://genai.example.com")
    pub proxy_url: String,
}

/// Stream function that proxies through a server instead of calling LLM providers directly.
/// The server strips the partial field from delta events to reduce bandwidth.
/// We reconstruct the partial message client-side.
pub fn stream_proxy(
    model: &Model,
    context: &Context,
    options: ProxyStreamOptions,
) -> AssistantMessageEventStream {
    let stream = AssistantMessageEventStream::with_capture_blocks(true);
    let model = model.clone();
    let context = context.clone();
    let task_stream = stream.clone();
    let controller = maho_ai::utils::abort::AbortController::new();
    let signal = controller.signal();
    stream.set_cancellation_handler(Box::new(move || {
        Box::pin(async move {
            controller.abort(None);
            Ok(())
        })
    }));
    let task = tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = signal.cancelled() => {},
            _ = run_proxy_stream(&task_stream, &model, &context, &options) => {},
        }
    });
    stream.set_cancellation_task(task);
    stream
}

/// A fresh assistant message whose stream has not produced anything yet.
fn pending_message(model: &Model) -> AssistantMessage {
    AssistantMessage {
        credential_served_recently: None,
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
        prompt_cache_breakpoint: None,
        prompt_cache_diagnostics: None,
        usage: Usage::default(),
        stop_reason: StopReason::Pending,
        stop_details: None,
        deferred: None,
        error_message: None,
        error_cause: None,
        abort_source: None,
        failure_source: None,
        raw_stop_reason: None,
        end_turn: None,
        timing: None,
        timestamp: now_ms(),
    }
}

/// Only open tool calls have an accumulator, keyed by content index.
type ArgumentAccumulators = BTreeMap<usize, StreamingJsonAccumulator>;

async fn run_proxy_stream(
    stream: &AssistantMessageEventStream,
    model: &Model,
    context: &Context,
    options: &ProxyStreamOptions,
) {
    let mut partial = pending_message(model);
    let mut argument_accumulators = ArgumentAccumulators::new();
    let mut saw_terminal_event = false;

    match read_proxy_body(
        stream,
        &mut partial,
        &mut argument_accumulators,
        &mut saw_terminal_event,
        model,
        context,
        options,
    )
    .await
    {
        Ok(()) => {
            if !saw_terminal_event {
                // A clean EOF without a done/error event means the server dropped the
                // response mid-stream. Surface it as an error instead of leaving
                // consumers waiting on a result that never arrives.
                settle_open_tool_calls(stream, &mut partial, &mut argument_accumulators);
                partial.stop_reason = StopReason::Error;
                partial.error_message = Some(
                    "Connection closed by proxy server before the response completed".to_owned(),
                );
                stream.push(AssistantMessageEvent::Error {
                    reason: ErrorReason::Error,
                    error: partial,
                });
            }
        }
        Err(error) => {
            let aborted = options.signal.as_ref().is_some_and(AbortSignal::aborted);
            settle_open_tool_calls(stream, &mut partial, &mut argument_accumulators);
            partial.stop_reason = if aborted {
                StopReason::Aborted
            } else {
                StopReason::Error
            };
            partial.error_message = Some(error.message);
            stream.push(AssistantMessageEvent::Error {
                reason: if aborted {
                    ErrorReason::Aborted
                } else {
                    ErrorReason::Error
                },
                error: partial,
            });
        }
    }
    stream.end(None);
}

#[derive(Debug)]
struct ProxyError {
    message: String,
}

async fn read_proxy_body(
    stream: &AssistantMessageEventStream,
    partial: &mut AssistantMessage,
    argument_accumulators: &mut ArgumentAccumulators,
    saw_terminal_event: &mut bool,
    model: &Model,
    context: &Context,
    options: &ProxyStreamOptions,
) -> Result<(), ProxyError> {
    // PERF-DIVERGENCE(senpi proxy.ts): upstream uses fetch's global connection pool and one JSON.stringify; we reuse a static reqwest client (keep-alive, one TLS setup) and serialize a borrowed struct once instead of building a Value tree. Request bytes are identical (same key order).
    static CLIENT: std::sync::LazyLock<reqwest::Client> =
        std::sync::LazyLock::new(maho_ai::utils::http_client::client);
    #[derive(Serialize)]
    struct ProxyRequestBody<'a> {
        model: &'a Model,
        context: &'a Context,
        options: &'a ProxySerializableStreamOptions,
    }
    let client = &*CLIENT;
    let body = serde_json::to_vec(&ProxyRequestBody {
        model,
        context,
        options: &options.serializable,
    })
    .map_err(|error| ProxyError {
        message: error.to_string(),
    })?;
    let cancelled = || async {
        match options.signal.as_ref() {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    let request = client
        .post(format!("{}/api/stream", options.proxy_url))
        .header("Authorization", format!("Bearer {}", options.auth_token))
        .header("Content-Type", "application/json")
        .body(body)
        .send();
    let response = tokio::select! {
        biased;
        _ = cancelled() => return Err(ProxyError { message: "Request aborted by user".to_owned() }),
        response = request => response.map_err(|error| ProxyError { message: error.to_string() })?,
    };

    if !response.status().is_success() {
        let status = response.status();
        let mut error_message = format!(
            "Proxy error: {} {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or_default()
        );
        let text = tokio::select! {
            biased;
            _ = cancelled() => return Err(ProxyError { message: error_message }),
            text = response.text() => text,
        };
        if let Ok(text) = text
            && let Ok(error_data) = serde_json::from_str::<Value>(&text)
            && let Some(error) = error_data.get("error").and_then(Value::as_str)
        {
            error_message = format!("Proxy error: {error}");
        }
        return Err(ProxyError {
            message: error_message,
        });
    }

    let mut chunks = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        let aborted = async {
            match options.signal.as_ref() {
                Some(signal) => signal.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let next = tokio::select! {
            biased;
            _ = aborted => None,
            next = chunks.next() => next,
        };
        let Some(chunk) = next else {
            if options.signal.as_ref().is_some_and(AbortSignal::aborted) {
                return Err(ProxyError {
                    message: "Request aborted by user".to_owned(),
                });
            }
            break;
        };
        let chunk = chunk.map_err(|error| ProxyError {
            message: error.to_string(),
        })?;
        if options.signal.as_ref().is_some_and(AbortSignal::aborted) {
            return Err(ProxyError {
                message: "Request aborted by user".to_owned(),
            });
        }
        // PERF-DIVERGENCE(senpi proxy.ts): upstream splits the decoded text per chunk; we search only the new chunk for the last newline and process complete lines in place, avoiding a buffer split_off/replace copy and a rescan of the old tail. The same lines are processed in the same order.
        buffer.extend_from_slice(&chunk);
        if let Some(relative) = chunk.iter().rposition(|byte| *byte == b'\n') {
            let position = buffer.len() - chunk.len() + relative;
            for line in buffer[..=position].split(|byte| *byte == b'\n') {
                if line.is_empty() {
                    continue;
                }
                let line = String::from_utf8_lossy(line);
                if let Some(event) = process_line(&line, stream, partial, argument_accumulators)? {
                    if matches!(
                        event,
                        AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
                    ) {
                        *saw_terminal_event = true;
                    }
                    stream.push(event);
                }
            }
            buffer.drain(..=position);
        }
    }

    if options.signal.as_ref().is_some_and(AbortSignal::aborted) {
        return Err(ProxyError {
            message: "Request aborted by user".to_owned(),
        });
    }

    // The final event may not be newline-terminated; flush the decoder and
    // process whatever is left in the buffer.
    if !buffer.is_empty() {
        let line = String::from_utf8_lossy(&buffer).into_owned();
        if let Some(event) = process_line(&line, stream, partial, argument_accumulators)? {
            if matches!(
                event,
                AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
            ) {
                *saw_terminal_event = true;
            }
            stream.push(event);
        }
    }

    Ok(())
}

fn process_line(
    line: &str,
    stream: &AssistantMessageEventStream,
    partial: &mut AssistantMessage,
    argument_accumulators: &mut ArgumentAccumulators,
) -> Result<Option<AssistantMessageEvent>, ProxyError> {
    let Some(data) = line.strip_prefix("data: ") else {
        return Ok(None);
    };
    let data = data.trim();
    if data.is_empty() {
        return Ok(None);
    }
    let proxy_event: ProxyAssistantMessageEvent =
        serde_json::from_str(data).map_err(|error| ProxyError {
            message: error.to_string(),
        })?;
    process_proxy_event(proxy_event, stream, partial, argument_accumulators)
}

/// TS assigns into a possibly-sparse content array (`content[i] = block`). This port pads any gap
/// with an empty text block: a JSON hole would serialize as `null` and no proxy server emits
/// out-of-order content indices.
fn ensure_block(content: &mut Vec<ContentBlock>, index: usize) {
    while content.len() <= index {
        content.push(ContentBlock::Text(TextContent::default()));
    }
}

/// Refresh snapshot readers without appending any text to the raw argument stream.
fn publish_argument_snapshot(
    stream: &AssistantMessageEventStream,
    partial: &AssistantMessage,
    content_index: usize,
) {
    stream.push(AssistantMessageEvent::ToolcallDelta {
        content_index,
        delta: String::new(),
        partial: partial.clone(),
    });
}

fn settle_open_tool_calls(
    stream: &AssistantMessageEventStream,
    partial: &mut AssistantMessage,
    argument_accumulators: &mut ArgumentAccumulators,
) {
    for (content_index, accumulator) in std::mem::take(argument_accumulators) {
        if let Some(ContentBlock::ToolCall(call)) = partial.content.get_mut(content_index) {
            let published = std::mem::take(&mut call.arguments);
            finalize_tool_arguments(call, accumulator.raw());
            if call.arguments != published || call.incomplete == Some(true) {
                publish_argument_snapshot(stream, partial, content_index);
            }
        }
    }
}

/// Process a proxy event and update the partial message.
fn process_proxy_event(
    proxy_event: ProxyAssistantMessageEvent,
    stream: &AssistantMessageEventStream,
    partial: &mut AssistantMessage,
    argument_accumulators: &mut ArgumentAccumulators,
) -> Result<Option<AssistantMessageEvent>, ProxyError> {
    Ok(match proxy_event {
        ProxyAssistantMessageEvent::Start => Some(AssistantMessageEvent::Start {
            partial: partial.clone(),
        }),

        ProxyAssistantMessageEvent::TextStart { content_index } => {
            ensure_block(&mut partial.content, content_index);
            partial.content[content_index] = ContentBlock::Text(TextContent::default());
            Some(AssistantMessageEvent::TextStart {
                content_index,
                partial: partial.clone(),
            })
        }

        ProxyAssistantMessageEvent::TextDelta {
            content_index,
            delta,
        } => {
            let invalid = || ProxyError {
                message: "Received text_delta for non-text content".to_owned(),
            };
            let content = partial.content.get_mut(content_index).ok_or_else(invalid)?;
            match content {
                ContentBlock::Text(text) => {
                    text.text.push_str(&delta);
                    Some(AssistantMessageEvent::TextDelta {
                        content_index,
                        delta,
                        partial: partial.clone(),
                    })
                }
                _ => return Err(invalid()),
            }
        }

        ProxyAssistantMessageEvent::TextEnd {
            content_index,
            content_signature,
        } => {
            let invalid = || ProxyError {
                message: "Received text_end for non-text content".to_owned(),
            };
            let content = partial.content.get_mut(content_index).ok_or_else(invalid)?;
            match content {
                ContentBlock::Text(text) => {
                    text.text_signature = content_signature;
                    let text = text.text.clone();
                    Some(AssistantMessageEvent::TextEnd {
                        content_index,
                        content: text,
                        partial: partial.clone(),
                    })
                }
                _ => return Err(invalid()),
            }
        }

        ProxyAssistantMessageEvent::ThinkingStart { content_index } => {
            ensure_block(&mut partial.content, content_index);
            partial.content[content_index] = ContentBlock::Thinking(ThinkingContent::default());
            Some(AssistantMessageEvent::ThinkingStart {
                content_index,
                partial: partial.clone(),
            })
        }

        ProxyAssistantMessageEvent::ThinkingDelta {
            content_index,
            delta,
        } => {
            let invalid = || ProxyError {
                message: "Received thinking_delta for non-thinking content".to_owned(),
            };
            let content = partial.content.get_mut(content_index).ok_or_else(invalid)?;
            match content {
                ContentBlock::Thinking(thinking) => {
                    thinking.thinking.push_str(&delta);
                    Some(AssistantMessageEvent::ThinkingDelta {
                        content_index,
                        delta,
                        partial: partial.clone(),
                    })
                }
                _ => return Err(invalid()),
            }
        }

        ProxyAssistantMessageEvent::ThinkingEnd {
            content_index,
            content_signature,
        } => {
            let invalid = || ProxyError {
                message: "Received thinking_end for non-thinking content".to_owned(),
            };
            let content = partial.content.get_mut(content_index).ok_or_else(invalid)?;
            match content {
                ContentBlock::Thinking(thinking) => {
                    thinking.thinking_signature = content_signature;
                    let text = thinking.thinking.clone();
                    Some(AssistantMessageEvent::ThinkingEnd {
                        content_index,
                        content: text,
                        partial: partial.clone(),
                    })
                }
                _ => return Err(invalid()),
            }
        }

        ProxyAssistantMessageEvent::ToolcallStart {
            content_index,
            id,
            tool_name,
        } => {
            ensure_block(&mut partial.content, content_index);
            partial.content[content_index] = ContentBlock::ToolCall(ToolCall {
                id,
                name: tool_name,
                arguments: Map::new(),
                incomplete: None,
                error_message: None,
                thought_signature: None,
                namespace: None,
                open_ai_completions_google_thought_signature: None,
            });
            argument_accumulators.insert(content_index, StreamingJsonAccumulator::new());
            Some(AssistantMessageEvent::ToolcallStart {
                content_index,
                partial: partial.clone(),
            })
        }

        ProxyAssistantMessageEvent::ToolcallDelta {
            content_index,
            delta,
        } => {
            let (Some(ContentBlock::ToolCall(call)), Some(accumulator)) = (
                partial.content.get_mut(content_index),
                argument_accumulators.get_mut(&content_index),
            ) else {
                return Err(ProxyError {
                    message: "Received toolcall_delta without an open tool call".into(),
                });
            };
            call.arguments = accumulator
                .append(&delta)
                .as_object()
                .cloned()
                .unwrap_or_default();
            Some(AssistantMessageEvent::ToolcallDelta {
                content_index,
                delta,
                partial: partial.clone(),
            })
        }

        ProxyAssistantMessageEvent::MessageToolArgumentsReset {
            content_index,
            raw_argument_prefix,
        } => {
            let (Some(ContentBlock::ToolCall(call)), Some(accumulator)) = (
                partial.content.get_mut(content_index),
                argument_accumulators.get_mut(&content_index),
            ) else {
                return Err(ProxyError {
                    message: "Received message_tool_arguments_reset without an open tool call"
                        .into(),
                });
            };
            call.arguments = accumulator
                .replace(&raw_argument_prefix)
                .as_object()
                .cloned()
                .unwrap_or_default();
            push_assistant_progress(
                stream,
                AssistantProgress::MessageToolArgumentsReset {
                    content_index,
                    parsed_through: utf16_len(&raw_argument_prefix),
                    raw_argument_prefix,
                },
            );
            publish_argument_snapshot(stream, partial, content_index);
            None
        }

        ProxyAssistantMessageEvent::ToolcallEnd {
            content_index,
            tool_call,
        } => {
            let Some(ContentBlock::ToolCall(current)) = partial.content.get_mut(content_index)
            else {
                return Ok(None);
            };
            let Some(accumulator) = argument_accumulators.remove(&content_index) else {
                return Ok(None);
            };
            if let Some(final_call) = tool_call {
                *current = final_call;
            } else {
                finalize_tool_arguments(current, accumulator.raw());
            }
            Some(AssistantMessageEvent::ToolcallEnd {
                content_index,
                tool_call: current.clone(),
                partial: partial.clone(),
            })
        }

        ProxyAssistantMessageEvent::Done {
            reason,
            usage,
            provider_thinking_level,
        } => {
            settle_open_tool_calls(stream, partial, argument_accumulators);
            partial.stop_reason = reason;
            partial.usage = usage;
            if provider_thinking_level.is_some() {
                partial.provider_thinking_level = provider_thinking_level;
            }
            Some(AssistantMessageEvent::Done {
                reason: done_reason(reason),
                message: partial.clone(),
            })
        }

        ProxyAssistantMessageEvent::Error {
            reason,
            error_message,
            error_cause,
            usage,
            provider_thinking_level,
        } => {
            settle_open_tool_calls(stream, partial, argument_accumulators);
            partial.stop_reason = error_stop_reason(reason);
            partial.error_message = error_message;
            partial.error_cause = error_cause;
            partial.usage = usage;
            if provider_thinking_level.is_some() {
                partial.provider_thinking_level = provider_thinking_level;
            }
            Some(AssistantMessageEvent::Error {
                reason,
                error: partial.clone(),
            })
        }
    })
}

fn done_reason(reason: StopReason) -> maho_ai::types::DoneReason {
    match reason {
        StopReason::Length => maho_ai::types::DoneReason::Length,
        StopReason::ToolUse => maho_ai::types::DoneReason::ToolUse,
        StopReason::Deferred => maho_ai::types::DoneReason::Deferred,
        _ => maho_ai::types::DoneReason::Stop,
    }
}

fn error_stop_reason(reason: ErrorReason) -> StopReason {
    match reason {
        ErrorReason::Aborted => StopReason::Aborted,
        ErrorReason::Error => StopReason::Error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::utils::abort::AbortController;
    use maho_ai::utils::assistant_capture::{AssistantRecord, assistant_records};
    use maho_ai::utils::json_parse::parse_streaming_json;
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};
    use std::time::Duration;

    fn model() -> Model {
        serde_json::from_value(serde_json::json!({
            "id": "proxy-test", "name": "proxy-test", "api": "openai-responses",
            "provider": "openai", "baseUrl": "https://example.invalid", "reasoning": false,
            "input": ["text"], "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": 8192, "maxTokens": 2048
        }))
        .expect("model fixture")
    }

    async fn response(body: String) -> AssistantMessage {
        response_with_stream(body).await.0
    }

    async fn response_with_stream(body: String) -> (AssistantMessage, AssistantMessageEventStream) {
        // Given a complete SSE response on an isolated wire-level server.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept");
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("read timeout");
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).expect("request headers");
                request.push(byte[0]);
            }
            let headers = String::from_utf8(request).expect("request headers UTF-8");
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().expect("content length"))
                })
                .expect("request body length");
            let mut request_body = vec![0; length];
            socket
                .read_exact(&mut request_body)
                .expect("complete request body");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).expect("response");
            // Send FIN after the complete Content-Length body, then let the client close
            // its side before dropping the Windows socket rather than resetting it.
            socket.shutdown(Shutdown::Write).expect("response shutdown");
            let mut trailing = Vec::new();
            if let Err(error) = socket.read_to_end(&mut trailing) {
                assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset,
                    "client shutdown: {error}"
                );
            }
        });
        let context = Context {
            system_prompt: None,
            messages: Vec::new(),
            tools: None,
            active_tool_names: None,
        };
        // When the real proxy consumes the response.
        let stream = stream_proxy(
            &model(),
            &context,
            ProxyStreamOptions {
                proxy_url: format!("http://{address}"),
                ..Default::default()
            },
        );
        // Request internal records before yielding to the proxy task.
        let _ = assistant_records(&stream);
        let result = tokio::time::timeout(Duration::from_secs(10), stream.result())
            .await
            .expect("proxy settled")
            .expect("result");
        tokio::task::spawn_blocking(move || server.join().expect("server"))
            .await
            .expect("server join task");
        (result, stream)
    }

    fn done() -> String {
        format!(
            "data: {}\n",
            serde_json::json!({"type": "done", "reason": "stop", "usage": Usage::default()})
        )
    }

    #[test]
    fn terminal_events_deserialize_decimal_usage_costs() {
        // Given terminal wire events with decimal and exponent costs, including noncanonical
        // number spelling that serde_json must preserve when arbitrary_precision is enabled.
        for (kind, reason) in [("done", "stop"), ("error", "error")] {
            let wire = format!(
                r#"{{"type":"{kind}","reason":"{reason}","usage":{{"input":1,"output":2,"cacheRead":3,"cacheWrite":4,"totalTokens":10,"cost":{{"input":0.0,"output":0.125,"cacheRead":1e-3,"cacheWrite":0.2500,"total":3.760e-1}}}}}}"#
            );
            // When deserializing the same public event type used by the SSE parser.
            let event: ProxyAssistantMessageEvent =
                serde_json::from_str(&wire).expect("terminal event with numeric costs");
            // Then both terminal variants retain all numeric usage fields.
            let usage = match event {
                ProxyAssistantMessageEvent::Done { usage, .. }
                | ProxyAssistantMessageEvent::Error { usage, .. } => usage,
                other => panic!("unexpected terminal event: {other:?}"),
            };
            assert_eq!(usage.input, 1);
            assert_eq!(usage.output, 2);
            assert_eq!(usage.cache_read, 3);
            assert_eq!(usage.cache_write, 4);
            assert_eq!(usage.total_tokens, 10);
            for (actual, expected) in [
                (usage.cost.input, 0.0),
                (usage.cost.output, 0.125),
                (usage.cost.cache_read, 0.001),
                (usage.cost.cache_write, 0.25),
                (usage.cost.total, 0.376),
            ] {
                assert!((actual - expected).abs() < 1e-12, "cost: {actual}");
            }
        }
    }

    #[tokio::test]
    async fn malformed_json_terminates_before_a_later_done() {
        let result = response(format!("data: {{broken\n{}", done())).await;
        // Then corrupt JSON cannot be discarded in favor of success.
        assert_eq!(result.stop_reason, StopReason::Error);
        assert!(result.error_message.is_some());
    }

    #[tokio::test]
    async fn malformed_json_at_eof_is_a_parse_failure() {
        let result = response("data: {broken".to_owned()).await;
        // Then the EOF flush uses the same fallible parser, not the clean-EOF error.
        assert_eq!(result.stop_reason, StopReason::Error);
        let parse_error = serde_json::from_str::<ProxyAssistantMessageEvent>("{broken")
            .expect_err("invalid JSON");
        assert_eq!(result.error_message, Some(parse_error.to_string()));
    }

    #[tokio::test]
    async fn invalid_content_transitions_terminate_the_stream() {
        for event in [
            "text_delta",
            "text_end",
            "thinking_delta",
            "thinking_end",
            "toolcall_delta",
        ] {
            for start in [
                "",
                "data: {\"type\":\"toolcall_start\",\"contentIndex\":0,\"id\":\"call\",\"toolName\":\"lookup\"}\n",
            ] {
                // Given a missing block or a block of the wrong kind.
                let start = if event == "toolcall_delta" && !start.is_empty() {
                    "data: {\"type\":\"text_start\",\"contentIndex\":0}\n"
                } else {
                    start
                };
                let invalid = serde_json::json!({"type": event, "contentIndex": 0, "delta": "x"});
                let result = response(format!("{start}data: {invalid}\n{}", done())).await;
                // Then no invalid delta/end can be skipped to reach done.
                assert_eq!(result.stop_reason, StopReason::Error, "{event}: {start}");
                assert!(result.error_message.is_some());
            }
        }
    }

    #[tokio::test]
    async fn invalid_toolcall_end_remains_ignored_like_upstream() {
        let result = response(format!(
            "data: {{\"type\":\"toolcall_end\",\"contentIndex\":0}}\n{}",
            done()
        ))
        .await;
        // Then this deliberately tolerated upstream event is not widened into an error.
        assert_eq!(
            result.stop_reason,
            StopReason::Stop,
            "proxy error_message: {:?}",
            result.error_message
        );
    }

    async fn abort_stalled_response(headers: &'static [u8]) {
        // Given a server holding the response open at the requested phase.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept");
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("read timeout");
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).expect("request headers");
                request.push(byte[0]);
            }
            let request = String::from_utf8(request).expect("request headers UTF-8");
            let length = request
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().expect("content length"))
                })
                .expect("request body length");
            let mut body = vec![0; length];
            socket.read_exact(&mut body).expect("complete request body");
            socket.write_all(headers).expect("headers");
            ready_tx.send(()).expect("ready");
            release_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("release server");
        });
        let controller = AbortController::new();
        let context = Context {
            system_prompt: None,
            messages: Vec::new(),
            tools: None,
            active_tool_names: None,
        };
        let stream = stream_proxy(
            &model(),
            &context,
            ProxyStreamOptions {
                proxy_url: format!("http://{address}"),
                signal: Some(controller.signal()),
                ..Default::default()
            },
        );
        tokio::time::timeout(Duration::from_secs(10), ready_rx)
            .await
            .expect("server ready")
            .expect("ready");
        // When cancellation happens while the server cannot finish its response.
        controller.abort(None);
        let result = tokio::time::timeout(Duration::from_secs(5), stream.result()).await;
        release_tx.send(()).expect("release");
        server.join().expect("server");
        // Then cancellation settles without waiting for headers or error-body EOF.
        assert_eq!(
            result
                .expect("cancellation settled")
                .expect("result")
                .stop_reason,
            StopReason::Aborted
        );
    }

    #[tokio::test]
    async fn cancellation_settles_while_waiting_for_headers() {
        abort_stalled_response(b"").await;
    }

    #[tokio::test]
    async fn cancellation_settles_with_an_unfinished_error_body() {
        abort_stalled_response(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{").await;
    }

    fn open_call(delta: &str) -> String {
        let start =
            r#"data: {"type":"toolcall_start","contentIndex":0,"id":"call","toolName":"edit"}"#;
        let event = serde_json::json!({"type":"toolcall_delta", "contentIndex":0, "delta":delta});
        format!("data: {{\"type\":\"start\"}}\n{start}\ndata: {event}\n")
    }

    fn tool_call(message: &AssistantMessage) -> &ToolCall {
        let [ContentBlock::ToolCall(call)] = message.content.as_slice() else {
            panic!("expected one tool call");
        };
        call
    }

    fn deep_arguments() -> String {
        format!(
            r#"{{"items":{}0{},"dryRun":true}}"#,
            "[".repeat(160),
            "]".repeat(160)
        )
    }

    fn error_event() -> String {
        let usage = Usage {
            input: 7,
            ..Usage::default()
        };
        let error = serde_json::json!({"type":"error", "reason":"error", "usage":usage});
        format!("data: {error}\n")
    }

    #[tokio::test]
    async fn excessive_depth_fails_closed_at_call_end_and_interrupted_stream_boundaries() {
        let raw = deep_arguments();
        let start = open_call(&raw);
        let end = "data: {\"type\":\"toolcall_end\",\"contentIndex\":0}\n";
        for (suffix, reason) in [
            (format!("{end}{}", done()), StopReason::Stop),
            (done(), StopReason::Stop),
            (error_event(), StopReason::Error),
            (String::new(), StopReason::Error),
            ("data: {broken\n".to_owned(), StopReason::Error),
        ] {
            let (message, stream) = response_with_stream(format!("{start}{suffix}")).await;
            assert_eq!(message.stop_reason, reason);
            let call = tool_call(&message);
            assert!(call.arguments.is_empty());
            assert_eq!(call.incomplete, Some(true));
            assert!(call.error_message.is_some());
            let events = stream.queue();
            let [
                _,
                _,
                AssistantMessageEvent::ToolcallDelta { delta, .. },
                update,
                terminal,
            ] = events.as_slice()
            else {
                panic!("expected the final snapshot before termination");
            };
            assert_eq!(delta, &raw);
            let partial = match update {
                AssistantMessageEvent::ToolcallEnd {
                    tool_call, partial, ..
                } if suffix.starts_with(end) => {
                    assert_eq!(tool_call, call);
                    partial
                }
                AssistantMessageEvent::ToolcallDelta { delta, partial, .. }
                    if !suffix.starts_with(end) && delta.is_empty() =>
                {
                    partial
                }
                _ => panic!("unexpected final update"),
            };
            assert_eq!(tool_call(partial), call);
            assert!(matches!(
                terminal,
                AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
            ));
        }
    }

    #[tokio::test]
    async fn authoritative_end_discards_deep_raw_arguments_and_rejects_late_writes() {
        let start = open_call(&deep_arguments());
        let end = r#"data: {"type":"toolcall_end","contentIndex":0,"toolCall":{"type":"toolCall","id":"final","name":"edit","arguments":{"dryRun":true},"namespace":"server"}}"#;
        for late in [
            "",
            r#"data: {"type":"message_tool_arguments_reset","contentIndex":0,"rawArgumentPrefix":"{}"}"#,
            r#"data: {"type":"toolcall_delta","contentIndex":0,"delta":"{}"}"#,
        ] {
            let (message, stream) =
                response_with_stream(format!("{start}{end}\n{late}\n{}", done())).await;
            assert_eq!(
                message.stop_reason,
                if late.is_empty() {
                    StopReason::Stop
                } else {
                    StopReason::Error
                }
            );
            let events = stream.queue();
            let [
                _,
                _,
                _,
                AssistantMessageEvent::ToolcallEnd {
                    tool_call: final_call,
                    ..
                },
                _,
            ] = events.as_slice()
            else {
                panic!("expected no further tool updates after toolcall_end");
            };
            assert_eq!(tool_call(&message), final_call);
            assert_eq!(final_call.id, "final");
            assert_eq!(final_call.namespace.as_deref(), Some("server"));
            assert_eq!(final_call.arguments["dryRun"], true);
            assert_eq!(final_call.incomplete, None);
            assert_eq!(final_call.error_message, None);
        }
    }

    #[tokio::test]
    async fn reset_before_done_replaces_raw_progress_and_publishes_only_a_snapshot() {
        let start = open_call(r#"{"old":1}"#);
        let prefix = "{\"new\":\"\u{e9}\"}";
        let reset = serde_json::json!({"type":"message_tool_arguments_reset", "contentIndex":0, "rawArgumentPrefix":prefix});
        let (message, stream) =
            response_with_stream(format!("{start}data: {reset}\n{}", done())).await;
        let records = assistant_records(&stream).collect().await.expect("records");
        let [
            _,
            _,
            _,
            AssistantRecord::Progress(progress),
            AssistantRecord::Event(snapshot),
            AssistantRecord::Event(terminal),
        ] = records.as_slice()
        else {
            panic!("expected reset, snapshot, then done");
        };
        assert_eq!(
            progress.as_ref(),
            &AssistantProgress::MessageToolArgumentsReset {
                content_index: 0,
                raw_argument_prefix: prefix.into(),
                parsed_through: prefix.encode_utf16().count(),
            }
        );
        let AssistantMessageEvent::ToolcallDelta { delta, partial, .. } = &snapshot.value else {
            panic!("missing reset snapshot");
        };
        assert!(delta.is_empty());
        assert_eq!(tool_call(partial).arguments.len(), 1);
        assert_eq!(tool_call(partial).arguments["new"], "\u{e9}");
        assert_eq!(tool_call(partial), tool_call(&message));
        assert!(matches!(terminal.value, AssistantMessageEvent::Done { .. }));
    }

    #[tokio::test]
    async fn small_tail_after_large_delta_is_visible_before_done_error_and_eof() {
        let padding = "x".repeat(9000);
        let first = format!(r#"{{"padding":"{padding}""#);
        let tail = r#", "dryRun":true}"#;
        let last = serde_json::json!({"type":"toolcall_delta", "contentIndex":0, "delta":tail});
        for (suffix, reason, input) in [
            (done(), StopReason::Stop, 0),
            (error_event(), StopReason::Error, 7),
            (String::new(), StopReason::Error, 0),
        ] {
            let (message, stream) =
                response_with_stream(format!("{}data: {last}\n{suffix}", open_call(&first))).await;
            let events = stream.queue();
            let [
                _,
                _,
                AssistantMessageEvent::ToolcallDelta {
                    delta: head,
                    partial: before,
                    ..
                },
                AssistantMessageEvent::ToolcallDelta { delta, partial, .. },
                _,
            ] = events.as_slice()
            else {
                panic!("expected both deltas and no extra text");
            };
            assert_eq!(head, &first);
            assert_eq!(tool_call(before).arguments["padding"], padding);
            assert!(!tool_call(before).arguments.contains_key("dryRun"));
            assert_eq!(delta, tail);
            assert_eq!(tool_call(partial).arguments["dryRun"], true);
            assert_eq!(tool_call(partial), tool_call(&message));
            assert_eq!(message.stop_reason, reason);
            assert_eq!(message.usage.input, input);
        }
    }

    fn process_event(
        partial: &mut AssistantMessage,
        argument_accumulators: &mut ArgumentAccumulators,
        event: ProxyAssistantMessageEvent,
    ) -> AssistantMessageEvent {
        process_proxy_event(
            event,
            &AssistantMessageEventStream::assistant(),
            partial,
            argument_accumulators,
        )
        .expect("process proxy event")
        .expect("event emitted")
    }

    #[test]
    fn proxy_reset_replaces_the_prefix_without_appending_raw_text() {
        let stream = AssistantMessageEventStream::assistant();
        let mut partial = pending_message(&model());
        let mut parsers = BTreeMap::new();
        let reset = r#"data: {"type":"message_tool_arguments_reset","contentIndex":0,"rawArgumentPrefix":"{\"new\":1"}"#;
        assert!(process_line(reset, &stream, &mut partial, &mut parsers).is_err());
        process_event(
            &mut partial,
            &mut parsers,
            ProxyAssistantMessageEvent::ToolcallStart {
                content_index: 0,
                id: "id".into(),
                tool_name: "edit".into(),
            },
        );
        let delta = |text: &str| ProxyAssistantMessageEvent::ToolcallDelta {
            content_index: 0,
            delta: text.into(),
        };
        process_event(&mut partial, &mut parsers, delta(r#"{"old":0"#));
        assert!(
            process_line(reset, &stream, &mut partial, &mut parsers)
                .expect("reset")
                .is_none()
        );
        process_event(&mut partial, &mut parsers, delta("2}"));
        let ContentBlock::ToolCall(call) = &partial.content[0] else {
            panic!("tool call");
        };
        assert_eq!(
            Value::Object(call.arguments.clone()),
            serde_json::json!({"new":12})
        );
    }

    #[test]
    fn streamed_tool_arguments_accumulate_split_deltas_nested_object_and_final_value() {
        // Given a nested payload split into small deltas, including splits inside keys and strings.
        let raw = r#"{"path":"src/app.ts","meta":{"count":42,"ok":true,"tags":["a","b"]},"text":"hi there"}"#;
        let mut partial = pending_message(&model());
        let mut argument_accumulators = BTreeMap::new();
        process_event(
            &mut partial,
            &mut argument_accumulators,
            ProxyAssistantMessageEvent::ToolcallStart {
                content_index: 0,
                id: "call".to_owned(),
                tool_name: "edit".to_owned(),
            },
        );

        // When every fragment arrives as its own delta.
        let mut prefix = String::new();
        for delta in raw.as_bytes().chunks(3) {
            let delta = std::str::from_utf8(delta).expect("utf8");
            prefix.push_str(delta);
            process_event(
                &mut partial,
                &mut argument_accumulators,
                ProxyAssistantMessageEvent::ToolcallDelta {
                    content_index: 0,
                    delta: delta.to_owned(),
                },
            );
            // Then the block keeps the full parse of the prefix, without scratch state.
            let ContentBlock::ToolCall(call) = &partial.content[0] else {
                panic!("expected tool call block");
            };
            let expected = parse_streaming_json(Some(&prefix))
                .as_object()
                .cloned()
                .unwrap_or_default();
            assert_eq!(call.arguments, expected, "prefix: {prefix}");
            assert!(!call.arguments.contains_key("partialJson"));
        }

        // When the call ends without an explicit final payload.
        process_event(
            &mut partial,
            &mut argument_accumulators,
            ProxyAssistantMessageEvent::ToolcallEnd {
                content_index: 0,
                tool_call: None,
            },
        );

        // Then the published arguments are the complete nested object.
        let ContentBlock::ToolCall(call) = &partial.content[0] else {
            panic!("expected tool call block");
        };
        let expected: Value = serde_json::from_str(raw).expect("whole payload");
        assert_eq!(Value::Object(call.arguments.clone()), expected);

        // And a call left open by a cut stream settles to its full parse when done arrives.
        process_event(
            &mut partial,
            &mut argument_accumulators,
            ProxyAssistantMessageEvent::ToolcallStart {
                content_index: 1,
                id: "open".to_owned(),
                tool_name: "lookup".to_owned(),
            },
        );
        process_event(
            &mut partial,
            &mut argument_accumulators,
            ProxyAssistantMessageEvent::ToolcallDelta {
                content_index: 1,
                delta: r#"{"nested":{"value":"hel"#.to_owned(),
            },
        );
        process_event(
            &mut partial,
            &mut argument_accumulators,
            ProxyAssistantMessageEvent::Done {
                reason: StopReason::Stop,
                usage: Usage::default(),
                provider_thinking_level: None,
            },
        );
        let ContentBlock::ToolCall(open) = &partial.content[1] else {
            panic!("expected open tool call block");
        };
        assert_eq!(
            Value::Object(open.arguments.clone()),
            parse_streaming_json(Some(r#"{"nested":{"value":"hel"#))
        );
    }
}
