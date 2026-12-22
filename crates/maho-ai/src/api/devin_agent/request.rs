//! Port of senpi packages/ai/src/api/devin-agent/request.ts.
//!
//! Builds the Cascade `GetChatMessage` request from senpi's provider-neutral context. Cascade has no
//! system role: the system prompt travels in the top-level `prompt` field, and history is a flat
//! list of `ChatMessagePrompt` entries whose `source` carries the role. Message ids must be
//! UUID-shaped; they are derived deterministically from the conversation id and the entry index so a
//! retried turn re-sends the same ids instead of forking the server-side transcript, while a native
//! Devin turn is replayed under the id the server minted for it.

use crate::api::cursor_agent::deterministic_id::deterministic_uuid;
use crate::api::devin_agent::r#gen::cascade_pb::{
    CacheControlType, ChatMessagePrompt, ChatMessageRequestType, ChatMessageSource, ChatToolCall,
    ChatToolChoice, ChatToolDefinition, CompletionConfiguration, ConversationalPlannerMode,
    GetChatMessageRequest, ImageData, PromptCacheOptions, chat_tool_choice,
};
use crate::api::devin_agent::metadata::devin_cli_metadata;
use crate::types::{ContentBlock, Context, Message, Model, Tool, UserContent};
use crate::utils::tool_schema_compat::normalize_tool_parameters_for_object_root;

/// `DEVIN_DEFAULT_STOP_PATTERNS`: Cascade's own stop vocabulary; the server echoes these as
/// STOP_PATTERN.
pub const DEVIN_DEFAULT_STOP_PATTERNS: [&str; 5] = [
    "<|user|>",
    "<|bot|>",
    "<|context_request|>",
    "<|endoftext|>",
    "<|end_of_turn|>",
];

const DEFAULT_TEMPERATURE: f64 = 0.4;
/// Cascade refuses a temperature of exactly 0 (proto3 drops it) with an opaque invalid_argument.
const MIN_TEMPERATURE: f64 = 0.0001;

/// `DevinModelAssignment`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevinModelAssignment {
    pub model_uid: String,
    pub assignment_jwt: String,
}

/// `DevinChatRequestInput`.
pub struct DevinChatRequestInput<'a> {
    pub model: &'a Model,
    pub context: &'a Context,
    pub api_key: Option<&'a str>,
    pub user_jwt: Option<&'a str>,
    pub cascade_id: &'a str,
    pub assignment: Option<&'a DevinModelAssignment>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub stop_sequences: Option<&'a [String]>,
}

/// `buildDevinChatRequest`.
pub fn build_devin_chat_request(input: &DevinChatRequestInput<'_>) -> GetChatMessageRequest {
    let temperature = input
        .temperature
        .unwrap_or(DEFAULT_TEMPERATURE)
        .max(MIN_TEMPERATURE);
    let mut stop_patterns: Vec<String> = DEVIN_DEFAULT_STOP_PATTERNS
        .iter()
        .map(|pattern| (*pattern).to_owned())
        .collect();
    stop_patterns.extend(input.stop_sequences.unwrap_or_default().iter().cloned());
    let chat_model_uid = match input.assignment {
        Some(assignment) => assignment.model_uid.clone(),
        None => input
            .model
            .upstream_model_id
            .clone()
            .unwrap_or_else(|| input.model.id.clone()),
    };
    GetChatMessageRequest {
        metadata: Some(devin_cli_metadata(
            input.api_key,
            input.user_jwt.unwrap_or_default(),
        )),
        prompt: input.context.system_prompt.clone().unwrap_or_default(),
        chat_message_prompts: map_history(&input.context.messages, input.cascade_id, input.model),
        use_internal_chat_model: false,
        request_type: ChatMessageRequestType::Cascade as i32,
        configuration: Some(CompletionConfiguration {
            num_completions: 1,
            max_tokens: input.max_tokens.unwrap_or(input.model.max_tokens),
            max_newlines: 200,
            min_log_probability: 0.0,
            temperature,
            first_temperature: temperature,
            top_k: 50,
            top_p: input.top_p.unwrap_or(1.0),
            stop_patterns,
            seed: 0,
            fim_eot_prob_threshold: 1.0,
        }),
        tools: input
            .context
            .tools
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(tool_definition)
            .collect(),
        disable_parallel_tool_calls: input
            .model
            .compat
            .as_ref()
            .and_then(|compat| compat.devin_agent().supports_parallel_tool_calls)
            != Some(true),
        tool_choice: Some(ChatToolChoice {
            choice: Some(chat_tool_choice::Choice::OptionName(String::from("auto"))),
        }),
        system_prompt_cache_options: Some(PromptCacheOptions {
            r#type: CacheControlType::Ephemeral as i32,
        }),
        chat_model_name: String::new(),
        cascade_id: input.cascade_id.to_owned(),
        prompt_id: String::new(),
        planner_mode: ConversationalPlannerMode::Default as i32,
        chat_model_uid,
        execution_id: uuid::Uuid::new_v4().to_string(),
        model_assignment_jwt: input
            .assignment
            .map(|assignment| assignment.assignment_jwt.clone()),
    }
}

