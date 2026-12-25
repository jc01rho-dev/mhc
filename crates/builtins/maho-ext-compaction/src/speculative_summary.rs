use maho_ai::types::{Message, Model, ModelThinkingLevel, Tool};
use serde_json::{Value, json};

pub fn summary_max_tokens(model: &Model, context_window: u64) -> u64 {
    let headroom = if model.max_tokens > 0 {
        model.max_tokens.min(32_768)
    } else {
        32_768
    };
    if context_window > 0 {
        headroom.min(context_window / 2)
    } else {
        headroom
    }
}

/// Numeric adapters share the ceiling with visible text. Keep at least half for the answer and
/// never spend more than the usual low effort allowance. Level-only APIs (Responses, Gemini 3+,
/// adaptive Claude) cannot enforce a token split, so they get their off setting or lowest level.
pub fn summary_thinking_options(model: &Model, max_tokens: u64) -> Value {
    if !model.reasoning {
        return json!({});
    }
    let cap = 2048.min(max_tokens / 2);
    let budgets = json!({
        "minimal": cap.min(1024),
        "low": cap,
        "medium": cap,
        "high": cap,
        "max": cap,
    });
    let minimal_native = model
        .thinking_level_map
        .as_ref()
        .and_then(|map| map.get(&ModelThinkingLevel::Minimal))
        .and_then(Option::as_deref)
        == Some("minimal");
    match model.api.as_str() {
        "google-generative-ai" | "google-vertex" => {
            if maho_ai::api::google_shared::uses_google_thinking_level(model) {
                let level = if minimal_native { "MINIMAL" } else { "LOW" };
                json!({"thinking":{"enabled":true,"level":level}})
            } else {
                json!({"thinking":{"enabled":true,"budgetTokens":cap}})
            }
        }
        "claude-sdk-oauth" => json!({"reasoning":"low","thinkingBudgets":budgets}),
        "pi-messages" => json!({"reasoning":"low"}),
        "openai-completions" => json!({"preferDisabledThinking":true,"thinkingBudgets":budgets}),
        "mistral-conversations" => match &model.thinking_level_map {
            Some(map) => {
                let effort = map
                    .get(&ModelThinkingLevel::Off)
                    .and_then(Option::as_deref)
                    .unwrap_or("low");
                json!({"reasoningEffort":effort})
            }
            None => json!({}),
        },
        _ => json!({"thinkingBudgets":budgets}),
    }
}

/// The empty-stop retry can drop an effort pin or the Anthropic disabled marker. Numeric limits
/// and Completions switches survive every attempt.
pub fn summarization_reasoning_options(model: &Model) -> Value {
    if !model.reasoning {
        return json!({});
    }
    if model.api == "anthropic-messages" {
        return json!({"thinkingEnabled":false});
    }
    let levels = maho_ai::models::infer_thinking_level_map(model);
    let get = |level: ModelThinkingLevel| -> Option<Option<String>> {
        levels.as_ref().and_then(|map| map.get(&level)).cloned()
    };
    let effort = if matches!(get(ModelThinkingLevel::Minimal), Some(Some(_))) {
        Some("minimal")
    } else {
        [
            (ModelThinkingLevel::Low, "low"),
            (ModelThinkingLevel::Medium, "medium"),
            (ModelThinkingLevel::High, "high"),
        ]
        .into_iter()
        .find(|(level, _)| !matches!(get(*level), Some(None)))
        .map(|(_, effort)| effort)
    };
    match model.api.as_str() {
        "openai-responses" | "openai-codex-responses" | "azure-openai-responses" => {
            // With no effort pin the Responses adapters emit the model's off value (normally
            // "none"). Some models explicitly disallow it.
            if !matches!(get(ModelThinkingLevel::Off), Some(None))
                && model.provider != "github-copilot"
            {
                return json!({"reasoningSummary":null});
            }
            effort.map_or_else(
                || json!({}),
                |effort| json!({"reasoningEffort":effort,"reasoningSummary":null}),
            )
        }
        "openai-completions" => {
            effort.map_or_else(|| json!({}), |effort| json!({"reasoningEffort":effort}))
        }
        _ => json!({}),
    }
}

pub fn has_summarization_reasoning_override(model: &Model) -> bool {
    let options = summarization_reasoning_options(model);
    options.get("reasoningEffort").is_some() || options.get("thinkingEnabled").is_some()
}

