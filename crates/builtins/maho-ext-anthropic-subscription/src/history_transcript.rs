//! Port of senpi `anthropic-subscription/history-transcript.ts` (senpi#1977).
//!
//! The lazy loader (`history-transcript.lazy.ts`) is a JS module-loading concern and has no Rust counterpart: the
//! Anthropic Messages conversion is statically linked here, so callers use this module directly on their async path.
use crate::prompt_cache_ttl::PromptCacheTtl;
use maho_ai::api::anthropic_messages::{
    AnthropicMessageParamsOptions, to_anthropic_message_params,
};
use maho_ai::types::{AssistantMessage, Message, Model};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// An assistant message as Claude Code writes it in a session transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct SeedAssistantMessage {
    pub id: String,
    pub model: String,
    pub content: Vec<Value>,
    pub stop_reason: &'static str,
}

impl SeedAssistantMessage {
    fn to_value(&self) -> Value {
        json!({
            "id": self.id,
            "type": "message",
            "role": "assistant",
            "model": self.model,
            "content": self.content,
            "stop_reason": self.stop_reason,
            "stop_sequence": Value::Null,
            "usage": { "input_tokens": 0, "output_tokens": 0 },
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SeedMessage {
    User { content: Value },
    Assistant(SeedAssistantMessage),
}

impl SeedMessage {
    fn to_value(&self) -> Value {
        match self {
            SeedMessage::User { content } => json!({ "role": "user", "content": content }),
            SeedMessage::Assistant(message) => message.to_value(),
        }
    }
}

/// One chain entry of a Claude Code session transcript (`projects/<project>/<session>.jsonl`).
#[derive(Clone, Debug, PartialEq)]
pub struct SeedTranscriptEntry {
    pub parent_uuid: Option<String>,
    pub entry_type: &'static str,
    pub message: SeedMessage,
    pub uuid: String,
    pub timestamp: String,
    pub cwd: String,
    pub session_id: String,
    pub version: String,
    pub source_tool_assistant_uuid: Option<String>,
}

impl SeedTranscriptEntry {
    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "parentUuid".into(),
            self.parent_uuid
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        map.insert("isSidechain".into(), json!(false));
        map.insert("type".into(), json!(self.entry_type));
        map.insert("message".into(), self.message.to_value());
        map.insert("uuid".into(), json!(self.uuid));
        map.insert("timestamp".into(), json!(self.timestamp));
        map.insert("userType".into(), json!("external"));
        map.insert("entrypoint".into(), json!("sdk-ts"));
        map.insert("cwd".into(), json!(self.cwd));
        map.insert("sessionId".into(), json!(self.session_id));
        map.insert("version".into(), json!(self.version));
        if let Some(uuid) = &self.source_tool_assistant_uuid {
            map.insert("sourceToolAssistantUUID".into(), json!(uuid));
        }
        Value::Object(map)
    }
}

pub struct SeedTranscriptOptions<'a> {
    pub session_id: &'a str,
    pub cwd: &'a str,
    /// The model the seeded session runs on; assistant messages from it keep their signed thinking.
    pub model: &'a Model,
    pub custom_tool_name_to_sdk: Option<&'a BTreeMap<String, String>>,
    /// Lifetime of the one senpi breakpoint at the tail of the history (see `with_tail_breakpoint`); without it none
    /// is written.
    pub cache_ttl: Option<PromptCacheTtl>,
}

pub struct SeedTranscript {
    pub entries: Vec<SeedTranscriptEntry>,
    /// Seeded assistant uuids keyed by the count of context messages up to and including that assistant.
    pub assistant_uuid_by_index: BTreeMap<usize, String>,
    /// UTF-8 bytes of the seeded messages, serialized.
    pub payload_bytes: usize,
}

/// Claude Code shortens a project directory name past this length and appends a hash of the full path.
const MAX_PROJECT_DIR_NAME_LENGTH: usize = 200;

fn deterministic_uuid(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(parts.join("\0").as_bytes());
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let variant = format!(
        "{:x}",
        (u8::from_str_radix(&hex[16..17], 16).unwrap_or(0) & 0x3) | 0x8
    );
    format!(
        "{}-{}-4{}-{}{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        variant,
        &hex[17..20],
        &hex[20..32]
    )
}

fn is_replayable(message: &Message) -> bool {
    matches!(
        message,
        Message::User(_) | Message::Assistant(_) | Message::ToolResult(_)
    )
}

fn message_timestamp(message: &Message) -> i64 {
    match message {
        Message::User(user) => user.timestamp,
        Message::Assistant(assistant) => assistant.timestamp,
        Message::ToolResult(result) => result.timestamp,
        _ => 0,
    }
}

fn with_sdk_tool_names(
    content: &Value,
    custom_tool_name_to_sdk: Option<&BTreeMap<String, String>>,
) -> Value {
    let Some(blocks) = content.as_array() else {
        return content.clone();
    };
    let no_custom_names = BTreeMap::new();
    let custom_tool_name_to_sdk = custom_tool_name_to_sdk.unwrap_or(&no_custom_names);
    Value::Array(
        blocks
            .iter()
            .map(|block| {
                if block["type"] == "tool_use"
                    && let Some(name) = block["name"].as_str()
                {
                    let mut block = block.clone();
                    block["name"] = json!(crate::tools::map_pi_tool_name(
                        name,
                        custom_tool_name_to_sdk
                    ));
                    block
                } else {
                    block.clone()
                }
            })
            .collect(),
    )
}

/// Claude Code places its own breakpoints on every request and fills the API's limit of four itself: two on
/// the system prompt, one on the last message and, under a per-account server flag, one on the last message
/// before it that can hold a marker. A `cache_control` already in the transcript goes out as it is, uncounted
/// (senpi#8628). So the seed's breakpoint goes only where that second marker lands: the closing text of a
/// final assistant turn, which the prompt directly follows. A history ending on a user turn gets none: Claude
/// Code puts its own assistant line between that turn and the prompt, and marks that line.
fn with_tail_breakpoint(role: &str, content: Value, ttl: PromptCacheTtl) -> Value {
    if role != "assistant" {
        return content;
    }
    let blocks: Vec<Value> = match &content {
        Value::String(text) => vec![json!({ "type": "text", "text": text })],
        Value::Array(blocks) => blocks.clone(),
        _ => return content,
    };
    let Some(last) = blocks.last() else {
        return content;
    };
    if last["type"] != "text"
        || last["text"]
            .as_str()
            .is_none_or(|text| text.trim().is_empty())
    {
        return content;
    }
    let mut marked = blocks;
    marked.last_mut().expect("last block")["cache_control"] =
        json!({ "type": "ephemeral", "ttl": ttl.as_str() });
    Value::Array(marked)
}

fn has_block(content: &Value, block_type: &str) -> bool {
    content
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == block_type))
}