/// `buildDevinRouterPrompt`: the router scores the latest user turn alone; the chat request mints
/// the turn's id.
pub fn build_devin_router_prompt(messages: &[Message]) -> Option<ChatMessagePrompt> {
    for message in messages.iter().rev() {
        if let Message::User(user) = message {
            return Some(user_prompt(user, ""));
        }
    }
    None
}

fn tool_definition(tool: &Tool) -> ChatToolDefinition {
    ChatToolDefinition {
        name: tool.name.clone(),
        description: tool.description.clone(),
        // Cascade's Anthropic-family backend rejects every request whose tool schema has a root
        // anyOf/oneOf/allOf (`invalid_argument`); nested combinators are accepted (senpi#3119).
        json_schema_string: serde_json::to_string(&normalize_tool_parameters_for_object_root(
            tool.parameters
                .as_object()
                .unwrap_or(&serde_json::Map::new()),
        ))
        .unwrap_or_else(|_| String::from("{}")),
        attribution_field_names: Vec::new(),
        server_name: String::new(),
        read_only_hint: None,
        computer_use_config: None,
        is_custom_tool: None,
        strict: false,
    }
}

fn map_history(messages: &[Message], cascade_id: &str, model: &Model) -> Vec<ChatMessagePrompt> {
    let mut prompts: Vec<ChatMessagePrompt> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let seed = format!("{cascade_id}\u{0}{index}\u{0}{}", message.role());
        match message {
            Message::User(user) => prompts.push(user_prompt(user, &deterministic_uuid(&seed))),
            Message::Assistant(assistant) => {
                if let Some(prompt) = assistant_prompt(
                    assistant,
                    model,
                    &format!("bot-{}", deterministic_uuid(&seed)),
                ) {
                    prompts.push(prompt);
                }
            }
            Message::ToolResult(tool_result) => prompts.push(tool_result_prompt(
                tool_result,
                &deterministic_uuid(&format!("{seed}\u{0}{}", tool_result.tool_call_id)),
            )),
            Message::System(_) | Message::ConfigurationUpdate(_) => {}
        }
    }
    prompts
}

fn user_prompt(message: &crate::types::UserMessage, message_id: &str) -> ChatMessagePrompt {
    let (text, images) = match &message.content {
        UserContent::Text(text) => (text.clone(), Vec::new()),
        UserContent::Blocks(blocks) => split_content(blocks),
    };
    ChatMessagePrompt {
        message_id: message_id.to_owned(),
        source: ChatMessageSource::User as i32,
        prompt: text,
        num_tokens: 0,
        safe_for_code_telemetry: false,
        tool_calls: Vec::new(),
        tool_call_id: String::new(),
        prompt_cache_options: None,
        tool_result_is_error: false,
        images,
        thinking: String::new(),
        signature: String::new(),
        thinking_redacted: false,
        signature_type: String::new(),
    }
}

