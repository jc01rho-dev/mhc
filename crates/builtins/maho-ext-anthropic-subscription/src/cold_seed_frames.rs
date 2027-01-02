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
    if !matches!(final_message, Message::User(_) | Message::ToolResult(_)) {
        return false;
    }
    let history_length = crate::new_turn::history_length(messages.iter().map(Message::role));
    messages[..history_length].iter().any(|message| {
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
/// transcript; the querying frame is the new turn, or `CONTINUE_TURN_INSTRUCTION` when the history ends on
/// tool results (Claude Code inserts its own one-line assistant before it). The tool-watch note rides on that frame.
pub fn build_cold_seed_frames(
    messages: &[Message],
    options: &ColdSeedFramesOptions<'_>,
) -> ColdSeedFrames {
    let (history, new_turn) = messages.split_at(crate::new_turn::history_length(
        messages.iter().map(Message::role),
    ));
    let history_messages: Vec<Value> = history
        .iter()
        .map(|message| serde_json::to_value(message).expect("message serialization"))
        .collect();
    let rewritten = crate::cold_seed_images::frame_history_images(
        &history_messages,
        options.custom_tool_name_to_sdk,
    );
    // Upstream hands `buildSeedTranscript` every message, the history's images rewritten; it alone leaves the new
    // turn out.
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
    if new_turn.is_empty() {
        prompt.push(json!({
            "type": "text",
            "text": crate::prompt_bridge::CONTINUE_TURN_INSTRUCTION,
        }));
    }
    for message in new_turn {
        let Message::User(user) = message else {
            continue;
        };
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

/// The API refused a turn's request before any output: a frames seed it refused (`frames`, senpi#1977), or the
/// request's cache breakpoints (`cache_breakpoint`, senpi#8628).
#[derive(Clone, Debug)]
pub struct SeedRejection {
    pub kind: SeedRejectionKind,
    pub error: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedRejectionKind {
    Frames,
    CacheBreakpoint,
}

impl SeedRejectionKind {
    /// The continuity close reason, and the diagnostic suffix behind `claude_sdk_oauth_`.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Frames => "frames_seed_rejected",
            Self::CacheBreakpoint => "cache_breakpoint_rejected",
        }
    }
}

/// The API refused the request's cache breakpoints: more than its four (`maximum of N blocks with
/// cache_control`), or a 1-hour one after a 5-minute one (`cache_control block must not come after`). Claude
/// Code fills the limit itself and sends a `cache_control` it finds in a transcript as is (senpi#8628), so a
/// marker senpi left in a stored transcript, or one Claude Code placed differently than senpi expected, ends here.
pub fn is_cache_breakpoint_rejection(error_text: &str) -> bool {
    (contains_ignore_case(error_text, "maximum of ")
        && contains_ignore_case(error_text, " blocks with cache_control"))
        || contains_ignore_case(error_text, "cache_control block must not come after")
}

/// senpi `seedRejection`: a refused cache breakpoint on any attempt, else a refused frames seed when one was sent.
pub fn seed_rejection(error_text: &str, frames_dispatched: bool) -> Option<SeedRejection> {
    if is_cache_breakpoint_rejection(error_text) {
        return Some(SeedRejection {
            kind: SeedRejectionKind::CacheBreakpoint,
            error: error_text.to_owned(),
        });
    }
    if frames_dispatched && is_frames_seed_rejection(error_text) {
        return Some(SeedRejection {
            kind: SeedRejectionKind::Frames,
            error: error_text.to_owned(),
        });
    }
    None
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
    fn every_user_message_after_the_last_answer_is_prompted_and_none_is_seeded() {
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
        let messages = vec![
            user(1_000, "first"),
            Message::Assistant(std::sync::Arc::new(answer)),
            user(3_000, "request"),
            user(4_000, "reminder"),
        ];
        assert!(frames_apply(&messages));
        assert!(
            !frames_apply(&messages[2..]),
            "a first turn has no history to seed"
        );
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
        assert_eq!(seeded_users.len(), 1, "{seeded_users:?}");
        assert!(seeded_users[0].contains("first"), "{seeded_users:?}");
        assert_eq!(
            frames.prompt,
            vec![
                json!({"type": "text", "text": "request"}),
                json!({"type": "text", "text": "reminder"}),
            ]
        );
    }

    /// senpi#8628: both cache-breakpoint refusals the API can answer (a fifth marker, or a 1-hour marker
    /// after a 5-minute one) are recognised, and an ordinary request error is not.
    #[test]
    fn recognises_the_cache_breakpoint_refusal_wordings() {
        assert!(is_cache_breakpoint_rejection(
            "API Error: 400 invalid_request_error: A maximum of 4 blocks with cache_control may be provided. Found 5"
        ));
        assert!(is_cache_breakpoint_rejection(
            "API Error: 400 invalid_request_error: cache_control block must not come after a 5-minute block"
        ));
        assert!(!is_cache_breakpoint_rejection(
            "API Error: 400 invalid_request_error: unexpected tool_use_id"
        ));
    }
}