fn iso_timestamp(timestamp_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(timestamp_ms)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

/// Build the history of `messages` as a Claude Code session transcript, so a query resumed from it sends the history
/// as native turns: tool calls as `tool_use`, results as `tool_result` with their images, and thinking per the
/// Anthropic replay rules (`to_anthropic_message_params`). The new turn is not seeded; it is the prompt of the
/// resumed query. Pure and deterministic: the same history and options give byte-identical entries.
///
/// The upstream counts ride on a symbol key through `transformMessages` (`history.join("\0")` never sees them); here
/// the source count is kept beside the history in a parallel map, keyed by the assistant's history position (senpi
/// a6449b0def).
pub fn build_seed_transcript(
    messages: &[Message],
    options: &SeedTranscriptOptions<'_>,
) -> SeedTranscript {
    let history_length = crate::new_turn::history_length(messages.iter().map(Message::role));
    let mut history: Vec<Message> = Vec::new();
    let mut source_count_by_history_index: BTreeMap<usize, usize> = BTreeMap::new();
    for (index, message) in messages.iter().take(history_length).enumerate() {
        if !is_replayable(message) {
            continue;
        }
        if matches!(message, Message::Assistant(_)) {
            source_count_by_history_index.insert(history.len(), index + 1);
        }
        history.push(message.clone());
    }

    let converted = to_anthropic_message_params(
        &history,
        options.model,
        &AnthropicMessageParamsOptions {
            preserve_thinking: Some(true),
            unsigned_thinking_replay: None,
        },
    );
    // senpi reads `claudeCodeVersion` from the Claude Agent SDK's package manifest and writes `unknown` when a
    // compiled build cannot resolve it. The native port ships no SDK package, so it always takes that branch.
    let version = "unknown".to_owned();
    let mut entries: Vec<SeedTranscriptEntry> = Vec::new();
    let mut assistant_uuid_by_index: BTreeMap<usize, String> = BTreeMap::new();
    let mut timestamp_ms = history.first().map(message_timestamp).unwrap_or(0);
    let mut parent_uuid: Option<String> = None;
    let mut last_assistant_uuid: Option<String> = None;

    for (param_index, param) in converted.messages.iter().enumerate() {
        let role = param["role"].as_str().unwrap_or_default();
        if role != "user" && role != "assistant" {
            continue;
        }
        let is_last = param_index + 1 == converted.messages.len();
        let named = with_sdk_tool_names(&param["content"], options.custom_tool_name_to_sdk);
        let content = if is_last && let Some(cache_ttl) = options.cache_ttl {
            with_tail_breakpoint(role, named, cache_ttl)
        } else {
            named
        };
        let source: Option<AssistantMessage> =
            converted.assistant_sources.get(&param_index).cloned();
        if let Some(source) = &source {
            timestamp_ms = source.timestamp;
        }
        let uuid = deterministic_uuid(&[
            options.session_id,
            parent_uuid.as_deref().unwrap_or_default(),
            &content.to_string(),
        ]);
        let message = if role == "assistant" {
            let blocks = match &content {
                Value::String(text) => vec![json!({ "type": "text", "text": text })],
                Value::Array(blocks) => blocks.clone(),
                other => vec![other.clone()],
            };
            SeedMessage::Assistant(SeedAssistantMessage {
                id: format!(
                    "msg_seed_{}",
                    uuid.replace('-', "").get(..24).unwrap_or_default()
                ),
                model: source
                    .as_ref()
                    .map(|source| source.model.clone())
                    .unwrap_or_else(|| options.model.id.clone()),
                stop_reason: if has_block(&content, "tool_use") {
                    "tool_use"
                } else {
                    "end_turn"
                },
                content: blocks,
            })
        } else {
            SeedMessage::User {
                content: content.clone(),
            }
        };
        let source_tool_assistant_uuid = if role == "user" && has_block(&content, "tool_result") {
            last_assistant_uuid.clone()
        } else {
            None
        };
        entries.push(SeedTranscriptEntry {
            parent_uuid: parent_uuid.clone(),
            entry_type: if role == "assistant" {
                "assistant"
            } else {
                "user"
            },
            message,
            uuid: uuid.clone(),
            timestamp: iso_timestamp(timestamp_ms),
            cwd: options.cwd.to_owned(),
            session_id: options.session_id.to_owned(),
            version: version.clone(),
            source_tool_assistant_uuid,
        });
        if role == "assistant" {
            last_assistant_uuid = Some(uuid.clone());
            // Upstream carries the source count on the message itself (`SOURCE_COUNT`);
            // the fork's typed `Message` cannot, so `assistant_source_indices` maps the
            // param back to its history position and `source_count_by_history_index`
            // maps that position to the count of messages up to and including it.
            if let Some(count) = converted
                .assistant_source_indices
                .get(&param_index)
                .and_then(|source| *source)
                .and_then(|history_index| source_count_by_history_index.get(&history_index))
            {
                assistant_uuid_by_index.insert(*count, uuid.clone());
            }
        }
        parent_uuid = Some(uuid);
    }

    let payload_bytes = entries
        .iter()
        .map(|entry| entry.message.to_value().to_string())
        .map(|serialized| serialized.len())
        .sum();
    SeedTranscript {
        entries,
        assistant_uuid_by_index,
        payload_bytes,
    }
}

fn base36(mut value: u32) -> String {
    if value == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::new();
    while value > 0 {
        let digit = (value % 36) as u8;
        digits.push(if digit < 10 {
            b'0' + digit
        } else {
            b'a' + digit - 10
        } as char);
        value /= 36;
    }
    digits.into_iter().rev().collect()
}

fn java_string_hash(value: &str) -> i32 {
    let mut hash: i32 = 0;
    for unit in value.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(unit as i32);
    }
    hash
}