fn assistant_prompt(
    message: &crate::types::AssistantMessage,
    model: &Model,
    fallback_id: &str,
) -> Option<ChatMessagePrompt> {
    let native =
        message.api == model.api && message.provider == model.provider && message.model == model.id;
    let mut text = String::new();
    let mut thinking = String::new();
    let mut signature = String::new();
    let mut tool_calls: Vec<ChatToolCall> = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text(block) => text.push_str(&block.text),
            ContentBlock::Thinking(block) => {
                thinking.push_str(&block.thinking);
                if native
                    && signature.is_empty()
                    && let Some(block_signature) = block.thinking_signature.as_ref()
                {
                    signature = block_signature.clone();
                }
            }
            ContentBlock::ToolCall(block) => tool_calls.push(ChatToolCall {
                id: block.id.clone(),
                name: block.name.clone(),
                arguments_json: serde_json::to_string(&block.arguments)
                    .unwrap_or_else(|_| String::from("{}")),
                invalid_json_str: String::new(),
                invalid_json_err: String::new(),
                is_custom_tool_call: false,
            }),
            _ => {}
        }
    }
    if text.is_empty() && thinking.is_empty() && signature.is_empty() && tool_calls.is_empty() {
        return None;
    }
    let message_id = if native {
        message
            .response_id
            .clone()
            .unwrap_or_else(|| fallback_id.to_owned())
    } else {
        fallback_id.to_owned()
    };
    Some(ChatMessagePrompt {
        message_id,
        source: ChatMessageSource::System as i32,
        prompt: text,
        num_tokens: 0,
        safe_for_code_telemetry: false,
        tool_calls,
        tool_call_id: String::new(),
        prompt_cache_options: None,
        tool_result_is_error: false,
        images: Vec::new(),
        thinking,
        signature,
        thinking_redacted: false,
        signature_type: String::new(),
    })
}

fn tool_result_prompt(
    message: &crate::types::ToolResultMessage,
    message_id: &str,
) -> ChatMessagePrompt {
    let (text, images) = split_content(&message.content);
    ChatMessagePrompt {
        message_id: message_id.to_owned(),
        source: ChatMessageSource::Tool as i32,
        prompt: text,
        num_tokens: 0,
        safe_for_code_telemetry: false,
        tool_calls: Vec::new(),
        tool_call_id: message.tool_call_id.clone(),
        prompt_cache_options: None,
        tool_result_is_error: message.is_error,
        images,
        thinking: String::new(),
        signature: String::new(),
        thinking_redacted: false,
        signature_type: String::new(),
    }
}

fn split_content(content: &[ContentBlock]) -> (String, Vec<ImageData>) {
    let mut text = String::new();
    let mut images: Vec<ImageData> = Vec::new();
    for block in content.iter().map(crate::utils::text::text_or_image) {
        match &block {
            ContentBlock::Text(block) => text.push_str(&block.text),
            ContentBlock::Image(block) => images.push(ImageData {
                base64_data: block.data.clone(),
                mime_type: block.mime_type.clone(),
                caption: String::new(),
            }),
            _ => {}
        }
    }
    (text, images)
}

/// JSON view of the chat request handed to the `onPayload` hook. Exposes the prompt,
/// message history, tool definitions, model identity and completion configuration so hooks
/// can inspect or rewrite them before the protobuf frame is encoded.
pub fn chat_request_payload(request: &GetChatMessageRequest) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert("prompt".to_owned(), serde_json::json!(request.prompt));
    let messages: Vec<serde_json::Value> = request
        .chat_message_prompts
        .iter()
        .map(|entry| {
            let tool_calls: Vec<serde_json::Value> = entry
                .tool_calls
                .iter()
                .map(|call| {
                    serde_json::json!({
                        "id": call.id,
                        "name": call.name,
                        "argumentsJson": call.arguments_json,
                    })
                })
                .collect();
            let images: Vec<serde_json::Value> = entry
                .images
                .iter()
                .map(|image| {
                    serde_json::json!({
                        "mimeType": image.mime_type,
                        "caption": image.caption,
                    })
                })
                .collect();
            serde_json::json!({
                "messageId": entry.message_id,
                "source": entry.source,
                "prompt": entry.prompt,
                "toolCallId": entry.tool_call_id,
                "toolResultIsError": entry.tool_result_is_error,
                "thinking": entry.thinking,
                "toolCalls": tool_calls,
                "images": images,
            })
        })
        .collect();
    object.insert(
        "chatMessagePrompts".to_owned(),
        serde_json::Value::Array(messages),
    );
    let tools: Vec<serde_json::Value> = request
        .tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "jsonSchemaString": tool.json_schema_string,
                "strict": tool.strict,
            })
        })
        .collect();
    object.insert("tools".to_owned(), serde_json::Value::Array(tools));
    object.insert(
        "chatModelName".to_owned(),
        serde_json::json!(request.chat_model_name),
    );
    object.insert(
        "chatModelUid".to_owned(),
        serde_json::json!(request.chat_model_uid),
    );
    object.insert(
        "cascadeId".to_owned(),
        serde_json::json!(request.cascade_id),
    );
    if let Some(configuration) = &request.configuration {
        object.insert(
            "configuration".to_owned(),
            serde_json::json!({
                "maxTokens": configuration.max_tokens,
                "temperature": configuration.temperature,
                "topP": configuration.top_p,
                "stopPatterns": configuration.stop_patterns,
            }),
        );
    }
    serde_json::Value::Object(object)
}

