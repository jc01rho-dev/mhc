//! Port of senpi `anthropic-subscription/cold-seed-frames.ts` (senpi#1977).
use crate::history_transcript::{SeedTranscript, SeedTranscriptEntry, build_seed_transcript};
use crate::prompt_cache_ttl::PromptCacheTtl;
use maho_ai::types::{Message, Model};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub struct ColdSeedFrames {
    pub sdk_session_id: String,
    pub entries: Vec<SeedTranscriptEntry>,
    /// Seeded assistant uuids keyed like a resident entry's `assistant_uuid_by_index`: by sent user/tool-result count.
    pub assistant_uuid_by_sent_count: BTreeMap<usize, String>,
    pub prompt: Vec<Value>,
    /// The seeded and prompt text the cold-seed budget counts, the same text-only measure as a flat replay.
    pub estimate_blocks: Vec<Value>,
    pub payload_bytes: usize,
}

pub struct ColdSeedFramesOptions<'a> {
    pub sdk_session_id: String,
    pub cwd: &'a Path,
    pub model: &'a Model,
    pub custom_tool_name_to_sdk: &'a BTreeMap<String, String>,
    pub tool_watch_note: Option<&'a str>,
    pub cache_ttl: Option<PromptCacheTtl>,
}

/// Frames apply when there is history to seed and the turn ends on a new user message or on tool results (a continued
/// turn). Anything else keeps the flat replay.
pub fn frames_apply(messages: &[Message]) -> bool {
    let Some(final_message) = messages.last() else {
        return false;
    };
    let is_user = matches!(final_message, Message::User(_));
    let is_tool_result = matches!(final_message, Message::ToolResult(_));
    if !is_user && !is_tool_result {
        return false;
    }
    let history_len = if is_user {
        messages.len() - 1
    } else {
        messages.len()
    };
    messages[..history_len].iter().any(|message| {
        matches!(
            message,
            Message::User(_) | Message::Assistant(_) | Message::ToolResult(_)
        )
    })
}

/// Where the Claude Code child keeps its transcripts: its `CLAUDE_CONFIG_DIR`, else `~/.claude` of its home.
/// Undefined when the child environment names neither, so a seed is never written to a guessed root.
pub fn seed_config_dir(environment: &BTreeMap<String, String>) -> Option<PathBuf> {
    if let Some(config_dir) = environment
        .get("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(config_dir));
    }
    let home = environment
        .get("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            if cfg!(windows) {
                environment
                    .get("USERPROFILE")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            } else {
                None
            }
        })?;
    Some(home.join(".claude"))
}