/// The directory name Claude Code keeps a working directory's sessions under: the real path with every
/// non-alphanumeric character replaced by `-`, and past 200 characters the first 200 plus a base-36 hash of the path.
/// It must match the CLI's rule exactly; the seed-transcript test reads the result back through the SDK.
pub fn claude_project_dir_name(cwd: &Path) -> String {
    let mut path = cwd.to_path_buf();
    if let Ok(absolute) = std::fs::canonicalize(cwd) {
        path = absolute;
    } else if !cwd.is_absolute() {
        path = std::env::current_dir().unwrap_or_default().join(cwd);
    }
    let path_string = path.to_string_lossy();
    // The CLI replaces and counts UTF-16 code units (`/[^a-zA-Z0-9]/g` without the `u` flag), so a character
    // outside the BMP becomes two dashes; the result is ASCII, one byte per code unit.
    let sanitized: String = path_string
        .encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '-',
        })
        .collect();
    if sanitized.len() <= MAX_PROJECT_DIR_NAME_LENGTH {
        return sanitized;
    }
    let first_two_hundred = &sanitized[..MAX_PROJECT_DIR_NAME_LENGTH];
    format!(
        "{first_two_hundred}-{}",
        base36(java_string_hash(&path_string).unsigned_abs())
    )
}