/// Applies changes returned by an `onPayload` hook back onto the `GetChatMessageRequest`
/// before protobuf encoding. Only recognized fields with matching types are updated; extra
/// keys are ignored so provider-agnostic hooks remain safe.
pub fn apply_chat_request_payload(
    request: &mut GetChatMessageRequest,
    payload: &serde_json::Value,
) {
    let Some(object) = payload.as_object() else {
        return;
    };
    if let Some(prompt) = object.get("prompt").and_then(serde_json::Value::as_str) {
        request.prompt = prompt.to_owned();
    }
    if let Some(name) = object
        .get("chatModelName")
        .and_then(serde_json::Value::as_str)
    {
        request.chat_model_name = name.to_owned();
    }
    if let Some(uid) = object
        .get("chatModelUid")
        .and_then(serde_json::Value::as_str)
    {
        request.chat_model_uid = uid.to_owned();
    }
    if let Some(cascade_id) = object.get("cascadeId").and_then(serde_json::Value::as_str) {
        request.cascade_id = cascade_id.to_owned();
    }
    if let Some(cfg_value) = object
        .get("configuration")
        .and_then(serde_json::Value::as_object)
        && let Some(cfg) = request.configuration.as_mut()
    {
        if let Some(max_tokens) = cfg_value
            .get("maxTokens")
            .and_then(serde_json::Value::as_u64)
        {
            cfg.max_tokens = max_tokens;
        }
        if let Some(temperature) = cfg_value
            .get("temperature")
            .and_then(serde_json::Value::as_f64)
        {
            let clamped = temperature.max(MIN_TEMPERATURE);
            cfg.temperature = clamped;
            cfg.first_temperature = clamped;
        }
        if let Some(top_p) = cfg_value.get("topP").and_then(serde_json::Value::as_f64) {
            cfg.top_p = top_p;
        }
        if let Some(patterns) = cfg_value
            .get("stopPatterns")
            .and_then(serde_json::Value::as_array)
            && patterns.iter().all(serde_json::Value::is_string)
        {
            cfg.stop_patterns = patterns
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect();
        }
    }
    if let Some(messages) = object
        .get("chatMessagePrompts")
        .and_then(serde_json::Value::as_array)
    {
        for (target, item) in request.chat_message_prompts.iter_mut().zip(messages.iter()) {
            apply_message_prompt_patch(target, item);
        }
        if messages.len() < request.chat_message_prompts.len() {
            request.chat_message_prompts.truncate(messages.len());
        } else if messages.len() > request.chat_message_prompts.len() {
            for item in &messages[request.chat_message_prompts.len()..] {
                let mut entry = ChatMessagePrompt {
                    message_id: String::new(),
                    source: ChatMessageSource::User as i32,
                    prompt: String::new(),
                    num_tokens: 0,
                    safe_for_code_telemetry: false,
                    tool_calls: Vec::new(),
                    tool_call_id: String::new(),
                    prompt_cache_options: None,
                    tool_result_is_error: false,
                    images: Vec::new(),
                    thinking: String::new(),
                    signature: String::new(),
                    thinking_redacted: false,
                    signature_type: String::new(),
                };
                apply_message_prompt_patch(&mut entry, item);
                request.chat_message_prompts.push(entry);
            }
        }
    }
    if let Some(tools) = object.get("tools").and_then(serde_json::Value::as_array) {
        for (target, item) in request.tools.iter_mut().zip(tools.iter()) {
            apply_tool_definition_patch(target, item);
        }
        if tools.len() < request.tools.len() {
            request.tools.truncate(tools.len());
        } else if tools.len() > request.tools.len() {
            for item in &tools[request.tools.len()..] {
                let mut tool = ChatToolDefinition {
                    name: String::new(),
                    description: String::new(),
                    json_schema_string: String::from("{}"),
                    attribution_field_names: Vec::new(),
                    server_name: String::new(),
                    read_only_hint: None,
                    computer_use_config: None,
                    is_custom_tool: None,
                    strict: false,
                };
                apply_tool_definition_patch(&mut tool, item);
                request.tools.push(tool);
            }
        }
    }
}

