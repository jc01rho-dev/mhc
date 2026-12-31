//! Port of senpi packages/ai/src/api/transform-messages.ts.

use crate::types::{
    AssistantMessage, ContentBlock, ImageContent, Message, Model, TextContent, ToolResultMessage,
    UserContent, is_video_mime_type,
};
use crate::utils::diagnostics::now_ms;
use crate::utils::replay_header::describe_replay_text;

const NON_VISION_USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const NON_VISION_TOOL_IMAGE_PLACEHOLDER: &str =
    "(tool image omitted: model does not support images)";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageDowngradeOptions {
    pub image_description_tool: Option<String>,
}

/// The media kind a block carries on the wire. Older transcripts stored video bytes in image
/// blocks (`video/*` mime type), so those still count as video.
fn media_kind(block: &ContentBlock) -> Option<&'static str> {
    match block {
        ContentBlock::Image(image) if is_video_mime_type(&image.mime_type) => Some("video"),
        ContentBlock::Image(_) => Some("image"),
        ContentBlock::Audio(_) => Some("audio"),
        ContentBlock::Video(_) => Some("video"),
        _ => None,
    }
}

pub fn downgrade_unsupported_images(
    messages: &[Message],
    model: &Model,
    options: &ImageDowngradeOptions,
) -> Vec<Message> {
    use crate::types::InputModality;
    let tool = options
        .image_description_tool
        .as_deref()
        .filter(|tool| !tool.is_empty());
    let user_image_placeholder = match tool {
        Some(tool) => std::borrow::Cow::Owned(format!(
            "(image omitted: this model cannot see images; {tool} describes an image given its file path)"
        )),
        None => std::borrow::Cow::Borrowed(NON_VISION_USER_IMAGE_PLACEHOLDER),
    };
    let tool_image_placeholder = match tool {
        Some(tool) => std::borrow::Cow::Owned(format!(
            "(tool image omitted: this model cannot see images; call {tool} with the image's file path for a description)"
        )),
        None => std::borrow::Cow::Borrowed(NON_VISION_TOOL_IMAGE_PLACEHOLDER),
    };

    let downgrade = |content: &[ContentBlock], is_tool: bool| -> Vec<ContentBlock> {
        let mut result: Vec<ContentBlock> = Vec::with_capacity(content.len());
        for block in content {
            let kind = media_kind(block);
            let supported = match kind {
                None => true,
                Some("image") => model.input.contains(&InputModality::Image),
                Some("audio") => model.input.contains(&InputModality::Audio),
                Some("video") => model.input.contains(&InputModality::Video),
                Some(_) => true,
            };
            if supported {
                result.push(block.clone());
                continue;
            }
            let placeholder = match kind {
                Some("image") if is_tool => tool_image_placeholder.to_string(),
                Some("image") => user_image_placeholder.to_string(),
                Some(kind) => format!(
                    "({}{kind} omitted: model does not support {kind} input)",
                    if is_tool { "tool " } else { "" }
                ),
                None => unreachable!("unsupported media always has a kind"),
            };
            let is_duplicate =
                matches!(result.last(), Some(ContentBlock::Text(text)) if text.text == placeholder);
            if !is_duplicate {
                result.push(ContentBlock::text(placeholder));
            }
        }
        result
    };

    messages
        .iter()
        .map(|msg| match msg {
            Message::User(user) => {
                let UserContent::Blocks(blocks) = &user.content else {
                    return msg.clone();
                };
                let mut user = user.clone();
                user.content = UserContent::Blocks(downgrade(blocks, false));
                Message::User(user)
            }
            Message::ToolResult(result) => {
                let mut result = result.clone();
                result.content = downgrade(&result.content, true);
                Message::ToolResult(result)
            }
            other => other.clone(),
        })
        .collect()
}