fn seeded_text(entries: &[SeedTranscriptEntry]) -> Vec<Value> {
    fn visit(value: &Value, blocks: &mut Vec<Value>) {
        match value {
            Value::String(text) if !text.is_empty() => {
                blocks.push(json!({"type": "text", "text": text}));
            }
            Value::Array(items) => {
                for item in items {
                    visit(item, blocks);
                }
            }
            Value::Object(block) => match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                }
                Some("thinking") => {
                    if let Some(text) = block.get("thinking").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                }
                Some("redacted_thinking") => {
                    if let Some(text) = block.get("data").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                }
                Some("tool_use") => {
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let input = block
                        .get("input")
                        .map(Value::to_string)
                        .unwrap_or_else(|| "undefined".to_owned());
                    blocks.push(json!({"type": "text", "text": format!("{name}{input}")}));
                }
                Some("tool_result") => {
                    if let Some(content) = block.get("content") {
                        visit(content, blocks);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    let mut blocks = Vec::new();
    for entry in entries {
        let content = match &entry.message {
            crate::history_transcript::SeedMessage::User { content } => content.clone(),
            crate::history_transcript::SeedMessage::Assistant(message) => {
                Value::Array(message.content.clone())
            }
        };
        visit(&content, &mut blocks);
    }
    blocks
}

/// Builds a native-frame cold seed (senpi#1977). The history, with the frame image policy applied, becomes a seeded
/// transcript; the querying frame is the final user message, or `CONTINUE_TURN_INSTRUCTION` when the history ends on
/// tool results (Claude Code inserts its own one-line assistant before it). The tool-watch note rides on that frame.
pub fn build_cold_seed_frames(
    messages: &[Message],
    options: &ColdSeedFramesOptions<'_>,
) -> ColdSeedFrames {
    let final_user = matches!(messages.last(), Some(Message::User(_)));
    let history_length = if final_user {
        messages.len() - 1
    } else {
        messages.len()
    };
    let history_messages: Vec<Value> = messages[..history_length]
        .iter()
        .map(|message| serde_json::to_value(message).expect("message serialization"))
        .collect();
    let rewritten = crate::cold_seed_images::frame_history_images(
        &history_messages,
        options.custom_tool_name_to_sdk,
    );
    // Upstream hands `buildSeedTranscript` every message, the history's images rewritten; it alone leaves the final
    // user out, so a history that itself ends on a user message (consecutive user turns) keeps that turn.
    let mut seed_history: Vec<Message> = messages.to_vec();
    for (index, content) in &rewritten {
        // `content` is the replacement block array for that history index; swap it into the
        // serialized message, keeping the message's own fields (timestamps, tool ids).
        let serialized =
            serde_json::to_value(&seed_history[*index]).expect("message serialization");
        if let Some(mut merged) = serialized.as_object().cloned() {
            merged.insert("content".into(), content.clone());
            if let Ok(message) = serde_json::from_value::<Message>(Value::Object(merged)) {
                seed_history[*index] = message;
            }
        }
    }
    let seed: SeedTranscript = build_seed_transcript(
        &seed_history,
        &crate::history_transcript::SeedTranscriptOptions {
            session_id: &options.sdk_session_id,
            cwd: &options.cwd.to_string_lossy(),
            model: options.model,
            custom_tool_name_to_sdk: Some(options.custom_tool_name_to_sdk),
            cache_ttl: options.cache_ttl,
        },
    );
    let mut assistant_uuid_by_sent_count: BTreeMap<usize, String> = BTreeMap::new();
    for (count, uuid) in &seed.assistant_uuid_by_index {
        let sent = messages[..(*count).min(messages.len())]
            .iter()
            .filter(|message| {
                crate::session_sync::is_transmitted_message(
                    &serde_json::to_value(message).expect("message serialization"),
                )
            })
            .count();
        assistant_uuid_by_sent_count.insert(sent, uuid.clone());
    }
    let mut prompt: Vec<Value> = Vec::new();
    if !final_user {
        prompt.push(json!({
            "type": "text",
            "text": crate::prompt_bridge::CONTINUE_TURN_INSTRUCTION,
        }));
    } else if let Some(Message::User(user)) = messages.last() {
        let content = serde_json::to_value(&user.content).unwrap_or(Value::Null);
        if !append_sdk_content_blocks(&mut prompt, &content) {
            prompt.push(json!({"type": "text", "text": "(see attached image)"}));
        }
    }
    if let Some(note) = options
        .tool_watch_note
        .map(str::trim)
        .filter(|note| !note.is_empty())
    {
        prompt.push(json!({
            "type": "text",
            "text": format!("<recovered_tool_results>\n{note}\n</recovered_tool_results>"),
        }));
    }
    let mut estimate_blocks = seeded_text(&seed.entries);
    estimate_blocks.extend(prompt.iter().cloned());
    let payload_bytes = crate::prompt_directive_dedupe::serialized_payload_bytes(&estimate_blocks);
    ColdSeedFrames {
        sdk_session_id: options.sdk_session_id.clone(),
        entries: seed.entries,
        assistant_uuid_by_sent_count,
        prompt,
        estimate_blocks,
        payload_bytes,
    }
}

fn append_sdk_content_blocks(blocks: &mut Vec<Value>, content: &Value) -> bool {
    crate::content_blocks::append_sdk_content_blocks(blocks, content)
}

/// The API refused the seeded turns (their tool or thinking structure), or Claude Code could not find the seed.
pub fn is_frames_seed_rejection(error_text: &str) -> bool {
    if contains_ignore_case(error_text, "no conversation found") {
        return true;
    }
    let has_request_error = contains_ignore_case(error_text, "invalid_request")
        || contains_word_number(error_text, "400");
    has_request_error
        && ["tool_use", "tool_result", "thinking", "signature"]
            .iter()
            .any(|needle| contains_ignore_case(error_text, needle))
}

fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack.len() >= needle.len()
        && haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

fn contains_word_number(haystack: &str, needle: &str) -> bool {
    haystack
        .split(|character: char| !character.is_ascii_alphanumeric())
        .any(|word| word == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history_transcript::SeedMessage;

    fn user(at: i64, text: &str) -> Message {
        Message::User(maho_ai::types::UserMessage {
            content: maho_ai::types::UserContent::Text(text.into()),
            timestamp: at,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })
    }

    #[test]
    fn a_history_ending_on_a_user_turn_keeps_it_and_prompts_with_the_final_user() {
        let mut model = maho_ai::models_generated::MODELS["anthropic"]
            .values()
            .next()
            .expect("model")
            .clone();
        model.api = "anthropic-messages".into();
        model.provider = "anthropic".into();
        let mut answer = maho_ai::providers::faux::faux_assistant_message(
            "first answer",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                timestamp: Some(2_000),
                ..Default::default()
            },
        );
        answer.api = "anthropic-messages".into();
        answer.provider = "anthropic".into();
        answer.model = "claude-test".into();
        // Consecutive user turns: `second` is history, `prompt` is the querying frame.
        let messages = vec![
            user(1_000, "first"),
            Message::Assistant(std::sync::Arc::new(answer)),
            user(3_000, "second"),
            user(4_000, "prompt"),
        ];
        let custom = BTreeMap::new();
        let frames = build_cold_seed_frames(
            &messages,
            &ColdSeedFramesOptions {
                sdk_session_id: "sdk-frames".into(),
                cwd: Path::new("/work/project"),
                model: &model,
                custom_tool_name_to_sdk: &custom,
                tool_watch_note: None,
                cache_ttl: None,
            },
        );
        let seeded_users: Vec<String> = frames
            .entries
            .iter()
            .filter_map(|entry| match &entry.message {
                SeedMessage::User { content } => Some(content.to_string()),
                SeedMessage::Assistant(_) => None,
            })
            .collect();
        assert_eq!(seeded_users.len(), 2, "{seeded_users:?}");
        assert!(seeded_users[0].contains("first"), "{seeded_users:?}");
        assert!(
            seeded_users[1].contains("second"),
            "the history's own last user turn is seeded: {seeded_users:?}"
        );
        assert!(
            !seeded_users
                .iter()
                .any(|content| content.contains("prompt")),
            "the final user is the prompt, not seeded"
        );
        assert_eq!(
            frames.prompt,
            vec![json!({"type": "text", "text": "prompt"})]
        );
    }
}