fn apply_message_prompt_patch(target: &mut ChatMessagePrompt, item: &serde_json::Value) {
    let Some(obj) = item.as_object() else {
        return;
    };
    if let Some(id) = obj.get("messageId").and_then(serde_json::Value::as_str) {
        target.message_id = id.to_owned();
    }
    if let Some(source) = obj
        .get("source")
        .and_then(serde_json::Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
    {
        target.source = source;
    }
    if let Some(prompt) = obj.get("prompt").and_then(serde_json::Value::as_str) {
        target.prompt = prompt.to_owned();
    }
    if let Some(tool_call_id) = obj.get("toolCallId").and_then(serde_json::Value::as_str) {
        target.tool_call_id = tool_call_id.to_owned();
    }
    if let Some(is_error) = obj
        .get("toolResultIsError")
        .and_then(serde_json::Value::as_bool)
    {
        target.tool_result_is_error = is_error;
    }
    if let Some(thinking) = obj.get("thinking").and_then(serde_json::Value::as_str) {
        target.thinking = thinking.to_owned();
    }
    if let Some(calls) = obj.get("toolCalls").and_then(serde_json::Value::as_array) {
        for (call, call_value) in target.tool_calls.iter_mut().zip(calls.iter()) {
            if let Some(call_obj) = call_value.as_object() {
                if let Some(id) = call_obj.get("id").and_then(serde_json::Value::as_str) {
                    call.id = id.to_owned();
                }
                if let Some(name) = call_obj.get("name").and_then(serde_json::Value::as_str) {
                    call.name = name.to_owned();
                }
                if let Some(args) = call_obj
                    .get("argumentsJson")
                    .and_then(serde_json::Value::as_str)
                {
                    call.arguments_json = args.to_owned();
                }
            }
        }
        if calls.len() < target.tool_calls.len() {
            target.tool_calls.truncate(calls.len());
        } else if calls.len() > target.tool_calls.len() {
            for call_value in &calls[target.tool_calls.len()..] {
                if let Some(call_obj) = call_value.as_object() {
                    target.tool_calls.push(ChatToolCall {
                        id: call_obj
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        name: call_obj
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        arguments_json: call_obj
                            .get("argumentsJson")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("{}")
                            .to_owned(),
                        invalid_json_str: String::new(),
                        invalid_json_err: String::new(),
                        is_custom_tool_call: false,
                    });
                }
            }
        }
    }
}

fn apply_tool_definition_patch(target: &mut ChatToolDefinition, item: &serde_json::Value) {
    let Some(obj) = item.as_object() else {
        return;
    };
    if let Some(name) = obj.get("name").and_then(serde_json::Value::as_str) {
        target.name = name.to_owned();
    }
    if let Some(description) = obj.get("description").and_then(serde_json::Value::as_str) {
        target.description = description.to_owned();
    }
    if let Some(schema) = obj
        .get("jsonSchemaString")
        .and_then(serde_json::Value::as_str)
    {
        target.json_schema_string = schema.to_owned();
    }
    if let Some(strict) = obj.get("strict").and_then(serde_json::Value::as_bool) {
        target.strict = strict;
    }
}