/// Claude Code's config root: the lane's `CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn claude_config_root(config_dir: Option<&Path>) -> PathBuf {
    match config_dir {
        Some(config_dir) => config_dir.to_path_buf(),
        None => home_dir()
            .map(|home| home.join(".claude"))
            .unwrap_or_default(),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::home_dir()
}

pub fn claude_transcript_path(config_dir: Option<&Path>, cwd: &Path, session_id: &str) -> PathBuf {
    claude_config_root(config_dir)
        .join("projects")
        .join(claude_project_dir_name(cwd))
        .join(format!("{session_id}.jsonl"))
}

/// Write a seed transcript where `resume` and `getSessionMessages` look for it. The file appears whole (temporary
/// file, then rename) and is readable by its owner only. Returns the transcript path.
pub fn write_seed_transcript(
    config_dir: Option<&Path>,
    cwd: &Path,
    entries: &[SeedTranscriptEntry],
) -> anyhow::Result<PathBuf> {
    let session_id = entries
        .first()
        .map(|entry| entry.session_id.clone())
        .ok_or_else(|| anyhow::anyhow!("A seed transcript needs at least one entry."))?;
    let path = claude_transcript_path(config_dir, cwd, &session_id);
    let parent = path.parent().expect("transcript parent");
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    let temporary = path.with_extension(format!(
        "jsonl.{}.{}.tmp",
        std::process::id(),
        random_suffix()
    ));
    let mut serialized = String::new();
    for entry in entries {
        serialized.push_str(&entry.to_value().to_string());
        serialized.push('\n');
    }
    #[allow(clippy::redundant_closure_call)]
    let write = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(serialized.as_bytes())
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&temporary, serialized.as_bytes())
        }
    })();
    if let Err(error) = write {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }
    std::fs::rename(&temporary, &path)?;
    Ok(path)
}