/// Tool results can carry an already-prefixed `data:<mime>;base64,...` payload even though
/// `ImageContent.data` is raw base64. Strip only the canonical prefix for the declared MIME
/// type so serializers never add a second prefix; leave raw and arbitrary payloads untouched.
/// Port of senpi `normalizeToolResultImageData` (a6309f70e8).
fn normalize_tool_result_image_data(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .map(|message| {
            let Message::ToolResult(result) = message else {
                return message.clone();
            };
            let mut changed = false;
            let content = result
                .content
                .iter()
                .map(|block| {
                    let ContentBlock::Image(image) = block else {
                        return block.clone();
                    };
                    let prefix = format!("data:{};base64,", image.mime_type);
                    let Some(data) = image.data.strip_prefix(&prefix) else {
                        return block.clone();
                    };
                    changed = true;
                    ContentBlock::Image(ImageContent {
                        data: data.to_owned(),
                        ..image.clone()
                    })
                })
                .collect::<Vec<_>>();
            if !changed {
                return message.clone();
            }
            let mut result = result.clone();
            result.content = content;
            Message::ToolResult(result)
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransformMessagesOptions {
    /// Preserve provider-native thinking/reasoning replay state for the current model. When false,
    /// standalone same-model thinking is omitted, while thinking attached to tool calls is preserved
    /// for provider validation.
    pub preserve_thinking: Option<bool>,
    pub preserve_text_signatures: Option<bool>,
    /// Preserve same-model thinking blocks that do not carry a usable signature so provider adapters
    /// can downgrade them to plain text or provider-specific compatibility payloads.
    pub preserve_unsigned_thinking: Option<bool>,
    /// Normalize tool-call IDs even when stored provider/API/model metadata match the target.
    pub normalize_same_model_tool_call_ids: Option<bool>,
}

pub type NormalizeToolCallId<'a> = &'a dyn Fn(&str, &Model, &AssistantMessage) -> String;

/// Whether a tool call's Chat Completions Google signature may be replayed to the target model.
/// `preserve_provider_state` is `preserve_thinking || has_tool_calls`, so a tool-call block always
/// preserves provider state; the parameter keeps the replay boundary explicit (senpi#7893).
fn replays_google_tool_signature(
    is_same_model: bool,
    preserve_provider_state: bool,
    target_api: &str,
) -> bool {
    is_same_model && preserve_provider_state && target_api == "openai-completions"
}

pub fn transform_messages(
    messages: &[Message],
    model: &Model,
    normalize_tool_call_id: Option<NormalizeToolCallId<'_>>,
    options: &TransformMessagesOptions,
) -> Vec<Message> {
    transform_messages_with_sources(messages, model, normalize_tool_call_id, options)
        .into_iter()
        .map(|(message, _)| message)
        .collect()
}

/// [`transform_messages`] plus the index in `messages` each output message was derived from;
/// `None` marks a synthesized message (the "No result provided" tool result). senpi carries
/// request-local provenance on the message object itself; a typed `Message` cannot, so the
/// Responses converter's `sealContextProvenance` pass maps provenance back through this index.
pub fn transform_messages_with_sources(
    messages: &[Message],
    model: &Model,
    normalize_tool_call_id: Option<NormalizeToolCallId<'_>>,
    options: &TransformMessagesOptions,
) -> Vec<(Message, Option<usize>)> {
    use std::collections::HashMap;

    let normalized_messages = normalize_tool_result_image_data(messages);
    let mut tool_call_id_map: HashMap<String, String> = HashMap::new();
    let image_aware_messages = downgrade_unsupported_images(
        &normalized_messages,
        model,
        &ImageDowngradeOptions::default(),
    );
    let preserve_thinking = options.preserve_thinking.unwrap_or(true);
    let preserve_text_signatures = options.preserve_text_signatures.unwrap_or(false);
    let preserve_unsigned_thinking = options.preserve_unsigned_thinking.unwrap_or(false);
    let normalize_same_model_tool_call_ids =
        options.normalize_same_model_tool_call_ids.unwrap_or(false);

    let transformed: Vec<Message> = image_aware_messages
        .into_iter()
        .map(|msg| match msg {
            Message::User(_) => msg,
            Message::ToolResult(result) => match tool_call_id_map.get(&result.tool_call_id) {
                Some(normalized) if normalized != &result.tool_call_id => {
                    let mut result = result;
                    result.tool_call_id = normalized.clone();
                    Message::ToolResult(result)
                }
                _ => Message::ToolResult(result),
            },
            Message::System(_) | Message::ConfigurationUpdate(_) => msg,
            Message::Assistant(assistant) => {
                let is_same_model = assistant.provider == model.provider
                    && assistant.api == model.api
                    && assistant.model == model.id;
                let has_tool_calls = assistant
                    .content
                    .iter()
                    .any(|block| block.type_name() == "toolCall");
                let preserve_provider_state = preserve_thinking || has_tool_calls;

                let mut transformed_content: Vec<ContentBlock> =
                    Vec::with_capacity(assistant.content.len());
                for block in &assistant.content {
                    match block {
                        ContentBlock::Thinking(thinking) => {
                            if thinking.redacted == Some(true) {
                                if is_same_model {
                                    transformed_content.push(block.clone());
                                }
                                continue;
                            }
                            let has_usable_signature = thinking
                                .thinking_signature
                                .as_ref()
                                .is_some_and(|signature| !signature.trim().is_empty());
                            if is_same_model
                                && has_usable_signature
                                && (preserve_provider_state || thinking.thinking.trim().is_empty())
                            {
                                transformed_content.push(block.clone());
                                continue;
                            }
                            if thinking.thinking.trim().is_empty() {
                                continue;
                            }
                            if is_same_model {
                                if preserve_provider_state
                                    || (preserve_unsigned_thinking && !has_usable_signature)
                                {
                                    transformed_content.push(block.clone());
                                }
                                continue;
                            }
                            // SAFETY-DIVERGENCE(transform-messages.ts): upstream replays another
                            // model's reasoning as plain assistant text (except for Google targets
                            // since senpi#8813); mhc drops it for every target. Sent as an
                            // assistant turn, that text reads as forged chain-of-thought/prefill
                            // to Claude 5.5, which refuses with output=0 (stop_reason refusal,
                            // surfaced as content_filter) after any mid-session model switch.
                            // The visible answer and tool calls are kept; only reasoning is dropped.
                        }
                        ContentBlock::Text(text) => {
                            let described = describe_replay_text(&text.text);
                            if described != text.text {
                                transformed_content.push(ContentBlock::Text(TextContent {
                                    text: described,
                                    ..TextContent::default()
                                }));
                            } else if is_same_model
                                && (preserve_provider_state || preserve_text_signatures)
                            {
                                transformed_content.push(block.clone());
                            } else {
                                transformed_content.push(ContentBlock::Text(TextContent {
                                    text: text.text.clone(),
                                    ..TextContent::default()
                                }));
                            }
                        }
                        ContentBlock::ToolCall(tool_call) => {
                            let mut normalized_tool_call = tool_call.clone();
                            if (!is_same_model || !preserve_provider_state)
                                && tool_call.thought_signature.is_some()
                            {
                                normalized_tool_call.thought_signature = None;
                            }
                            if !replays_google_tool_signature(
                                is_same_model,
                                preserve_provider_state,
                                &model.api,
                            ) && tool_call
                                .open_ai_completions_google_thought_signature
                                .is_some()
                            {
                                normalized_tool_call.open_ai_completions_google_thought_signature =
                                    None;
                            }
                            if (!is_same_model || normalize_same_model_tool_call_ids)
                                && let Some(normalize) = normalize_tool_call_id
                            {
                                {
                                    let normalized_id = normalize(&tool_call.id, model, &assistant);
                                    if normalized_id != tool_call.id {
                                        tool_call_id_map
                                            .insert(tool_call.id.clone(), normalized_id.clone());
                                        normalized_tool_call.id = normalized_id;
                                    }
                                }
                            }
                            transformed_content.push(ContentBlock::ToolCall(normalized_tool_call));
                        }
                        other => transformed_content.push(other.clone()),
                    }
                }

                let mut assistant = std::sync::Arc::unwrap_or_clone(assistant);
                assistant.content = transformed_content;
                Message::Assistant(std::sync::Arc::new(assistant))
            }
        })
        .collect();

    let mut result: Vec<(Message, Option<usize>)> = Vec::with_capacity(transformed.len());
    let mut tool_results_by_id: HashMap<String, Vec<(ToolResultMessage, usize, bool)>> =
        HashMap::new();
    let mut next_tool_call_index_by_id: HashMap<String, Vec<usize>> = HashMap::new();
    let mut dropped_call_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (source_index, message) in transformed.iter().enumerate() {
        match message {
            Message::ToolResult(result_message) => {
                tool_results_by_id
                    .entry(result_message.tool_call_id.clone())
                    .or_default()
                    .push((result_message.clone(), source_index, false));
                continue;
            }
            Message::Assistant(assistant) => {
                if assistant.stop_reason == crate::types::StopReason::Error
                    || assistant.stop_reason == crate::types::StopReason::Aborted
                {
                    for block in &assistant.content {
                        if let ContentBlock::ToolCall(tool_call) = block {
                            dropped_call_ids.insert(tool_call.id.clone());
                        }
                    }
                    continue;
                }
                for block in &assistant.content {
                    if let ContentBlock::ToolCall(tool_call) = block {
                        next_tool_call_index_by_id
                            .entry(tool_call.id.clone())
                            .or_default()
                            .push(source_index);
                    }
                }
            }
            _ => {}
        }
    }

    for (source_index, message) in transformed.iter().enumerate() {
        match message {
            Message::ToolResult(result_message) => {
                let entry = tool_results_by_id
                    .get(&result_message.tool_call_id)
                    .and_then(|entries| {
                        entries.iter().find(|(_, index, _)| *index == source_index)
                    });
                let consumed = entry.is_some_and(|(_, _, consumed)| *consumed);
                if !consumed
                    && (!dropped_call_ids.contains(&result_message.tool_call_id)
                        || next_tool_call_index_by_id.contains_key(&result_message.tool_call_id))
                {
                    result.push((
                        Message::ToolResult(result_message.clone()),
                        Some(source_index),
                    ));
                }
                continue;
            }
            Message::Assistant(assistant) => {
                if assistant.stop_reason == crate::types::StopReason::Error
                    || assistant.stop_reason == crate::types::StopReason::Aborted
                {
                    continue;
                }

                result.push((message.clone(), Some(source_index)));
                for block in &assistant.content {
                    let ContentBlock::ToolCall(tool_call) = block else {
                        continue;
                    };
                    let next_declaration_index = next_tool_call_index_by_id
                        .get(&tool_call.id)
                        .and_then(|indexes| {
                            indexes.iter().copied().find(|index| *index > source_index)
                        })
                        .unwrap_or(usize::MAX);
                    let matched = tool_results_by_id
                        .get_mut(&tool_call.id)
                        .and_then(|entries| {
                            entries.iter_mut().find(|(_, index, consumed)| {
                                !*consumed
                                    && *index > source_index
                                    && *index < next_declaration_index
                            })
                        });

                    if let Some((matched_message, matched_index, consumed)) = matched {
                        *consumed = true;
                        result.push((
                            Message::ToolResult(matched_message.clone()),
                            Some(*matched_index),
                        ));
                        continue;
                    }

                    result.push((
                        Message::ToolResult(ToolResultMessage {
                            nested_calls: None,
                            tool_call_id: tool_call.id.clone(),
                            tool_name: tool_call.name.clone(),
                            content: vec![ContentBlock::text("No result provided")],
                            details: None,
                            usage: None,
                            added_tool_names: None,
                            is_error: true,
                            timestamp: now_ms(),
                        }),
                        None,
                    ));
                }
            }
            other => result.push((other.clone(), Some(source_index))),
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{InputModality, ProviderId, StopReason, ThinkingContent, ToolCall, Usage};

    fn tool_result_image_message(data: &str, mime_type: &str) -> Message {
        Message::ToolResult(ToolResultMessage {
            nested_calls: None,
            tool_call_id: "call_1".into(),
            tool_name: "read".into(),
            content: vec![ContentBlock::Image(ImageContent {
                data: data.into(),
                mime_type: mime_type.into(),
            })],
            details: None,
            usage: None,
            added_tool_names: None,
            is_error: false,
            timestamp: 0,
        })
    }

    fn any_model() -> Model {
        crate::models_generated::get_builtin_provider_models("anthropic").expect("models")[0]
            .clone()
    }

    fn model_with_input(input: Vec<InputModality>) -> Model {
        let mut model = any_model();
        model.input = input;
        model
    }

    fn text_model() -> Model {
        model_with_input(vec![InputModality::Text])
    }

    fn assistant_message(content: Vec<ContentBlock>, stop_reason: StopReason) -> Message {
        Message::Assistant(std::sync::Arc::new(AssistantMessage {
            failure_source: None,
            credential_served_recently: None,
            timing: None,
            error_cause: None,
            prompt_cache_breakpoint: None,
            prompt_cache_diagnostics: None,
            thinking_level: None,
            provider_diagnostic: None,
            content,
            api: "anthropic-messages".into(),
            provider: ProviderId::from("anthropic"),
            model: String::new(),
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
        }))
    }

    fn user_image_message() -> Message {
        Message::User(crate::types::UserMessage {
            content: UserContent::Blocks(vec![
                ContentBlock::text("hi"),
                ContentBlock::Image(ImageContent {
                    data: "AA==".into(),
                    mime_type: "image/png".into(),
                }),
            ]),
            timestamp: 0,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })
    }

    #[test]
    fn strips_a_canonical_data_url_prefix_from_tool_result_images() {
        let messages = vec![tool_result_image_message(
            "data:image/png;base64,ZmFrZQ==",
            "image/png",
        )];
        let transformed = transform_messages(
            &messages,
            &model_with_input(vec![InputModality::Text, InputModality::Image]),
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::ToolResult(result) = &transformed[0] else {
            panic!("tool result")
        };
        let ContentBlock::Image(image) = &result.content[0] else {
            panic!("image block")
        };
        assert_eq!(image.data, "ZmFrZQ==");
    }

    #[test]
    fn leaves_raw_and_noncanonical_image_payloads_untouched() {
        let messages = vec![
            tool_result_image_message("ZmFrZQ==", "image/png"),
            tool_result_image_message("data:image/jpeg;base64,ZmFrZQ==", "image/png"),
            tool_result_image_message("data:image/png,ZmFrZQ==", "image/png"),
        ];
        let transformed = transform_messages(
            &messages,
            &model_with_input(vec![InputModality::Text, InputModality::Image]),
            None,
            &TransformMessagesOptions::default(),
        );
        let payloads: Vec<&str> = transformed
            .iter()
            .filter_map(|message| match message {
                Message::ToolResult(result) => match &result.content[0] {
                    ContentBlock::Image(image) => Some(image.data.as_str()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            payloads,
            vec![
                "ZmFrZQ==",
                "data:image/jpeg;base64,ZmFrZQ==",
                "data:image/png,ZmFrZQ==",
            ]
        );
    }

    #[test]
    fn collapses_consecutive_unsupported_images_into_one_placeholder() {
        let messages = vec![Message::User(crate::types::UserMessage {
            content: UserContent::Blocks(vec![
                ContentBlock::Image(ImageContent {
                    data: "AA==".into(),
                    mime_type: "image/png".into(),
                }),
                ContentBlock::Image(ImageContent {
                    data: "AA==".into(),
                    mime_type: "image/png".into(),
                }),
                ContentBlock::text("after"),
            ]),
            timestamp: 0,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })];
        let transformed = transform_messages(
            &messages,
            &text_model(),
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::User(user) = &transformed[0] else {
            panic!("user")
        };
        let UserContent::Blocks(blocks) = &user.content else {
            panic!("blocks")
        };
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0],
            ContentBlock::text(NON_VISION_USER_IMAGE_PLACEHOLDER)
        );
        assert_eq!(blocks[1], ContentBlock::text("after"));
    }

    fn video_block() -> ContentBlock {
        ContentBlock::Image(ImageContent {
            data: "AAAA".into(),
            mime_type: "video/mp4".into(),
        })
    }

    fn first_class_video_block() -> ContentBlock {
        ContentBlock::Video(crate::types::VideoContent {
            data: "AAAA".into(),
            mime_type: "video/mp4".into(),
        })
    }

    fn audio_block() -> ContentBlock {
        ContentBlock::Audio(crate::types::AudioContent {
            data: "CCCC".into(),
            mime_type: "audio/wav".into(),
        })
    }

    #[test]
    fn video_placeholder_precedes_the_image_placeholder() {
        let messages = vec![Message::User(crate::types::UserMessage {
            content: UserContent::Blocks(vec![video_block()]),
            timestamp: 0,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })];
        let transformed = transform_messages(
            &messages,
            &text_model(),
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::User(user) = &transformed[0] else {
            panic!("user")
        };
        let UserContent::Blocks(blocks) = &user.content else {
            panic!("blocks")
        };
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0],
            ContentBlock::text("(video omitted: model does not support video input)")
        );
    }

    #[test]
    fn keeps_only_supported_media_in_mixed_user_and_tool_content() {
        // senpi #8834: each modality is independent, including tool-result replay.
        let content = || {
            vec![
                audio_block(),
                first_class_video_block(),
                ContentBlock::Image(ImageContent {
                    data: "BBBB".into(),
                    mime_type: "image/png".into(),
                }),
            ]
        };
        let messages = vec![
            Message::User(crate::types::UserMessage {
                content: UserContent::Blocks(content()),
                timestamp: 1,
                client_message_id: None,
                client_turn_id: None,
                details: None,
                prompt_cache_breakpoint: None,
            }),
            Message::ToolResult(ToolResultMessage {
                nested_calls: None,
                tool_call_id: "a".into(),
                tool_name: "read".into(),
                content: content(),
                details: None,
                usage: None,
                added_tool_names: None,
                is_error: false,
                timestamp: 2,
            }),
        ];

        let audio_only = transform_messages(
            &messages,
            &model_with_input(vec![InputModality::Text, InputModality::Audio]),
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::User(user) = &audio_only[0] else {
            panic!("user")
        };
        let UserContent::Blocks(blocks) = &user.content else {
            panic!("blocks")
        };
        assert_eq!(
            blocks,
            &[
                audio_block(),
                ContentBlock::text("(video omitted: model does not support video input)"),
                ContentBlock::text("(image omitted: model does not support images)"),
            ]
        );

        let video_image = transform_messages(
            &messages,
            &model_with_input(vec![
                InputModality::Text,
                InputModality::Video,
                InputModality::Image,
            ]),
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::ToolResult(tool) = &video_image[1] else {
            panic!("tool result")
        };
        assert_eq!(
            tool.content,
            vec![
                ContentBlock::text("(tool audio omitted: model does not support audio input)"),
                first_class_video_block(),
                ContentBlock::Image(ImageContent {
                    data: "BBBB".into(),
                    mime_type: "image/png".into(),
                }),
            ]
        );
    }

    #[test]
    fn preserves_first_class_video_blocks_for_video_models() {
        let messages = vec![Message::User(crate::types::UserMessage {
            content: UserContent::Blocks(vec![first_class_video_block()]),
            timestamp: 1,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })];
        let transformed = transform_messages(
            &messages,
            &model_with_input(vec![
                InputModality::Text,
                InputModality::Image,
                InputModality::Video,
            ]),
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::User(user) = &transformed[0] else {
            panic!("user")
        };
        let UserContent::Blocks(blocks) = &user.content else {
            panic!("blocks")
        };
        assert_eq!(blocks, &[first_class_video_block()]);
    }

    #[test]
    fn keeps_images_for_vision_models() {
        let messages = vec![user_image_message()];
        let model = model_with_input(vec![InputModality::Text, InputModality::Image]);
        let transformed = transform_messages(
            &messages,
            &model,
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::User(user) = &transformed[0] else {
            panic!("user")
        };
        let UserContent::Blocks(blocks) = &user.content else {
            panic!("blocks")
        };
        assert_eq!(blocks.len(), 2);
    }

    #[test]
    fn cross_model_thinking_is_dropped_and_same_model_signed_thinking_is_kept() {
        let thinking = ContentBlock::Thinking(ThinkingContent {
            thinking: "reasoning".into(),
            thinking_signature: Some("sig".into()),
            ..ThinkingContent::default()
        });
        let mut model = text_model();
        model.provider = "anthropic".into();
        model.api = "anthropic-messages".into();
        model.id = String::new();

        let same = transform_messages(
            &[assistant_message(vec![thinking.clone()], StopReason::Stop)],
            &model,
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::Assistant(assistant) = &same[0] else {
            panic!("assistant")
        };
        assert_eq!(assistant.content[0], thinking);

        let mut other = model.clone();
        other.id = "other".into();
        let cross = transform_messages(
            &[assistant_message(vec![thinking], StopReason::Stop)],
            &other,
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::Assistant(assistant) = &cross[0] else {
            panic!("assistant")
        };
        assert!(assistant.content.is_empty());
    }

    #[test]
    fn cross_model_replay_keeps_answer_text_and_tool_calls_but_not_reasoning() {
        let thinking = ContentBlock::Thinking(ThinkingContent {
            thinking: "private reasoning".into(),
            thinking_signature: Some("sig".into()),
            ..ThinkingContent::default()
        });
        let mut target = text_model();
        target.provider = "anthropic".into();
        target.api = "anthropic-messages".into();
        target.id = "other".into();

        let replayed = transform_messages(
            &[assistant_message(
                vec![thinking, ContentBlock::text("visible answer")],
                StopReason::Stop,
            )],
            &target,
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::Assistant(assistant) = &replayed[0] else {
            panic!("assistant")
        };
        assert_eq!(
            assistant.content,
            vec![ContentBlock::text("visible answer")]
        );
    }

    #[test]
    fn pairs_tool_calls_with_the_earliest_unconsumed_result_and_synthesizes_missing_ones() {
        let call = ContentBlock::ToolCall(ToolCall {
            id: "c1".into(),
            name: "t".into(),
            arguments: serde_json::Map::new(),
            incomplete: None,
            error_message: None,
            thought_signature: None,
            namespace: None,
            open_ai_completions_google_thought_signature: None,
        });
        let messages = vec![
            assistant_message(vec![call.clone()], StopReason::ToolUse),
            Message::ToolResult(ToolResultMessage {
                nested_calls: None,
                tool_call_id: "c1".into(),
                tool_name: "t".into(),
                content: vec![ContentBlock::text("ok")],
                details: None,
                usage: None,
                added_tool_names: None,
                is_error: false,
                timestamp: 0,
            }),
        ];
        let transformed = transform_messages(
            &messages,
            &text_model(),
            None,
            &TransformMessagesOptions::default(),
        );
        assert_eq!(transformed.len(), 2);
        assert!(matches!(transformed[1], Message::ToolResult(_)));

        let orphan = transform_messages(
            &[assistant_message(vec![call], StopReason::ToolUse)],
            &text_model(),
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::ToolResult(result) = &orphan[1] else {
            panic!("tool result")
        };
        assert_eq!(result.content[0], ContentBlock::text("No result provided"));
        assert!(result.is_error);
    }

    #[test]
    fn drops_errored_assistant_turns_and_their_orphan_results() {
        let call = ContentBlock::ToolCall(ToolCall {
            id: "c1".into(),
            name: "t".into(),
            arguments: serde_json::Map::new(),
            incomplete: None,
            error_message: None,
            thought_signature: None,
            namespace: None,
            open_ai_completions_google_thought_signature: None,
        });
        let messages = vec![
            assistant_message(vec![call], StopReason::Error),
            Message::ToolResult(ToolResultMessage {
                nested_calls: None,
                tool_call_id: "c1".into(),
                tool_name: "t".into(),
                content: vec![ContentBlock::text("late")],
                details: None,
                usage: None,
                added_tool_names: None,
                is_error: false,
                timestamp: 0,
            }),
        ];
        let transformed = transform_messages(
            &messages,
            &text_model(),
            None,
            &TransformMessagesOptions::default(),
        );
        assert!(transformed.is_empty());
    }

    fn tool_call_assistant(api: &str, provider: &str, model: &str, call: &ContentBlock) -> Message {
        let Message::Assistant(mut message) =
            assistant_message(vec![call.clone()], StopReason::ToolUse)
        else {
            panic!("assistant")
        };
        let assistant = std::sync::Arc::make_mut(&mut message);
        assistant.api = api.to_owned();
        assistant.provider = ProviderId::from(provider);
        assistant.model = model.to_owned();
        Message::Assistant(message)
    }

    /// senpi#7893: the Chat Completions Google signature replays only to the same model and API.
    #[test]
    fn chat_completions_google_thought_signature_is_replayed_only_for_its_owning_model() {
        let call = ContentBlock::ToolCall(ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: serde_json::Map::new(),
            thought_signature: Some("legacy".into()),
            open_ai_completions_google_thought_signature: Some("Z29vZ2xl".into()),
            ..ToolCall::default()
        });
        let mut model = text_model();
        model.api = "openai-completions".into();
        model.provider = ProviderId::from("openrouter");
        model.id = "gemini-via-proxy".into();

        let replay = transform_messages(
            &[tool_call_assistant(
                "openai-completions",
                "openrouter",
                "gemini-via-proxy",
                &call,
            )],
            &model,
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::Assistant(assistant) = &replay[0] else {
            panic!("assistant")
        };
        let ContentBlock::ToolCall(replayed) = &assistant.content[0] else {
            panic!("tool call")
        };
        assert_eq!(
            replayed
                .open_ai_completions_google_thought_signature
                .as_deref(),
            Some("Z29vZ2xl")
        );
        assert_eq!(replayed.thought_signature.as_deref(), Some("legacy"));

        let mut other_model = model.clone();
        other_model.id = "other-model".into();
        let cross_model = transform_messages(
            &[tool_call_assistant(
                "openai-completions",
                "openrouter",
                "gemini-via-proxy",
                &call,
            )],
            &other_model,
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::Assistant(assistant) = &cross_model[0] else {
            panic!("assistant")
        };
        let ContentBlock::ToolCall(replayed) = &assistant.content[0] else {
            panic!("tool call")
        };
        assert_eq!(replayed.open_ai_completions_google_thought_signature, None);
        assert_eq!(replayed.thought_signature, None);

        let mut anthropic_api = model.clone();
        anthropic_api.api = "anthropic-messages".into();
        let other_api = transform_messages(
            &[tool_call_assistant(
                "openai-completions",
                "openrouter",
                "gemini-via-proxy",
                &call,
            )],
            &anthropic_api,
            None,
            &TransformMessagesOptions::default(),
        );
        let Message::Assistant(assistant) = &other_api[0] else {
            panic!("assistant")
        };
        let ContentBlock::ToolCall(replayed) = &assistant.content[0] else {
            panic!("tool call")
        };
        assert_eq!(replayed.open_ai_completions_google_thought_signature, None);
        assert_eq!(replayed.thought_signature.as_deref(), Some("legacy"));

        // A tool-call block always preserves provider state (preserve_provider_state =
        // preserve_thinking || has_tool_calls), so preserve_thinking=false still replays; the
        // preserve_provider_state=false boundary is covered by the predicate test below.
        let preserved_without_thinking = transform_messages(
            &[tool_call_assistant(
                "openai-completions",
                "openrouter",
                "gemini-via-proxy",
                &call,
            )],
            &model,
            None,
            &TransformMessagesOptions {
                preserve_thinking: Some(false),
                ..TransformMessagesOptions::default()
            },
        );
        let Message::Assistant(assistant) = &preserved_without_thinking[0] else {
            panic!("assistant")
        };
        let ContentBlock::ToolCall(replayed) = &assistant.content[0] else {
            panic!("tool call")
        };
        assert_eq!(
            replayed
                .open_ai_completions_google_thought_signature
                .as_deref(),
            Some("Z29vZ2xl")
        );
    }

    #[test]
    fn google_tool_signature_replay_requires_same_model_preserved_state_and_openai_completions() {
        assert!(replays_google_tool_signature(
            true,
            true,
            "openai-completions"
        ));
        assert!(!replays_google_tool_signature(
            true,
            false,
            "openai-completions"
        ));
        assert!(!replays_google_tool_signature(
            false,
            true,
            "openai-completions"
        ));
        assert!(!replays_google_tool_signature(
            true,
            true,
            "anthropic-messages"
        ));
    }

    fn describing_conversation() -> Vec<Message> {
        let image = ContentBlock::Image(ImageContent {
            data: "AAAA".into(),
            mime_type: "image/png".into(),
        });
        vec![
            Message::User(crate::types::UserMessage {
                content: UserContent::Blocks(vec![
                    ContentBlock::text("what is this"),
                    image.clone(),
                ]),
                timestamp: 1,
                client_message_id: None,
                client_turn_id: None,
                details: None,
                prompt_cache_breakpoint: None,
            }),
            Message::ToolResult(ToolResultMessage {
                nested_calls: None,
                tool_call_id: "call_1".into(),
                tool_name: "read".into(),
                content: vec![
                    ContentBlock::text("Read image file [image/png]"),
                    image.clone(),
                    image,
                ],
                details: None,
                usage: None,
                added_tool_names: None,
                is_error: false,
                timestamp: 2,
            }),
        ]
    }

    fn message_texts(message: &Message) -> Vec<String> {
        let blocks = match message {
            Message::User(user) => match &user.content {
                UserContent::Blocks(blocks) => blocks.as_slice(),
                UserContent::Text(_) => panic!("Expected structured content."),
            },
            Message::ToolResult(result) => result.content.as_slice(),
            _ => panic!("Expected structured content."),
        };
        blocks
            .iter()
            .map(|block| match block {
                ContentBlock::Text(text) => text.text.clone(),
                other => format!("<{}>", other.type_name()),
            })
            .collect()
    }

    #[test]
    fn names_the_tool_where_a_user_image_and_a_run_of_tool_result_images_were() {
        let describing_tool = "describe_image";
        let downgraded = downgrade_unsupported_images(
            &describing_conversation(),
            &model_with_input(vec![InputModality::Text]),
            &ImageDowngradeOptions {
                image_description_tool: Some(describing_tool.into()),
            },
        );
        let user_texts = message_texts(&downgraded[0]);
        assert_eq!(user_texts.len(), 2);
        assert_eq!(user_texts[0], "what is this");
        assert!(user_texts[1].contains(describing_tool));

        let tool_texts = message_texts(&downgraded[1]);
        assert_eq!(tool_texts.len(), 2);
        assert_eq!(tool_texts[0], "Read image file [image/png]");
        assert!(tool_texts[1].contains(describing_tool));
    }

    #[test]
    fn leaves_the_images_of_a_model_with_image_input_in_place() {
        let downgraded = downgrade_unsupported_images(
            &describing_conversation(),
            &model_with_input(vec![InputModality::Text, InputModality::Image]),
            &ImageDowngradeOptions {
                image_description_tool: Some("describe_image".into()),
            },
        );
        let texts: Vec<Vec<String>> = downgraded.iter().map(message_texts).collect();
        assert_eq!(
            texts,
            vec![
                vec!["what is this".to_owned(), "<image>".to_owned()],
                vec![
                    "Read image file [image/png]".to_owned(),
                    "<image>".to_owned(),
                    "<image>".to_owned(),
                ],
            ]
        );
    }
}