pub fn get_summary_text(message: &Value) -> String {
    if let Some(text) = message.get("content").and_then(Value::as_str) {
        return text.trim().to_owned();
    }
    message
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

pub fn is_assistant_message(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("assistant")
        && message.get("stopReason").is_some()
}

#[derive(Debug)]
pub enum SummaryStreamError {
    Provider(maho_ai::utils::event_stream::StreamError),
    IdleTimeout,
    DurationBudget,
}

pub async fn consume_summary_stream(
    stream: &maho_ai::types::AssistantMessageEventStream,
    controller: &maho_ai::utils::abort::AbortController,
    caller_signal: Option<&maho_ai::utils::abort::AbortSignal>,
    idle_timeout: std::time::Duration,
    max_duration: std::time::Duration,
    on_progress: &(dyn Fn(&str) + Sync),
) -> Result<Option<maho_ai::types::AssistantMessage>, SummaryStreamError> {
    let idle = tokio::time::sleep(idle_timeout);
    let duration = tokio::time::sleep(max_duration);
    tokio::pin!(idle, duration);
    let cancelled = async {
        match caller_signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(cancelled);
    loop {
        tokio::select! {
            biased;
            () = &mut cancelled => { controller.abort(None); stream.cancel().await.map_err(SummaryStreamError::Provider)?; return Ok(None); }
            () = &mut idle => { controller.abort(None); stream.cancel().await.map_err(SummaryStreamError::Provider)?; return Err(SummaryStreamError::IdleTimeout); }
            () = &mut duration => { controller.abort(None); stream.cancel().await.map_err(SummaryStreamError::Provider)?; return Err(SummaryStreamError::DurationBudget); }
            event = stream.next() => match event {
                Ok(Some(event)) => {
                    idle.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                    if let maho_ai::types::AssistantMessageEvent::TextDelta { delta, .. } = event
                        && !delta.is_empty() { on_progress(&delta); }
                }
                Ok(None) => break,
                Err(error) => {
                    controller.abort(None);
                    stream.cancel().await.map_err(SummaryStreamError::Provider)?;
                    if caller_signal.is_some_and(maho_ai::utils::abort::AbortSignal::aborted) {
                        return Ok(None);
                    }
                    return Err(SummaryStreamError::Provider(error));
                }
            }
        }
    }
    tokio::select! {
        biased;
        () = &mut cancelled => { controller.abort(None); stream.cancel().await.map_err(SummaryStreamError::Provider)?; Ok(None) }
        () = &mut idle => { controller.abort(None); stream.cancel().await.map_err(SummaryStreamError::Provider)?; Err(SummaryStreamError::IdleTimeout) }
        () = &mut duration => { controller.abort(None); stream.cancel().await.map_err(SummaryStreamError::Provider)?; Err(SummaryStreamError::DurationBudget) }
        result = stream.result() => {
            // Done/Error settles the message, not the provider relay's resources.
            stream.cancel().await.map_err(SummaryStreamError::Provider)?;
            if caller_signal.is_some_and(maho_ai::utils::abort::AbortSignal::aborted) {
                Ok(None)
            } else {
                result.map(Some).map_err(SummaryStreamError::Provider)
            }
        },
    }
}

pub type SummaryStreamRunner = std::sync::Arc<
    dyn Fn(
            &Model,
            &maho_ai::types::Context,
            maho_ai::types::StreamOptions,
        ) -> maho_ai::types::AssistantMessageEventStream
        + Send
        + Sync,
>;

/// Keep only schemas needed to replay Anthropic `tool_use` blocks. New calls are forbidden even
/// when the history requires those declarations.
pub fn summary_replay_tools(
    snapshot_tools: &[Tool],
    api: &str,
    messages: &[Message],
) -> Option<Vec<Tool>> {
    if api != "anthropic-messages" || snapshot_tools.is_empty() {
        return None;
    }
    let mut names: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for message in messages {
        match message {
            Message::ToolResult(result) if !result.tool_name.is_empty() => {
                names.insert(result.tool_name.as_str());
            }
            Message::Assistant(assistant) => {
                for block in &assistant.content {
                    if let maho_ai::types::ContentBlock::ToolCall(call) = block {
                        names.insert(call.name.as_str());
                    }
                }
            }
            _ => {}
        }
    }
    Some(
        snapshot_tools
            .iter()
            .filter(|tool| names.contains(tool.name.as_str()))
            .cloned()
            .collect(),
    )
}

/// System messages can redeclare tools even when `Context.tools` is absent.
fn without_tool_declarations(mut message: Message) -> Message {
    if let Message::System(system) = &mut message {
        system.tools_added.clear();
        system.tools_removed.clear();
    }
    message
}

pub struct SummaryRequestOptions<'a> {
    pub snapshot: &'a crate::speculative::SpeculativeCompactionSnapshot,
    pub messages: &'a [Value],
    pub prompt: &'a crate::prompts::CompactionPrompt,
    pub api_key: Option<String>,
    pub headers: Option<maho_ai::types::ProviderHeaders>,
    pub extra_body: Option<serde_json::Map<String, Value>>,
    pub signal: Option<&'a maho_ai::utils::abort::AbortSignal>,
    pub max_duration: std::time::Duration,
    pub omit_reasoning_options: bool,
    pub stream_runner: Option<&'a SummaryStreamRunner>,
    /// senpi `summarizationStream`: `{ ...options, cwd: context.cwd }`, the absolute session directory
    /// subprocess-backed providers (Claude SDK) need before they accept a summary request.
    pub cwd: Option<String>,
    /// senpi#3406: `sessionManager.getSessionId()` rides the summary request so OpenCode providers
    /// send `x-opencode-session` for it.
    pub session_id: Option<String>,
    /// Leave every picture out; for the attempts after a request the provider refused as too large
    /// (senpi#9482).
    pub without_images: bool,
    /// Called when the request about to be sent carries pictures.
    pub on_images_sent: Option<&'a (dyn Fn() + Sync)>,
}

fn carries_image(message: &maho_ai::types::Message) -> bool {
    let has_image = |blocks: &[maho_ai::types::ContentBlock]| {
        blocks
            .iter()
            .any(|block| matches!(block, maho_ai::types::ContentBlock::Image(_)))
    };
    match message {
        maho_ai::types::Message::User(user) => match &user.content {
            maho_ai::types::UserContent::Blocks(blocks) => has_image(blocks),
            maho_ai::types::UserContent::Text(_) => false,
        },
        maho_ai::types::Message::ToolResult(result) => has_image(&result.content),
        _ => false,
    }
}

pub async fn generate_summary_message(
    options: SummaryRequestOptions<'_>,
    on_progress: &(dyn Fn(&str) + Sync),
) -> Result<Option<maho_ai::types::AssistantMessage>, SummaryStreamError> {
    let _summary = maho_core::delivery_timing::begin_delivery_operation(
        maho_core::delivery_timing::DeliveryOperation::SummaryExtension,
    );
    let mut messages = options.messages.to_vec();
    messages.push(json!({"role":"user","content":[{"type":"text","text":options.prompt.user}],"timestamp":chrono::Utc::now().timestamp_millis()}));
    // senpi#9482: the summary request keeps the turn's image settings and budget, with no image
    // exempt from the budget, and can leave every image out on a retry.
    let transport = maho_core::messages::compaction_image_options(
        options.snapshot.image_settings.block_images,
        options.snapshot.image_settings.max_historical_images,
        options.without_images,
    );
    let mut typed = maho_core::messages::convert_to_llm_for_transport(messages, &transport)
        .into_iter()
        .map(serde_json::from_value)
        .collect::<Result<Vec<maho_ai::types::Message>, _>>()
        .map_err(|error| {
            SummaryStreamError::Provider(maho_ai::utils::event_stream::StreamError::new(
                error.to_string(),
            ))
        })?;
    // Signed thinking is bound to the conversation that produced it. The summary
    // request has its own system prompt and tools, and runs with thinking off,
    // which on adaptive-only models also drops the `drop_block` binding control;
    // replaying the signatures would then fail the whole request with a 400.
    for message in &mut typed {
        if let maho_ai::types::Message::Assistant(assistant) = message {
            std::sync::Arc::make_mut(assistant)
                .content
                .retain(|block| !matches!(block, maho_ai::types::ContentBlock::Thinking(_)));
        }
    }
    let messages = crate::repair_tool_pairs::repair_orphaned_tool_results(
        &crate::summarization_turn_order::normalize_summarization_turn_order(&typed),
        chrono::Utc::now().timestamp_millis(),
    );
    if options
        .snapshot
        .model
        .input
        .contains(&maho_ai::types::InputModality::Image)
        && messages.iter().any(carries_image)
        && let Some(on_images_sent) = options.on_images_sent
    {
        on_images_sent();
    }
    let model = &options.snapshot.model;
    let max_tokens = summary_max_tokens(model, options.snapshot.context_window);
    let replay_tools = summary_replay_tools(&options.snapshot.tools, &model.api, &messages);
    let messages: Vec<Message> = messages
        .into_iter()
        .map(without_tool_declarations)
        .collect();
    let context = maho_ai::types::Context {
        active_tool_names: None,
        system_prompt: Some(
            options
                .snapshot
                .system_prompt
                .as_deref()
                .unwrap_or(options.prompt.system)
                .into(),
        ),
        messages,
        tools: replay_tools.clone().filter(|tools| !tools.is_empty()),
    };
    let controller = maho_ai::utils::abort::AbortController::new();
    let mut stream_options = maho_ai::types::StreamOptions {
        max_tokens: Some(max_tokens),
        extra_body: options.extra_body,
        session_id: options.session_id,
        request: maho_ai::types::ProviderRequestOptions {
            api_key: options.api_key,
            headers: options.headers,
            signal: Some(controller.signal()),
            cwd: options.cwd,
            on_payload: Some(std::sync::Arc::new(|payload, model, _| {
                if model.api == "anthropic-messages" {
                    payload.as_object().map(|payload| {
                        Value::Object(
                            maho_ai::api::anthropic_tool_pairs::sanitize_anthropic_tool_pairs(
                                payload,
                            ),
                        )
                    })
                } else {
                    Some(payload.clone())
                }
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    if let Some(thinking) = summary_thinking_options(model, max_tokens).as_object() {
        stream_options.extra.extend(thinking.clone());
    }
    if !options.omit_reasoning_options
        && let Some(reasoning) = summarization_reasoning_options(model).as_object()
    {
        stream_options.extra.extend(reasoning.clone());
    }
    if replay_tools.as_ref().is_some_and(|tools| !tools.is_empty())
        || model.api == "claude-sdk-oauth"
    {
        stream_options
            .extra
            .insert("toolChoice".into(), json!("none"));
    }
    if model.api == "openai-completions" {
        stream_options
            .extra
            .insert("omitEmptyTools".into(), json!(true));
    }
    let stream = match options.stream_runner {
        Some(runner) => runner(model, &context, stream_options),
        None => maho_ai::compat::stream(model, &context, Some(stream_options)),
    };
    consume_summary_stream(
        &stream,
        &controller,
        options.signal,
        std::time::Duration::from_millis(300_000),
        options.max_duration,
        on_progress,
    )
    .await
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use maho_ai::{
        types::{AssistantMessage, AssistantMessageEvent, DoneReason},
        utils::{
            abort::AbortController,
            event_stream::{StreamError, create_assistant_message_event_stream},
        },
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Duration;

    #[tokio::test]
    async fn every_summary_exit_awaits_cleanup_and_relay_release() {
        for exit in ["done", "error", "abort"] {
            // Given a settled or cancelled stream with cleanup held at an exact barrier.
            let stream = create_assistant_message_event_stream();
            let (started, cleanup_started) = tokio::sync::oneshot::channel();
            let (release, cleanup_release) = tokio::sync::oneshot::channel();
            let (stop_relay, relay_stopped) = tokio::sync::oneshot::channel();
            stream.set_cancellation_handler(Box::new(move || {
                Box::pin(async move {
                    started.send(()).expect("cleanup observed");
                    cleanup_release.await.expect("cleanup release");
                    stop_relay.send(()).expect("relay still owned");
                    Ok(())
                })
            }));
            let released = Arc::new(AtomicBool::new(false));
            let observed = Arc::clone(&released);
            stream.set_cancellation_task(tokio::spawn(async move {
                relay_stopped.await.expect("relay stop");
                observed.store(true, Ordering::SeqCst);
            }));
            let caller = AbortController::new();
            match exit {
                "done" => {
                    let response: AssistantMessage = serde_json::from_value(json!({
                        "content":[],"api":"faux","provider":"faux","model":"faux",
                        "usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,
                            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
                        "stopReason":"stop","timestamp":0
                    }))
                    .expect("assistant fixture");
                    stream.push(AssistantMessageEvent::Done {
                        reason: DoneReason::Stop,
                        message: response,
                    });
                }
                "error" => stream.fail(StreamError::new("provider failed")),
                "abort" => caller.abort(None),
                _ => unreachable!("test case"),
            }

            // When the consumer reaches its abandonment boundary.
            let consumer = tokio::spawn(async move {
                consume_summary_stream(
                    &stream,
                    &AbortController::new(),
                    Some(&caller.signal()),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &|_| {},
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(5), cleanup_started)
                .await
                .expect("cleanup starts")
                .expect("cleanup notification");

            // Then no result escapes before both cleanup and the relay have finished.
            assert!(!consumer.is_finished());
            release.send(()).expect("release cleanup");
            let result = tokio::time::timeout(Duration::from_secs(5), consumer)
                .await
                .expect("consumer settles")
                .expect("consumer task");
            assert!(released.load(Ordering::SeqCst));
            match exit {
                "done" => assert!(result.expect("summary").is_some()),
                "error" => assert!(matches!(result, Err(SummaryStreamError::Provider(_)))),
                "abort" => assert!(result.expect("stand down").is_none()),
                _ => unreachable!("test case"),
            }
        }
    }
}