fn random_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("{nanos:x}")
}
#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::types::Model;

    fn model() -> Model {
        let mut model = maho_ai::models_generated::MODELS["anthropic"]
            .values()
            .next()
            .expect("model")
            .clone();
        model.api = "anthropic-messages".into();
        model.provider = "anthropic".into();
        model
    }

    fn assistant(at: i64, text: &str) -> Message {
        // `AssistantMessage` has no `Default`; the faux builder fills the rest as a plain stopped answer.
        let mut message = maho_ai::providers::faux::faux_assistant_message(
            text,
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                response_id: Some(format!("msg_{at}")),
                timestamp: Some(at),
                ..Default::default()
            },
        );
        message.api = "anthropic-messages".into();
        message.provider = "anthropic".into();
        message.model = "claude-test".into();
        Message::Assistant(std::sync::Arc::new(message))
    }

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
    fn seeds_history_without_the_final_user_message_and_is_deterministic() {
        let model = model();
        let messages = vec![
            user(1_000, "first question"),
            assistant(2_000, "first answer"),
            user(3_000, "second question"),
        ];
        let options = SeedTranscriptOptions {
            session_id: "sdk-1",
            cwd: "/work/project",
            model: &model,
            custom_tool_name_to_sdk: None,
            cache_ttl: None,
        };
        let seed = build_seed_transcript(&messages, &options);
        assert_eq!(
            seed.entries.len(),
            2,
            "the final user message is the resumed query's prompt"
        );
        assert_eq!(seed.entries[0].entry_type, "user");
        assert_eq!(seed.entries[1].entry_type, "assistant");
        assert_eq!(
            seed.entries[1].parent_uuid.as_deref(),
            Some(seed.entries[0].uuid.as_str())
        );
        assert_eq!(seed.entries[0].parent_uuid, None);
        assert!(seed.payload_bytes > 0);
        // Same history and options give byte-identical entries.
        let again = build_seed_transcript(&messages, &options);
        assert_eq!(again.entries, seed.entries);
        assert_eq!(again.assistant_uuid_by_index, seed.assistant_uuid_by_index);
        // The assistant uuid is keyed by the count of context messages up to and including it.
        assert_eq!(
            seed.assistant_uuid_by_index.get(&2),
            Some(&seed.entries[1].uuid)
        );
        let SeedMessage::Assistant(message) = &seed.entries[1].message else {
            panic!("assistant entry");
        };
        assert_eq!(message.model, "claude-test");
        assert_eq!(message.stop_reason, "end_turn");
    }

    #[test]
    fn parallel_tool_results_and_a_dropped_error_keep_assistant_uuids_on_their_counts() {
        let model = model();
        let mut errored = maho_ai::providers::faux::faux_assistant_message(
            "boom",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(maho_ai::types::StopReason::Error),
                error_message: Some("overloaded".into()),
                timestamp: Some(1_500),
                ..Default::default()
            },
        );
        errored.api = "anthropic-messages".into();
        errored.provider = "anthropic".into();
        errored.model = "claude-test".into();
        let mut calls = maho_ai::providers::faux::faux_assistant_message(
            maho_ai::providers::faux::FauxContent::Blocks(vec![
                maho_ai::providers::faux::faux_tool_call(
                    "read",
                    serde_json::Map::new(),
                    Some("call_a"),
                ),
                maho_ai::providers::faux::faux_tool_call(
                    "read",
                    serde_json::Map::new(),
                    Some("call_b"),
                ),
            ]),
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(maho_ai::types::StopReason::ToolUse),
                response_id: Some("msg_2000".into()),
                timestamp: Some(2_000),
                ..Default::default()
            },
        );
        calls.api = "anthropic-messages".into();
        calls.provider = "anthropic".into();
        calls.model = "claude-tools".into();
        let result = |id: &str, at: i64| {
            Message::ToolResult(maho_ai::types::ToolResultMessage {
                tool_call_id: id.into(),
                tool_name: "read".into(),
                content: vec![maho_ai::types::ContentBlock::text(format!("{id} output"))],
                details: None,
                usage: None,
                nested_calls: None,
                added_tool_names: None,
                is_error: false,
                timestamp: at,
            })
        };
        // Context indexes: 0 user, 1 errored assistant (dropped by the replay rules), 2 parallel tool calls,
        // 3-4 their results (merged into one user param), 5 answer, 6 the final prompt (not seeded).
        let messages = vec![
            user(1_000, "question"),
            Message::Assistant(std::sync::Arc::new(errored)),
            Message::Assistant(std::sync::Arc::new(calls)),
            result("call_a", 2_100),
            result("call_b", 2_200),
            assistant(3_000, "answer"),
            user(4_000, "next"),
        ];
        let options = SeedTranscriptOptions {
            session_id: "sdk-parallel",
            cwd: "/work/project",
            model: &model,
            custom_tool_name_to_sdk: None,
            cache_ttl: None,
        };
        let seed = build_seed_transcript(&messages, &options);
        let roles: Vec<&str> = seed.entries.iter().map(|entry| entry.entry_type).collect();
        assert_eq!(roles, ["user", "assistant", "user", "assistant"]);
        // Each seeded assistant uuid sits on the count of context messages up to and including it, even
        // though the param index of the answer (3) differs from its transformed index (4).
        assert_eq!(
            seed.assistant_uuid_by_index,
            BTreeMap::from([
                (3, seed.entries[1].uuid.clone()),
                (6, seed.entries[3].uuid.clone()),
            ])
        );
        let SeedMessage::Assistant(tools) = &seed.entries[1].message else {
            panic!("tool-call assistant entry");
        };
        assert_eq!(tools.model, "claude-tools");
        assert_eq!(tools.stop_reason, "tool_use");
        let SeedMessage::Assistant(answer) = &seed.entries[3].message else {
            panic!("answer entry");
        };
        assert_eq!(answer.model, "claude-test");
        assert_eq!(seed.entries[3].timestamp, iso_timestamp(3_000));
    }

    #[test]
    fn tail_breakpoint_lands_on_the_last_text_block() {
        let model = model();
        let messages = vec![user(1_000, "question"), assistant(2_000, "answer")];
        let options = SeedTranscriptOptions {
            session_id: "sdk-2",
            cwd: "/work/project",
            model: &model,
            custom_tool_name_to_sdk: None,
            cache_ttl: Some(PromptCacheTtl::OneHour),
        };
        let seed = build_seed_transcript(&messages, &options);
        let last = seed.entries.last().expect("last entry");
        match &last.message {
            SeedMessage::Assistant(message) => {
                let block = message.content.last().expect("block");
                assert_eq!(block["cache_control"]["ttl"], "1h");
            }
            SeedMessage::User { .. } => panic!("the history ends on the assistant"),
        }
    }

    /// senpi#8628: a seed's breakpoint only goes where Claude Code's gated marker lands - the closing text of a
    /// final assistant turn. A seeded history ending on tool results gets none.
    #[test]
    fn no_breakpoint_when_the_seeded_history_ends_on_tool_results() {
        let model = model();
        let mut calls = maho_ai::providers::faux::faux_assistant_message(
            maho_ai::providers::faux::FauxContent::Blocks(vec![
                maho_ai::providers::faux::faux_tool_call(
                    "read",
                    serde_json::Map::new(),
                    Some("call_a"),
                ),
            ]),
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(maho_ai::types::StopReason::ToolUse),
                response_id: Some("msg_2000".into()),
                timestamp: Some(2_000),
                ..Default::default()
            },
        );
        calls.api = "anthropic-messages".into();
        calls.provider = "anthropic".into();
        calls.model = "claude-tools".into();
        let messages = vec![
            user(1_000, "question"),
            Message::Assistant(std::sync::Arc::new(calls)),
            Message::ToolResult(maho_ai::types::ToolResultMessage {
                tool_call_id: "call_a".into(),
                tool_name: "read".into(),
                content: vec![maho_ai::types::ContentBlock::text("call_a output")],
                details: None,
                usage: None,
                nested_calls: None,
                added_tool_names: None,
                is_error: false,
                timestamp: 2_100,
            }),
        ];
        let options = SeedTranscriptOptions {
            session_id: "sdk-3",
            cwd: "/work/project",
            model: &model,
            custom_tool_name_to_sdk: None,
            cache_ttl: Some(PromptCacheTtl::OneHour),
        };
        let seed = build_seed_transcript(&messages, &options);
        assert_eq!(seed.entries.len(), 3, "user, assistant call, tool result");
        let rendered: Vec<serde_json::Value> = seed
            .entries
            .iter()
            .map(SeedTranscriptEntry::to_value)
            .collect();
        assert!(
            !serde_json::to_string(&rendered)
                .expect("entries")
                .contains("cache_control"),
            "no senpi marker when the seeded history ends on tool results"
        );
    }

    #[test]
    fn project_dir_name_counts_utf16_code_units_like_the_cli() {
        // A character outside the BMP is two UTF-16 code units, so two dashes (a missing path keeps its own name).
        // The path is built under the temp directory so the sanitized form ends the same way on every
        // platform: Windows canonicalizes `/missing-...` into a drive-relative path that gains a drive prefix.
        let wide = std::env::temp_dir().join("missing-\u{1F600}-dir");
        let narrow = std::env::temp_dir().join("missing-\u{e9}-dir");
        assert!(
            claude_project_dir_name(&wide).ends_with("-missing----dir"),
            "{}",
            claude_project_dir_name(&wide)
        );
        assert!(
            claude_project_dir_name(&narrow).ends_with("-missing---dir"),
            "{}",
            claude_project_dir_name(&narrow)
        );
    }

    #[test]
    fn project_dir_name_sanitizes_and_hashes_past_two_hundred() {
        let name = claude_project_dir_name(Path::new("/a/b-c.d/e"));
        assert!(name.ends_with("-a-b-c-d-e"), "{name}");
        assert!(!name.contains('/') && !name.contains('\\'), "{name}");
        let long = format!("/{}", "a".repeat(210));
        let name = claude_project_dir_name(Path::new(&long));
        let prefix: String = name.chars().take(201).collect();
        assert_eq!(prefix.len(), 201);
        assert_eq!(name.as_bytes()[200], b'-');
        assert!(
            name.len() > 201,
            "the base-36 hash of the full path follows"
        );
    }
}
