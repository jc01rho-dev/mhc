//! Port of senpi packages/coding-agent/src/core/session-manager.ts.
//!
//! Sessions are append-only JSONL trees. Entries are kept as serde_json::Value so that a file
//! read and re-written is byte-identical (key order preserved, unknown fields kept), which is what
//! makes maho able to read and resume omo/senpi v3 sessions.

use std::borrow::{Borrow, Cow};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::config::{app_name, get_agent_dir, get_sessions_dir};
use crate::messages::{
    create_branch_summary_message, create_compaction_summary_message, create_custom_message,
};
use crate::paths::{PathInputOptions, normalize_path, resolve_path};

pub const CURRENT_SESSION_VERSION: i64 = 3;

const SESSION_READ_BUFFER_SIZE: usize = 1024 * 1024;
const SESSION_HEADER_READ_BUFFER_SIZE: usize = 4096;
const MAX_SESSION_HEADER_SCAN_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct NewSessionOptions {
    pub id: Option<String>,
    pub parent_session: Option<String>,
    pub forked_from_leaf_id: Option<String>,
    pub spawned_by: Option<crate::session_lifecycle_types::SpawnedBy>,
}

/// The optional parts of an appended compaction entry: senpi `appendCompaction`'s `details`, `usage`, `fromHook`
/// and `replyLanguage`.
#[derive(Debug, Default)]
pub struct CompactionEntryExtras {
    pub details: Option<Value>,
    pub usage: Option<Value>,
    pub from_hook: Option<bool>,
    /// The reply language the caller read from the context this compaction replaces
    /// (`compaction_reply_language_fields` over a read it already holds, omo#11527), before the resident mirror is
    /// trimmed to the new window so chained checkpoints keep it. The append itself reads no history (senpi#8472),
    /// so `None` records no reply language.
    pub reply_language: Option<crate::compaction_reply_language::CompactionReplyLanguageFields>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct UsageTotals {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cost: f64,
    pub cost_unknown: bool,
    pub latest_cache_hit_rate: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionContext {
    pub messages: Vec<Value>,
    /// senpi `getSessionContextEntryId`: the session entry each projected message came from,
    /// index-aligned with `messages`. A typed side channel, never written into message JSON.
    pub entry_ids: Vec<String>,
    pub thinking_level: String,
    pub thinking_selection: Option<Value>,
    pub configuration_update: Option<Value>,
    pub model: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionTreeNode {
    pub entry: Value,
    pub children: Vec<SessionTreeNode>,
    pub label: Option<String>,
    pub label_timestamp: Option<String>,
}

pub fn create_session_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

pub fn is_valid_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let alnum = |b: u8| b.is_ascii_alphanumeric();
    !bytes.is_empty()
        && alnum(bytes[0])
        && alnum(bytes[bytes.len() - 1])
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'_' || *b == b'-')
}

/// The id a session file's name carries (`<timestamp>_<id>.jsonl`), when the name has that shape
/// and the id is valid.
pub fn session_file_name_id(path: &str) -> Option<String> {
    let name = Path::new(path).file_name()?.to_str()?;
    let stem = name.strip_suffix(".jsonl")?;
    // `YYYY-MM-DDTHH-MM-SS-mmmZ_<id>`: a 24-byte timestamp, `_`, then a non-empty id.
    let (timestamp, id) = (stem.get(..24)?, stem.get(25..)?);
    let digits = |range: std::ops::Range<usize>| {
        timestamp
            .get(range)
            .is_some_and(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
    };
    let shaped = digits(0..4)
        && digits(5..7)
        && digits(8..10)
        && digits(11..13)
        && digits(14..16)
        && digits(17..19)
        && digits(20..23)
        && timestamp.as_bytes().get(4) == Some(&b'-')
        && timestamp.as_bytes().get(7) == Some(&b'-')
        && timestamp.as_bytes().get(10) == Some(&b'T')
        && timestamp.as_bytes().get(13) == Some(&b'-')
        && timestamp.as_bytes().get(16) == Some(&b'-')
        && timestamp.as_bytes().get(19) == Some(&b'-')
        && timestamp.as_bytes().get(23) == Some(&b'Z')
        && stem.as_bytes().get(24) == Some(&b'_');
    if !shaped || id.is_empty() {
        return None;
    }
    is_valid_session_id(id).then(|| id.to_owned())
}

/// Opening or creating a session at a path without an explicit id adopts the id its file name carries.
fn with_file_name_id(path: &str, options: Option<NewSessionOptions>) -> Option<NewSessionOptions> {
    if options.as_ref().is_some_and(|options| options.id.is_some()) {
        return options;
    }
    match session_file_name_id(path) {
        Some(id) => Some(NewSessionOptions {
            id: Some(id),
            ..options.unwrap_or_default()
        }),
        None => options,
    }
}

pub fn assert_valid_session_id(id: &str) {
    if !is_valid_session_id(id) {
        panic!(
            "Session id must be non-empty, contain only alphanumeric characters, '-', '_', and '.', and start and end with an alphanumeric character"
        );
    }
}

fn generate_id(exists: impl Fn(&str) -> bool) -> String {
    for _ in 0..100 {
        let id = uuid::Uuid::new_v4().to_string()[..8].to_owned();
        if !exists(&id) {
            return id;
        }
    }
    uuid::Uuid::new_v4().to_string()
}

pub(crate) fn entry_type(entry: &Value) -> &str {
    entry
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn migrate_v1_to_v2(entries: &mut [Value]) {
    let mut ids: HashMap<String, Value> = HashMap::new();
    let mut prev_id: Option<String> = None;
    for index in 0..entries.len() {
        if entry_type(&entries[index]) == "session" {
            entries[index]["version"] = Value::from(2);
            continue;
        }
        let id = generate_id(|candidate| ids.contains_key(candidate));
        ids.insert(id.clone(), Value::Null);
        entries[index]["id"] = Value::from(id.clone());
        match &prev_id {
            Some(previous) => entries[index]["parentId"] = Value::from(previous.clone()),
            None => entries[index]["parentId"] = Value::Null,
        }
        prev_id = Some(id);

        if entry_type(&entries[index]) == "compaction" {
            let first_kept_index = entries[index]
                .get("firstKeptEntryIndex")
                .and_then(Value::as_i64);
            if let Some(first_kept_index) = first_kept_index {
                if let Some(target) = entries.get(first_kept_index as usize)
                    && entry_type(target) != "session"
                {
                    let target_id = target.get("id").cloned().unwrap_or(Value::Null);
                    entries[index]["firstKeptEntryId"] = target_id;
                }
                if let Some(object) = entries[index].as_object_mut() {
                    object.shift_remove("firstKeptEntryIndex");
                }
            }
        }
    }
}

fn migrate_v2_to_v3(entries: &mut [Value]) {
    for entry in entries.iter_mut() {
        if entry_type(entry) == "session" {
            entry["version"] = Value::from(3);
            continue;
        }
        if entry_type(entry) == "message"
            && let Some(message) = entry.get_mut("message")
            && message.get("role").and_then(Value::as_str) == Some("hookMessage")
        {
            message["role"] = Value::from("custom");
        }
    }
}

pub fn migrate_to_current_version(entries: &mut [Value]) -> bool {
    let version = entries
        .iter()
        .find(|entry| entry_type(entry) == "session")
        .and_then(|header| header.get("version").and_then(Value::as_i64))
        .unwrap_or(1);
    if version >= CURRENT_SESSION_VERSION {
        return false;
    }
    if version < 2 {
        migrate_v1_to_v2(entries);
    }
    if version < 3 {
        migrate_v2_to_v3(entries);
    }
    true
}

pub fn migrate_session_entries(entries: &mut [Value]) {
    migrate_to_current_version(entries);
}

pub fn parse_session_entries(content: &str) -> Vec<Value> {
    content
        .trim()
        .split('\n')
        .filter_map(parse_session_entry_line)
        .collect()
}

/// senpi `compactUpdatesEnabled()` (engine-socket-flag.ts): the `<brand>_ENGINE_SOCKET_COMPACT_UPDATES`
/// rollout flag, explicit `1`/`true` only. Off, no transcript base is captured and no journal byte cache kept.
fn compact_updates_enabled() -> bool {
    matches!(
        crate::brand::env_value(
            "ENGINE_SOCKET_COMPACT_UPDATES",
            &crate::config::current_env()
        )
        .as_deref(),
        Some("1" | "true")
    )
}

pub(crate) fn parse_session_entry_line(line: &str) -> Option<Value> {
    if line.trim().is_empty() {
        return None;
    }
    // A malformed line is skipped, except for a whole entry another writer appended after a torn fragment (senpi#3904).
    match serde_json::from_str::<Value>(line) {
        Ok(entry) => Some(entry),
        Err(_) => crate::session_torn_line::entry_after_torn_prefix(line).map(|(entry, _)| entry),
    }
}

pub fn get_latest_compaction_entry(entries: &[Value]) -> Option<Value> {
    entries
        .iter()
        .rev()
        .find(|entry| entry_type(entry) == "compaction")
        .cloned()
}

/// Drops the spare capacity a parse leaves in every object and array; values and key order are unchanged.
fn shrink_json_to_fit(value: &mut Value) {
    match value {
        Value::Array(items) => {
            items.shrink_to_fit();
            items.iter_mut().for_each(shrink_json_to_fit);
        }
        Value::Object(object) => {
            let parsed = std::mem::take(object);
            let mut fitted = serde_json::Map::with_capacity(parsed.len());
            for (key, mut item) in parsed {
                shrink_json_to_fit(&mut item);
                fitted.insert(key, item);
            }
            *object = fitted;
        }
        _ => {}
    }
}

fn build_entry_index(entries: &[Value]) -> HashMap<&str, &Value> {
    let mut index = HashMap::new();
    for entry in entries {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            index.insert(id, entry);
        }
    }
    index
}

pub fn build_session_path(entries: &[Value], leaf_id: Option<&str>) -> Vec<Value> {
    session_path_refs(entries, leaf_id)
        .into_iter()
        .cloned()
        .collect()
}

// PERF-DIVERGENCE(senpi session-manager.ts): upstream walks the path once keeping object references; the public Vec<Value> wrappers still clone, but internal context building borrows the path instead of deep-cloning every entry on it (twice). Same entries, same order.
fn session_path_refs<'a>(entries: &'a [Value], leaf_id: Option<&str>) -> Vec<&'a Value> {
    let index = build_entry_index(entries);
    let mut leaf = match leaf_id {
        None => entries.last(),
        Some("") => return Vec::new(),
        Some(id) => index.get(id).copied().or_else(|| entries.last()),
    };
    let mut path = Vec::new();
    let mut visited = std::collections::HashSet::new();
    while let Some(current) = leaf {
        if let Some(id) = current.get("id").and_then(Value::as_str)
            && !visited.insert(id)
        {
            break;
        }
        path.push(current);
        leaf = current
            .get("parentId")
            .and_then(Value::as_str)
            .and_then(|parent| index.get(parent).copied());
    }
    path.reverse();
    path
}

#[derive(Debug, Clone, PartialEq)]
struct ContextSettings {
    thinking_level: String,
    thinking_selection: Option<Value>,
    configuration_update: Option<Value>,
    model: Option<(String, String)>,
}

fn normalize_provider(provider: &str) -> String {
    maho_ai::legacy_provider_ids::normalize_provider_id(provider)
}

fn get_session_context_settings(path: &[&Value]) -> ContextSettings {
    let mut thinking_level = "off".to_owned();
    let mut thinking_selection: Option<Value> = None;
    let mut configuration_update: Option<Value> = None;
    let mut model: Option<(String, String)> = None;
    let mut is_model_selection_explicit = false;
    let mut is_in_fallback_window = false;
    let mut pre_fallback_thinking_level = thinking_level.clone();
    let mut pre_fallback_thinking_selection: Option<Value> = None;

    for entry in path.iter().copied() {
        match entry_type(entry) {
            "thinking_level_change" => {
                thinking_level = entry
                    .get("thinkingLevel")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                thinking_selection = entry.get("thinkingSelection").cloned();
            }
            "configuration_update" => {
                configuration_update = Some(json!({
                    "effort": entry.get("reasoning").and_then(|r| r.get("effort")).cloned().unwrap_or(Value::Null)
                }));
            }
            "model_change" => {
                let reason = entry.get("reason").and_then(Value::as_str);
                match reason {
                    Some("fallback") => {
                        if !is_in_fallback_window {
                            pre_fallback_thinking_level = thinking_level.clone();
                            pre_fallback_thinking_selection = thinking_selection.clone();
                            let original_provider =
                                entry.get("originalProvider").and_then(Value::as_str);
                            let original_model_id =
                                entry.get("originalModelId").and_then(Value::as_str);
                            if let (Some(provider), Some(model_id)) =
                                (original_provider, original_model_id)
                            {
                                model = Some((normalize_provider(provider), model_id.to_owned()));
                                is_model_selection_explicit = true;
                            }
                        }
                        is_in_fallback_window = true;
                    }
                    Some("fallback-revert") => {
                        if is_in_fallback_window {
                            thinking_level = pre_fallback_thinking_level.clone();
                            thinking_selection = pre_fallback_thinking_selection.clone();
                        }
                        is_in_fallback_window = false;
                    }
                    _ => {
                        is_in_fallback_window = false;
                        let provider = entry.get("provider").and_then(Value::as_str);
                        let model_id = entry.get("modelId").and_then(Value::as_str);
                        if let (Some(provider), Some(model_id)) = (provider, model_id) {
                            model = Some((normalize_provider(provider), model_id.to_owned()));
                            is_model_selection_explicit = true;
                        }
                    }
                }
            }
            "message" => {
                let message = entry.get("message");
                let is_assistant = message.and_then(|m| m.get("role")).and_then(Value::as_str)
                    == Some("assistant");
                if is_assistant && !is_in_fallback_window {
                    let provider = message
                        .and_then(|m| m.get("provider"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if is_model_selection_explicit
                        && model.as_ref().map(|(p, _)| p.as_str())
                            == Some(normalize_provider(provider).as_str())
                    {
                        continue;
                    }
                    let model_id = message
                        .and_then(|m| m.get("model"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    model = Some((normalize_provider(provider), model_id.to_owned()));
                    is_model_selection_explicit = false;
                }
            }
            _ => {}
        }
    }

    if is_in_fallback_window {
        thinking_level = pre_fallback_thinking_level;
        thinking_selection = pre_fallback_thinking_selection;
    }

    ContextSettings {
        thinking_level,
        thinking_selection,
        configuration_update,
        model,
    }
}

/// Whether `message` opens a turn. A person's message always does. A message an extension sent does once the turn before
/// it has ended: that is a wake, such as a finished job's notice (senpi#9847). Inside a turn it only accompanies the
/// turn.
fn opens_turn(role: &str, turn_ended: bool) -> bool {
    role == "user" || (role == "custom" && turn_ended)
}

/// One turn of the conversation: `messages[start..end]`, refused when a policy refusal ended it.
struct RefusalTurn {
    start: usize,
    end: usize,
    refused: bool,
}

fn message_role(message: &Value) -> &str {
    message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// Whether an assistant message ends its turn (senpi#7989): an error or an abort without any content
/// answered nothing, so nobody knows yet whether the provider accepts that input, and a wake behind it
/// joins the same turn (senpi#9847).
fn assistant_answers(message: &Value) -> bool {
    match message.get("stopReason").and_then(Value::as_str) {
        Some("toolUse") => false,
        Some("error" | "aborted") => {
            is_classifier_refusal_json(message)
                || message
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|parts| {
                        parts.iter().any(|part| {
                            part.get("type").and_then(Value::as_str) != Some("text")
                                || part
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .is_some_and(|text| !text.is_empty())
                        })
                    })
        }
        _ => true,
    }
}

fn turns_of<M: Borrow<Value>>(messages: &[M]) -> Vec<RefusalTurn> {
    let mut turns = Vec::new();
    let mut start = 0usize;
    let mut refused = false;
    // Nothing has ended a turn before the first message, so a wake at the front opens its own.
    let mut turn_ended = true;
    for (index, message) in messages.iter().enumerate() {
        let message: &Value = message.borrow();
        let role = message_role(message);
        if opens_turn(role, turn_ended) {
            turns.push(RefusalTurn {
                start,
                end: index,
                refused,
            });
            start = index;
            refused = false;
            turn_ended = false;
        } else if role == "assistant" {
            refused |= is_classifier_refusal_json(message);
            turn_ended = assistant_answers(message);
        } else if matches!(role, "compactionSummary" | "branchSummary") {
            // What the summary replaced has ended; a wake kept right behind it is the input of its own turn.
            turn_ended = true;
        }
    }
    turns.push(RefusalTurn {
        start,
        end: messages.len(),
        refused,
    });
    turns
}

/// The wakes that opened the turn at `start`: several can be delivered as one input.
fn input_end<M: Borrow<Value>>(messages: &[M], start: usize) -> usize {
    let mut end = start;
    while messages
        .get(end)
        .is_some_and(|message| message_role(message.borrow()) == "custom")
    {
        end += 1;
    }
    end
}

/// senpi policy-refusal-exchange.ts `refusedTurnIndexes` (senpi#7989, senpi#9847): indexes of every message in a
/// turn a provider policy refusal ended - from the input that started the turn to the next input, tool calls with
/// their results. Replaying the refused input makes every later request refused again, on any model, so no request,
/// compaction or summary may carry it. The refusal is recognized from the recorded message alone, so a session
/// written before the refusal was marked recovers on load. Only user/assistant/toolResult roles are exchange messages;
/// a wake (a custom message that opened a turn, or that followed an unanswered one) is input too (senpi#9847).
pub fn refused_turn_indexes<M: Borrow<Value>>(messages: &[M]) -> std::collections::HashSet<usize> {
    let mut indexes = std::collections::HashSet::new();
    for turn in turns_of(messages) {
        if !turn.refused {
            continue;
        }
        // Wakes are input while nothing has answered: at the start of their turn, and behind an unanswered one.
        let mut wakes_are_input = messages
            .get(turn.start)
            .map(Borrow::borrow)
            .is_some_and(|message| message_role(message) == "custom");
        for index in turn.start..turn.end {
            let Some(message) = messages.get(index).map(Borrow::borrow) else {
                continue;
            };
            let role = message_role(message);
            if role == "assistant" {
                wakes_are_input = message.get("stopReason").and_then(Value::as_str)
                    != Some("toolUse")
                    && !assistant_answers(message);
            } else if role != "custom" {
                wakes_are_input = false;
            }
            if matches!(role, "user" | "assistant" | "toolResult")
                || (role == "custom" && wakes_are_input)
            {
                indexes.insert(index);
            }
        }
    }
    indexes
}

/// The text of the input that opened the newest turn, for telling two refused inputs apart (senpi#9847). Wakes
/// delivered together opened the turn as one input, so their texts are read together.
pub fn newest_turn_input<M: Borrow<Value>>(messages: &[M]) -> String {
    let start = turns_of(messages).last().map_or(0, |turn| turn.start);
    let Some(first) = messages.get(start).map(Borrow::borrow) else {
        return String::new();
    };
    let end = match message_role(first) {
        "user" => start + 1,
        "custom" => input_end(messages, start),
        _ => return String::new(),
    };
    let mut text = String::new();
    for message in messages.iter().take(end).skip(start) {
        let message: &Value = message.borrow();
        if !matches!(message_role(message), "user" | "custom") {
            return String::new();
        }
        match message.get("content") {
            Some(Value::String(part)) => text.push_str(part),
            Some(Value::Array(parts)) => text.extend(parts.iter().map(|part| {
                if part.get("type").and_then(Value::as_str) == Some("text") {
                    part.get("text").and_then(Value::as_str).unwrap_or_default()
                } else {
                    ""
                }
            })),
            _ => {}
        }
    }
    text
}

/// The refusal a recorded assistant message carries, read from its provider fields only: typed
/// `stopDetails`, the provider's own stop reason (senpi#9570), the error text of a provider error, and the
/// local-failure mark (senpi#7989).
fn is_classifier_refusal_json(message: &Value) -> bool {
    let stop_reason = message.get("stopReason").and_then(Value::as_str);
    let typed = message
        .get("stopDetails")
        .and_then(|details| details.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| matches!(kind, "refusal" | "sensitive"));
    if typed {
        return matches!(stop_reason, Some("error" | "toolUse"));
    }
    let raw_stop_reason = message.get("rawStopReason").and_then(Value::as_str);
    if maho_ai::utils::stop_details::policy_stop_details(raw_stop_reason).is_some() {
        return stop_reason == Some("error");
    }
    stop_reason == Some("error")
        && message.get("failureSource").and_then(Value::as_str) != Some("local")
        && message
            .get("errorMessage")
            .and_then(Value::as_str)
            .is_some_and(|text| {
                maho_ai::utils::stop_details::message_has_policy_refusal_wording(text)
            })
}

/// [`session_entry_to_context_messages`] of an entry that is borrowed or already owned: the message of an ordinary
/// message entry is borrowed or moved out instead of copied.
fn entry_context_messages(entry: Cow<'_, Value>) -> Vec<Cow<'_, Value>> {
    let ordinary = entry_type(&entry) == "message"
        && entry
            .get("message")
            .and_then(|message| message.get("content"))
            .is_some_and(|content| !content.is_null());
    if !ordinary {
        return session_entry_to_context_messages(&entry)
            .into_iter()
            .map(Cow::Owned)
            .collect();
    }
    vec![match entry {
        Cow::Borrowed(entry) => Cow::Borrowed(&entry["message"]),
        Cow::Owned(mut entry) => Cow::Owned(entry["message"].take()),
    }]
}

pub fn session_entry_to_context_messages(entry: &Value) -> Vec<Value> {
    match entry_type(entry) {
        "message" => {
            let Some(message) = entry.get("message") else {
                return Vec::new();
            };
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if matches!(role, "user" | "assistant" | "toolResult")
                && message.get("content").is_none_or(Value::is_null)
            {
                let mut patched = message.clone();
                patched["content"] = Value::Array(Vec::new());
                return vec![patched];
            }
            vec![message.clone()]
        }
        "configuration_update" => vec![json!({
            "role": "configurationUpdate",
            "content": [],
            "effort": entry.get("reasoning").and_then(|r| r.get("effort")).cloned().unwrap_or(Value::Null),
            "timestamp": parse_entry_timestamp(entry),
        })],
        "custom_message" => {
            let content = entry
                .get("content")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            let timestamp = entry
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or_default();
            vec![create_custom_message(
                entry
                    .get("customType")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                content,
                entry
                    .get("display")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                entry.get("details").cloned(),
                timestamp,
            )]
        }
        "branch_summary" => {
            let summary = entry
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if summary.is_empty() {
                return Vec::new();
            }
            vec![create_branch_summary_message(
                summary,
                entry
                    .get("fromId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                entry
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )]
        }
        "compaction" => {
            let summary = create_compaction_summary_message(
                entry
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                entry
                    .get("tokensBefore")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                entry
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                entry.get("details").cloned(),
            );
            let system = entry.get("systemMessage").cloned().map(|mut m| {
                m["timestamp"] = Value::from(parse_entry_timestamp(entry));
                m
            });
            let pinned = crate::session_brief::compaction_pins_brief(entry)
                .then(|| entry["firstUserMessage"]["message"].clone());
            [
                system.into_iter().collect::<Vec<_>>(),
                pinned.into_iter().collect::<Vec<_>>(),
                vec![summary],
            ]
            .into_iter()
            .flatten()
            .collect()
        }
        _ => Vec::new(),
    }
}

fn parse_entry_timestamp(entry: &Value) -> i64 {
    entry
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).ok())
        .map(|value| value.timestamp_millis())
        .unwrap_or(0)
}

pub fn build_context_entries(entries: &[Value], leaf_id: Option<&str>) -> Vec<Value> {
    context_entry_refs(session_path_refs(entries, leaf_id))
        .into_iter()
        .cloned()
        .collect()
}

// PERF-DIVERGENCE(senpi session-manager.ts): upstream selects compaction-aware entries from shared object references; this borrows from the path instead of cloning each selected entry. Same entries, same order.
fn context_entry_refs(path: Vec<&Value>) -> Vec<&Value> {
    let mut compaction: Option<&Value> = None;
    for entry in path.iter().copied() {
        if entry_type(entry) == "compaction" {
            compaction = Some(entry);
        }
    }
    let Some(compaction) = compaction else {
        return path;
    };
    let Some(compaction_index) = path
        .iter()
        .position(|entry| entry.get("id") == compaction.get("id"))
    else {
        return path;
    };
    let first_kept_entry_id = compaction
        .get("firstKeptEntryId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut context_entries = vec![compaction];
    let mut found_first_kept = false;
    for entry in path.iter().copied().take(compaction_index) {
        if entry_type(entry) == "compaction" {
            continue;
        }
        if entry.get("id").and_then(Value::as_str) == Some(first_kept_entry_id) {
            found_first_kept = true;
        }
        if found_first_kept {
            context_entries.push(entry);
        }
    }
    context_entries.extend(path.iter().copied().skip(compaction_index + 1));
    context_entries
}

pub fn build_session_context(entries: &[Value], leaf_id: Option<&str>) -> SessionContext {
    // PERF-DIVERGENCE(senpi session-manager.ts): upstream builds the path once; the previous port built and deep-cloned it twice, this builds it once as references shared by the settings scan and the context-entry selection. Output is identical.
    build_session_context_from_path(session_path_refs(entries, leaf_id), |selected| {
        selected.into_iter().map(Cow::Borrowed).collect()
    })
}

/// A compaction whose `omit-unsafe-v1` policy makes `build_session_context_from_path` repair the
/// messages of every entry before it.
fn is_retained_message_checkpoint(entry: &Value) -> bool {
    entry_type(entry) == "compaction"
        && entry
            .get("details")
            .and_then(|details| details.get("retainedMessagePolicy"))
            .and_then(Value::as_str)
            == Some("omit-unsafe-v1")
}

/// `build_session_context` over an already-walked path. The settings scan and the entry selection
/// read only short fields (type, id, parentId, model and thinking fields, firstKeptEntryId, the
/// retention policy), so they run on the path as given; `materialize` turns just the selected
/// context entries into full values, in order.
fn build_session_context_from_path<'a>(
    path: Vec<&'a Value>,
    materialize: impl FnOnce(Vec<&'a Value>) -> Vec<Cow<'a, Value>>,
) -> SessionContext {
    let settings = get_session_context_settings(&path);
    let (entry_ids, messages) = project_session_path(path, materialize)
        .into_iter()
        .map(|(entry_id, message)| (entry_id.to_owned(), message.into_owned()))
        .unzip();
    SessionContext {
        messages,
        entry_ids,
        thinking_level: settings.thinking_level,
        thinking_selection: settings.thinking_selection,
        configuration_update: settings.configuration_update,
        model: settings.model,
    }
}

/// The context messages of `path`, each with the id of its entry.
// PERF-DIVERGENCE(senpi session-manager.ts buildSessionContext): upstream shares the message objects; here the
// messages stay borrowed until a caller needs its own, because every model request projects the whole branch.
fn project_session_path<'a>(
    path: Vec<&'a Value>,
    materialize: impl FnOnce(Vec<&'a Value>) -> Vec<Cow<'a, Value>>,
) -> Vec<(&'a str, Cow<'a, Value>)> {
    // senpi projectSession: only entries retained by an `omit-unsafe-v1` checkpoint are repaired;
    // later messages keep their normal semantics and the source transcript is never edited.
    let retained_ids: Option<std::collections::HashSet<&str>> = path
        .iter()
        .rposition(|entry| is_retained_message_checkpoint(entry))
        .map(|recovery_index| {
            path[..recovery_index]
                .iter()
                .filter_map(|entry| entry.get("id").and_then(Value::as_str))
                .collect()
        });
    let selected = context_entry_refs(path.clone());
    let mut projected: Vec<(&'a Value, Vec<Cow<'a, Value>>)> = selected
        .iter()
        .copied()
        .zip(materialize(selected.clone()))
        .map(|(entry, full)| (entry, entry_context_messages(full)))
        .collect();
    crate::compaction_reply_language::annotate_compaction_user_language(&mut projected, &path);
    let mut retained_messages: Vec<Value> = Vec::new();
    if let Some(retained_ids) = &retained_ids {
        for (entry, messages) in &projected {
            if entry
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| retained_ids.contains(id))
            {
                retained_messages.extend(messages.iter().cloned().map(Cow::into_owned));
            }
        }
        retained_messages =
            crate::retained_message_projection::project_retained_messages(&retained_messages);
    }
    let mut repaired = retained_messages.into_iter();
    // senpi policy-refusal-exchange.ts (senpi#7989): a policy-refused turn never reaches the model
    // again, also in a session file an earlier engine wrote - replaying the refused input makes every
    // later request refused again, on any model. The transcript keeps the messages.
    let refused = refused_turn_indexes(
        &projected
            .iter()
            .flat_map(|(_, messages)| messages.iter().map(|message| &**message))
            .collect::<Vec<_>>(),
    );
    projected
        .into_iter()
        .flat_map(|(entry, messages)| {
            let entry_id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
            let is_retained = retained_ids
                .as_ref()
                .is_some_and(|ids| ids.contains(entry_id));
            messages
                .into_iter()
                .map(|message| {
                    let message = if is_retained {
                        repaired.next().map_or(message, Cow::Owned)
                    } else {
                        message
                    };
                    (entry_id, message)
                })
                .collect::<Vec<_>>()
        })
        .enumerate()
        .filter(|(index, _)| !refused.contains(index))
        .map(|(_, pair)| pair)
        .collect()
}

pub fn get_default_session_dir_path(cwd: &str, agent_dir: &str) -> String {
    let options = PathInputOptions::default();
    let resolved_cwd = resolve_path(cwd, cwd, &options);
    let resolved_agent_dir = resolve_path(agent_dir, agent_dir, &options);
    Path::new(&resolved_agent_dir)
        .join("sessions")
        .join(session_dir_name(&resolved_cwd))
        .to_string_lossy()
        .into_owned()
}

/// Most file systems take 255 bytes for one name.
const MAX_SESSION_DIR_NAME_BYTES: usize = 200;

/// senpi's folder name for a cwd. senpi cannot create a name over the file system's limit; mhc shortens
/// an over-long one and tells such cwds apart by a hash.
fn session_dir_name(resolved_cwd: &str) -> String {
    use sha2::{Digest, Sha256};
    let folded = resolved_cwd
        .trim_start_matches(['/', '\\'])
        .replace(['/', '\\', ':'], "-");
    let name = format!("--{folded}--");
    if name.len() <= MAX_SESSION_DIR_NAME_BYTES {
        return name;
    }
    let digest = hex::encode(Sha256::digest(resolved_cwd.as_bytes()));
    let hash = &digest[..16];
    let room = MAX_SESSION_DIR_NAME_BYTES - "---".len() - hash.len() - "--".len();
    let prefix = &folded[..folded.floor_char_boundary(room)];
    format!("--{prefix}-{hash}--")
}

pub fn get_default_session_dir(cwd: &str) -> String {
    get_default_session_dir_with(cwd, &get_agent_dir())
}

pub fn get_default_session_dir_with(cwd: &str, agent_dir: &str) -> String {
    let session_dir = get_default_session_dir_path(cwd, agent_dir);
    let _ = std::fs::create_dir_all(&session_dir);
    session_dir
}

pub fn load_entries_from_file(file_path: &str) -> Vec<Value> {
    load_entries_from_file_prepared(file_path, &mut |_| {})
}

/// `load_entries_from_file` with `prepare` applied to each entry as soon as its line is parsed, so a
/// caller that externalizes large strings never holds the whole parsed history at once.
pub(crate) fn load_entries_from_file_prepared(
    file_path: &str,
    prepare: &mut dyn FnMut(&mut Value),
) -> Vec<Value> {
    let resolved = normalize_path(file_path, &PathInputOptions::default());
    let Ok(file) = std::fs::File::open(&resolved) else {
        return Vec::new();
    };
    let mut reader = BufReader::with_capacity(SESSION_READ_BUFFER_SIZE, file);
    let mut entries = Vec::new();
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buffer);
                if let Some(mut entry) =
                    parse_session_entry_line(line.trim_end_matches(['\n', '\r']))
                {
                    prepare(&mut entry);
                    entries.push(entry);
                }
            }
            Err(_) => break,
        }
    }
    let Some(header) = entries.first() else {
        return entries;
    };
    if entry_type(header) != "session" || header.get("id").and_then(Value::as_str).is_none() {
        return Vec::new();
    }
    entries
}

/// Visits the entries of `session_file` in file order, header included, reading the file a page at a time
/// (senpi#3968), so a whole-history read of a trimmed mirror never holds every parsed entry of a long session.
/// `visit` returns `Break` to stop reading.
fn visit_persisted_entries(session_file: &str, visit: &mut dyn FnMut(Value) -> ControlFlow<()>) {
    // A history read keeps what it read before a failure.
    let read = crate::session_entry_file::visit_session_entry_pages(
        session_file,
        crate::session_entry_file::SESSION_ENTRY_PAGE_BYTES,
        &mut |page| {
            for entry in page {
                if visit(entry).is_break() {
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        },
    );
    if !matches!(read, Ok(true)) {
        crate::hidden_stdout_log::append_debug_note(&format!(
            "cannot read the session history from {session_file}: the file is missing, unreadable or has no session header"
        ));
    }
}

/// Brings strings whose blob is gone back into `store`, from the session file: it is the authority for every string
/// the store ever spilled (senpi#1631). Reads the file once, however many strings are missing, and resolves the ids
/// it does not hold. A file that cannot be read is an error: it says nothing about the ids it holds.
pub(crate) fn restore_resident_strings_from_file(
    session_file: Option<&str>,
    store: &crate::session_resident_store::ResidentStringStore,
    ids: &HashSet<String>,
) -> std::io::Result<HashSet<String>> {
    let mut wanted = ids.clone();
    let Some(session_file) = session_file else {
        return Ok(wanted);
    };
    if wanted.is_empty() {
        return Ok(wanted);
    }
    crate::session_entry_file::visit_session_entry_pages(
        session_file,
        crate::session_entry_file::SESSION_ENTRY_PAGE_BYTES,
        &mut |page| {
            for entry in &page {
                store.restore(entry, &mut wanted);
                if wanted.is_empty() {
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        },
    )?;
    Ok(wanted)
}

/// The first entry of `session_file` that `matches` accepts; the read stops at its page.
fn find_persisted_entry(session_file: &str, matches: impl Fn(&Value) -> bool) -> Option<Value> {
    let mut found = None;
    visit_persisted_entries(session_file, &mut |entry| {
        if matches(&entry) {
            found = Some(entry);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    found
}

enum HeaderProbe {
    Found(Value),
    Invalid,
    Inconclusive,
}

fn probe_session_header(file_path: &str) -> HeaderProbe {
    let Ok(mut file) = std::fs::File::open(file_path) else {
        return HeaderProbe::Invalid;
    };
    let mut scanned = 0usize;
    let mut chunk = vec![0u8; SESSION_HEADER_READ_BUFFER_SIZE];
    let mut pending: Vec<u8> = Vec::new();
    while scanned < MAX_SESSION_HEADER_SCAN_BYTES {
        let read_length = chunk.len().min(MAX_SESSION_HEADER_SCAN_BYTES - scanned);
        let Ok(bytes_read) = file.read(&mut chunk[..read_length]) else {
            return HeaderProbe::Invalid;
        };
        if bytes_read == 0 {
            let line = String::from_utf8_lossy(&pending).into_owned();
            return match header_candidate(&line) {
                Some(Some(header)) => HeaderProbe::Found(header),
                _ => HeaderProbe::Invalid,
            };
        }
        scanned += bytes_read;
        pending.extend_from_slice(&chunk[..bytes_read]);
        while let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = pending.drain(..=newline).collect();
            let line = String::from_utf8_lossy(&line).into_owned();
            if let Some(candidate) = header_candidate(line.trim_end_matches(['\n', '\r'])) {
                return match candidate {
                    Some(header) => HeaderProbe::Found(header),
                    None => HeaderProbe::Invalid,
                };
            }
        }
    }
    let mut probe = [0u8; 1];
    match file.read(&mut probe) {
        Ok(0) => {
            let line = String::from_utf8_lossy(&pending).into_owned();
            match header_candidate(&line) {
                Some(Some(header)) => HeaderProbe::Found(header),
                _ => HeaderProbe::Invalid,
            }
        }
        Ok(_) => HeaderProbe::Inconclusive,
        Err(_) => HeaderProbe::Invalid,
    }
}

/// The refusal of a non-empty file that holds no session, whether a load or a switch meets it.
fn invalid_session_file(path: &str) -> String {
    format!(
        "Session file is not a valid {} session: {path}. Missing or invalid header; restore a backup or fork the remaining entries.",
        app_name()
    )
}

pub fn read_session_header(file_path: &str) -> Option<Value> {
    match probe_session_header(file_path) {
        HeaderProbe::Found(header) => return Some(header),
        HeaderProbe::Invalid => return None,
        HeaderProbe::Inconclusive => {}
    }
    let file = std::fs::File::open(file_path).ok()?;
    let mut reader = BufReader::with_capacity(SESSION_READ_BUFFER_SIZE, file);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buffer);
                if let Some(candidate) = header_candidate(line.trim_end_matches(['\n', '\r'])) {
                    return candidate;
                }
            }
        }
    }
}

fn header_candidate(line: &str) -> Option<Option<Value>> {
    if line.trim().is_empty() {
        return None;
    }
    let entry = parse_session_entry_line(line)?;
    if entry_type(&entry) != "session" || entry.get("id").and_then(Value::as_str).is_none() {
        return Some(None);
    }
    Some(Some(entry))
}

pub fn find_most_recent_session(session_dir: &str, cwd: Option<&str>) -> Option<String> {
    let resolved_session_dir = normalize_path(session_dir, &PathInputOptions::default());
    let resolved_cwd = cwd.map(|cwd| resolve_path(cwd, cwd, &PathInputOptions::default()));
    let entries = std::fs::read_dir(&resolved_session_dir).ok()?;
    let mut candidates: Vec<(std::time::SystemTime, String)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
            continue;
        }
        let modified = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok();
        if let Some(modified) = modified {
            candidates.push((modified, path.to_string_lossy().into_owned()));
        }
    }
    candidates.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    for (_, path_string) in candidates {
        let Some(Some(header)) = header_candidate_file(&path_string) else {
            continue;
        };
        if let Some(resolved_cwd) = &resolved_cwd {
            let header_cwd = header.get("cwd").and_then(Value::as_str);
            let matches = header_cwd
                .filter(|cwd| !cwd.is_empty())
                .map(|cwd| resolve_path(cwd, cwd, &PathInputOptions::default()) == *resolved_cwd)
                .unwrap_or(false);
            if !matches {
                continue;
            }
        }
        return Some(path_string);
    }
    None
}

fn header_candidate_file(path: &str) -> Option<Option<Value>> {
    read_session_header(path).map(Some)
}

pub fn resolve_moved_session_path(path: &str) -> String {
    crate::schedule::moved_paths::resolve(path)
}

#[derive(Debug, Clone, Default)]
struct SessionOwnership {
    session_file: Option<String>,
    persisted: bool,
    hold: Option<crate::schedule::runner_lease::SessionHold>,
    hold_error: Option<String>,
    /// Exclusive lock on the session's sidecar lock file; `prune_sessions` skips locked sessions.
    retention_lock: Option<Arc<RetentionLock>>,
    retention_lock_error: Option<String>,
}

/// Exclusive lock on `<session>.jsonl.lock`. The session file itself is never locked: Windows
/// byte-range locks are mandatory and would make other handles' writes to it fail.
#[derive(Debug)]
struct RetentionLock {
    // Held only for its lock; closing it on drop releases the lock.
    _file: std::fs::File,
    path: PathBuf,
}

impl RetentionLock {
    /// Unlinks the sidecar. Only called while this lock is verified to be on the path's current
    /// inode; it is never done on session exit, so a stable inode is what contenders lock.
    /// Not done on non-Unix platforms, where inode identity cannot be verified on stable Rust.
    fn unlink_sidecar(&self) {
        #[cfg(unix)]
        if let Err(error) = std::fs::remove_file(&self.path) {
            crate::hidden_stdout_log::append_debug_note(&format!(
                "session retention: cannot remove {}: {error}",
                self.path.display()
            ));
        }
    }
}

fn retention_lock_path(session_file: &Path) -> PathBuf {
    let mut name = session_file.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// Takes the exclusive lock, then checks the locked handle is still the file at `path`. A lock
/// on an inode that was unlinked (or replaced) after the open protects nothing. `Ok(false)` means
/// the identity no longer matches. On non-Unix platforms sidecars are never unlinked, so the
/// identity cannot change and the check is a no-op.
fn lock_verified(file: &std::fs::File, path: &Path) -> std::io::Result<bool> {
    #[cfg(not(unix))]
    let _ = path;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "session lock is held by another process",
        ),
        std::fs::TryLockError::Error(error) => error,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let locked = file.metadata()?;
        Ok(match std::fs::metadata(path) {
            Ok(current) => locked.dev() == current.dev() && locked.ino() == current.ino(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        })
    }
    #[cfg(not(unix))]
    Ok(true)
}

/// Opens (creating if needed) the sidecar lock file and takes a verified exclusive lock on it,
/// retrying once when the sidecar was replaced between open and lock. A second mismatch is
/// reported as `WouldBlock` so callers skip the session.
fn open_retention_lock(session_file: &Path) -> std::io::Result<RetentionLock> {
    let path = retention_lock_path(session_file);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    for _ in 0..2 {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        if lock_verified(&file, &path)? {
            return Ok(RetentionLock { _file: file, path });
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        "session lock file keeps being replaced",
    ))
}

#[derive(Debug)]
struct SessionWriterToken(Arc<Mutex<SessionOwnership>>);

impl crate::session_write_reservation::SessionWriterOwner for SessionWriterToken {
    fn get_session_file(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_file
            .clone()
    }

    fn is_persisted(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .persisted
    }
}

/// Lazily materialized non-header entries shared by every reader until the next mutation of
/// `file_entries`. A clone starts empty so clones never share a stale view.
#[derive(Debug, Default)]
struct EntriesCache(Mutex<Option<Arc<Vec<Value>>>>);

impl Clone for EntriesCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone)]
pub struct SessionManager {
    session_id: String,
    session_file: Option<String>,
    session_dir: String,
    cwd: String,
    persist: bool,
    flushed: bool,
    deferred_migration_hash: Option<String>,
    /// The file `persist_header_now` created in this process; only it may be discarded on close (senpi#3263).
    owned_header_file: Option<String>,
    file_entries: Vec<Value>,
    entries_cache: EntriesCache,
    by_id: HashMap<String, usize>,
    labels_by_id: HashMap<String, String>,
    label_timestamps_by_id: HashMap<String, String>,
    leaf_id: Option<String>,
    session_name_cache: Option<String>,
    archived_cache: bool,
    settled_cache: crate::session_settled::SessionSettled,
    usage_totals: UsageTotals,
    ownership: Arc<Mutex<SessionOwnership>>,
    writer_token: Arc<SessionWriterToken>,
    resident_store: crate::session_resident_store::ResidentStringStore,
    resident_blobs_dir: Arc<Mutex<Option<String>>>,
    mirror_trimmed: bool,
    /// senpi `fullEntryCount`: non-header entries in the full history, kept across mirror trims.
    full_entry_count: usize,
    /// `full_entry_count` at the latest mirror trim: entries before it may be missing from the mirror.
    trimmed_entry_count: usize,
    /// Refuses writes by a presumed-done owner whose fence another process advanced (senpi#3652).
    write_fence: crate::session_write_fence::SessionWriteFence,
    /// Bumped whenever the history is replaced (not on append or mirror trim); keys `reduce_history`'s memo.
    history_generation: u64,
    /// The mirror's last `full_entry_count - verbatim_from_count` entries are the history's own tail, in order.
    verbatim_from_count: usize,
    history_reductions: crate::session_history_reduce::HistoryReductions,
    malformed_move_id_at_load: bool,
    last_write_error: Option<String>,
    /// The session file whose disappearance was reported as unsaved, so a file that stays missing is reported once,
    /// not on every append.
    unsaved_missing_file: Option<String>,
    /// Index in `file_entries` of the earliest entry not yet persisted after a failed flushed append.
    first_unpersisted_entry: Option<usize>,
    /// Set when an append to the flushed file failed and may have left a partial last line.
    tail_may_be_torn: bool,
    /// Why the tail may be torn, for the notice the person gets when it is set aside.
    torn_tail_cause: crate::session_write_recovery::SessionRecoveryCause,
    pending_recoveries: Vec<crate::session_write_recovery::SessionRecovery>,
    recovery_listener: Option<RecoveryListener>,
    /// The persisted base of the last load or rewrite, and how many history entries it holds (R3.C1.1).
    transcript_file: crate::session_transcript_file::TranscriptFile,
    transcript_journal: Option<crate::session_transcript_journal::TranscriptJournal>,
    captures_transcript_base: bool,
}

/// Receives each repair of a session file once (senpi `onRecovery`).
#[derive(Clone)]
pub struct RecoveryListener(
    pub Arc<dyn Fn(&crate::session_write_recovery::SessionRecovery) + Send + Sync>,
);

impl std::fmt::Debug for RecoveryListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecoveryListener")
    }
}

/// senpi `isDisposableEntry`: setup entries, startup bookkeeping and engine lifecycle bookkeeping.
fn is_disposable_entry(entry: &Value) -> bool {
    let kind = entry_type(entry);
    if kind == "custom" {
        return entry.get("startupBookkeeping").and_then(Value::as_bool) == Some(true)
            || matches!(
                entry.get("customType").and_then(Value::as_str),
                Some("session-lifecycle" | "work-custody" | "child-lifecycle")
            );
    }
    matches!(
        kind,
        "session"
            | "model_change"
            | "model_change_rejected"
            | "thinking_level_change"
            | "configuration_update"
            | "label"
    )
}

/// The header another manager wrote at `session_file`, when that line is all the file holds and it names the session of
/// `own` in the same format version; `None` for a file that is missing or empty. Anything else is an error: those entries
/// belong to another writer.
fn written_header(session_file: &str, own: &Value) -> std::io::Result<Option<Value>> {
    // No header is near this long, so more is never read.
    const LIMIT: u64 = 1024 * 1024;
    let mut content = Vec::new();
    match std::fs::File::open(session_file) {
        Ok(file) => file.take(LIMIT).read_to_end(&mut content)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if content.is_empty() {
        return Ok(None);
    }
    let line = content.strip_suffix(b"\n").unwrap_or(&content);
    serde_json::from_slice::<Value>(line)
        .ok()
        .filter(|_| !line.contains(&b'\n'))
        .filter(|header| {
            ["type", "id", "version"]
                .iter()
                .all(|key| header.get(key) == own.get(key))
        })
        .map(Some)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "another writer already saved a session there; its entries were left untouched",
            )
        })
}

fn is_replace_committed(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .and_then(|inner| {
            inner.downcast_ref::<crate::session_file_replace::SessionReplaceCommitted>()
        })
        .is_some()
}

impl SessionManager {
    /// senpi's private constructor up to the session-file step: callers then load a file
    /// (`set_session_file`, which can refuse a corrupt one) or start a new session.
    fn build(cwd: &str, session_dir: &str, persist: bool) -> Self {
        let ownership = Arc::new(Mutex::new(SessionOwnership {
            session_file: None,
            persisted: persist,
            ..Default::default()
        }));
        let writer_token = Arc::new(SessionWriterToken(Arc::clone(&ownership)));
        // Lazily resolved: the session id only exists once the header loads or new_session() runs.
        // Unpersisted sessions disable eviction entirely - dropping strings with no backing would lose them.
        let resident_blobs_dir: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let provider_slot = Arc::clone(&resident_blobs_dir);
        let resident_store = crate::session_resident_store::ResidentStringStore::new(
            crate::session_resident_store::ResidentStringStoreOptions {
                blobs_dir: Some(Arc::new(move || {
                    provider_slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                })),
                ..Default::default()
            },
        );
        let manager = Self {
            last_write_error: None,
            unsaved_missing_file: None,
            first_unpersisted_entry: None,
            tail_may_be_torn: false,
            torn_tail_cause: crate::session_write_recovery::SessionRecoveryCause::Unknown,
            pending_recoveries: Vec::new(),
            recovery_listener: None,
            transcript_file: crate::session_transcript_file::TranscriptFile::default(),
            transcript_journal: None,
            captures_transcript_base: compact_updates_enabled(),
            session_id: String::new(),
            session_file: None,
            session_dir: normalize_path(session_dir, &PathInputOptions::default()),
            cwd: resolve_path(cwd, cwd, &PathInputOptions::default()),
            persist,
            flushed: false,
            deferred_migration_hash: None,
            owned_header_file: None,
            file_entries: Vec::new(),
            entries_cache: EntriesCache::default(),
            by_id: HashMap::new(),
            labels_by_id: HashMap::new(),
            label_timestamps_by_id: HashMap::new(),
            leaf_id: None,
            session_name_cache: None,
            archived_cache: false,
            settled_cache: crate::session_settled::NOT_SETTLED,
            usage_totals: UsageTotals::default(),
            ownership,
            writer_token,
            resident_store,
            resident_blobs_dir,
            mirror_trimmed: false,
            full_entry_count: 0,
            trimmed_entry_count: 0,
            write_fence: crate::session_write_fence::SessionWriteFence::new(),
            history_generation: 0,
            verbatim_from_count: 0,
            history_reductions: crate::session_history_reduce::HistoryReductions::new(),
            malformed_move_id_at_load: false,
        };
        if persist && !manager.session_dir.is_empty() {
            let _ = std::fs::create_dir_all(&manager.session_dir);
        }
        if persist {
            crate::session_write_reservation::register_session_writer(&manager.writer_owner());
        }
        manager
    }

    /// Retain just the release handles, not a copy of the transcript. An import can fail after it
    /// has moved the manager into a replacement runtime and must still retire that writer.
    pub(crate) fn writer_cleanup(&self) -> impl FnOnce() + Send + use<> {
        let owner = self.writer_owner();
        let ownership = Arc::clone(&self.ownership);
        let release_blobs = self.blob_cleanup();
        move || {
            crate::session_write_reservation::unregister_session_writer(&owner);
            let mut ownership = ownership
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ownership.hold = None;
            ownership.retention_lock = None;
            drop(ownership);
            release_blobs();
        }
    }

    pub fn dispose(&mut self) {
        self.transcript_file.reset();
        self.writer_cleanup()();
        // Entries stay readable after disposal (callers audit them for late applies); only the
        // derived materialized view is dropped.
        self.invalidate_entries_cache();
    }

    #[cfg(test)]
    pub(crate) fn has_materialized_view(&self) -> bool {
        self.entries_cache
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    pub fn drop_materialized_cache(&self) {
        *self
            .entries_cache
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub fn park_idle_memory(&mut self) -> bool {
        let parked = self.park_idle_memory_unspilled();
        if parked {
            self.resident_store.spill_resident();
        }
        parked
    }

    /// `park_idle_memory` without its final spill: tokenizes the mirror into the resident store
    /// and leaves the blob writes to the caller, which can run them outside the manager lock.
    pub(crate) fn park_idle_memory_unspilled(&mut self) -> bool {
        if !self.persist
            || !self.flushed
            || self.resident_store.resolved_blobs_dir().is_none()
            || !self
                .session_file
                .as_ref()
                .is_some_and(|path| Path::new(path).exists())
        {
            return false;
        }
        let store = self.resident_store.clone();
        for entry in &mut self.file_entries {
            store.externalize_in_place_with_min(entry, 1024);
        }
        self.invalidate_entries_cache();
        self.file_entries.shrink_to_fit();
        true
    }

    fn writer_owner(&self) -> Arc<dyn crate::session_write_reservation::SessionWriterOwner> {
        self.writer_token.clone() as Arc<dyn crate::session_write_reservation::SessionWriterOwner>
    }

    fn sync_session_file_ownership(&self) {
        self.sync_session_file_hold(false);
    }

    fn sync_session_file_hold(&self, expect_existing: bool) {
        let hold = if self.persist {
            self.session_file
                .as_ref()
                .map(|file| {
                    crate::schedule::runner_lease::hold_session_file(
                        Path::new(file),
                        &self.session_id,
                        &self.cwd,
                        expect_existing,
                    )
                })
                .transpose()
        } else {
            Ok(None)
        };
        let mut ownership = self
            .ownership
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The sidecar needs no existing session file, so a new session is covered from the start.
        // An unchanged session keeps its lock: taking a second one would conflict with it.
        let wanted = self
            .session_file
            .as_deref()
            .filter(|_| self.persist)
            .map(|file| retention_lock_path(Path::new(file)));
        if wanted.as_ref() != ownership.retention_lock.as_ref().map(|lock| &lock.path) {
            ownership.retention_lock = None;
            ownership.retention_lock_error = None;
            if let Some(file) = self.session_file.as_deref().filter(|_| self.persist) {
                match open_retention_lock(Path::new(file)) {
                    Ok(lock) => ownership.retention_lock = Some(Arc::new(lock)),
                    Err(error) => {
                        let message = format!(
                            "Session retention lock unavailable for {file}: {error}; other processes may prune this session"
                        );
                        crate::hidden_stdout_log::append_debug_note(&message);
                        ownership.retention_lock_error = Some(message);
                    }
                }
            }
        }
        ownership.session_file = self.session_file.clone();
        match hold {
            Ok(hold) => {
                ownership.hold = hold;
                ownership.hold_error = None;
            }
            Err(error) => {
                ownership.hold = None;
                ownership.hold_error = Some(error.to_string());
            }
        }
    }

    /// Why this session could not be protected from other processes' retention pruning, if so.
    pub fn retention_lock_error(&self) -> Option<String> {
        self.ownership
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retention_lock_error
            .clone()
    }

    fn check_session_hold(&self) -> Result<(), String> {
        match &self
            .ownership
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hold_error
        {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    fn sync_resident_blobs_dir(&self) {
        *self
            .resident_blobs_dir
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = self.blobs_dir();
    }

    /// Must follow every mutation of `file_entries`: drops the shared materialized view.
    fn invalidate_entries_cache(&mut self) {
        *self
            .entries_cache
            .0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn externalize_file_entries(&mut self) {
        self.invalidate_entries_cache();
        let store = self.resident_store.clone();
        // PERF-DIVERGENCE(senpi session-manager.ts): upstream maps each entry to an externalized copy;
        // this rewrites large strings in place, so loading a session never holds two full histories,
        // and trims the spare capacity parsing leaves in every object and array. Same values.
        for entry in &mut self.file_entries {
            store.externalize_in_place(entry);
            shrink_json_to_fit(entry);
        }
    }

    fn blobs_dir(&self) -> Option<String> {
        if !self.persist || self.session_id.is_empty() {
            return None;
        }
        Some(
            Path::new(&self.session_dir)
                .join("resident-blobs")
                .join(&self.session_id)
                .to_string_lossy()
                .into_owned(),
        )
    }

    fn release_blobs_dir_unless_shared(&self) {
        self.blob_cleanup()();
    }

    fn blob_cleanup(&self) -> impl FnOnce() + Send + use<> {
        let blobs_dir = self.blobs_dir();
        let file = self.session_file.clone();
        let owner = self.writer_owner();
        let store = self.resident_store.clone();
        move || {
            let remove = blobs_dir.filter(|_| {
                !file.as_ref().is_some_and(|path| {
                    crate::session_write_reservation::has_other_live_session_writer(path, &owner)
                })
            });
            // Wait for spills and invalidate older tickets before removing an unshared directory.
            store.release_blobs(remove.as_deref());
        }
    }

    pub fn create(
        cwd: &str,
        session_dir: Option<&str>,
        options: Option<NewSessionOptions>,
    ) -> Self {
        let dir = session_dir
            .map(str::to_owned)
            .unwrap_or_else(|| get_default_session_dir(cwd));
        let mut manager = Self::build(cwd, &dir, true);
        manager.new_session(options);
        manager
    }

    pub fn fork_from(
        source_path: &str,
        target_cwd: &str,
        session_dir: Option<&str>,
        options: Option<NewSessionOptions>,
    ) -> Result<Self, String> {
        let resolved_source_path = resolve_moved_session_path(&resolve_path(
            source_path,
            source_path,
            &PathInputOptions::default(),
        ));
        let resolved_target_cwd = resolve_moved_session_path(&resolve_path(
            target_cwd,
            target_cwd,
            &PathInputOptions::default(),
        ));
        let source_entries = match crate::session_entry_file::read_fork_source(
            &resolved_source_path,
        ) {
            crate::session_entry_file::ForkSource::Empty => {
                return Err(format!(
                    "Cannot fork: source session file is empty or has no readable entries: {resolved_source_path}"
                ));
            }
            crate::session_entry_file::ForkSource::NotASession => {
                return Err(format!(
                    "Cannot fork: source file is not a session file (no entry has a session header or a session entry shape): {resolved_source_path}"
                ));
            }
            crate::session_entry_file::ForkSource::Session(entries)
            | crate::session_entry_file::ForkSource::Headerless(entries) => entries,
        };
        // Validate the id before creating anything (senpi#5930): checked after the folder was created, a
        // trailing-separator id left an empty folder behind.
        if let Some(id) = options.as_ref().and_then(|options| options.id.as_deref()) {
            assert_valid_session_id(id);
        }
        let dir = session_dir
            .map(|session_dir| normalize_path(session_dir, &PathInputOptions::default()))
            .unwrap_or_else(|| get_default_session_dir(&resolved_target_cwd));
        let _ = std::fs::create_dir_all(&dir);
        let new_session_id = options
            .as_ref()
            .and_then(|options| options.id.clone())
            .unwrap_or_else(create_session_id);
        let timestamp = now_iso_millis();
        let file_timestamp = timestamp.replace([':', '.'], "-");
        let new_session_file = Path::new(&dir)
            .join(format!("{file_timestamp}_{new_session_id}.jsonl"))
            .to_string_lossy()
            .into_owned();
        crate::session_write_reservation::reserve_session_write(&new_session_file);
        let fork_hold = crate::schedule::runner_lease::hold_session_file(
            Path::new(&new_session_file),
            &new_session_id,
            &resolved_target_cwd,
            false,
        )
        .map_err(|error| error.to_string())?;
        let last_copied_entry_id = source_entries
            .iter()
            .rev()
            .find(|entry| entry_type(entry) != "session")
            .and_then(|entry| entry.get("id").and_then(Value::as_str));
        let header = json!({
            "type": "session",
            "version": CURRENT_SESSION_VERSION,
            "engineVersion": crate::engine_build_identity::engine_build_identity().text,
            "id": new_session_id,
            "timestamp": timestamp,
            "cwd": resolved_target_cwd,
            "parentSession": resolved_source_path,
            "forkedFromLeafId": last_copied_entry_id,
        });
        let fork_lock = crate::session_file_lock::lock_transcript(&new_session_file)
            .map_err(|error| format!("Cannot fork: {error}"))?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&new_session_file)
            .map_err(|error| format!("Cannot fork: {error}"))?;
        file.write_all(serialize_entry(&header).as_bytes())
            .map_err(|error| error.to_string())?;
        file.write_all(b"\n").map_err(|error| error.to_string())?;
        for entry in &source_entries {
            if entry_type(entry) != "session" {
                file.write_all(serialize_entry(entry).as_bytes())
                    .map_err(|error| error.to_string())?;
                file.write_all(b"\n").map_err(|error| error.to_string())?;
            }
        }
        drop(file);
        drop(fork_lock);
        let manager = Self::open(
            &new_session_file,
            Some(&dir),
            Some(&resolved_target_cwd),
            None,
        );
        drop(fork_hold);
        manager
    }

    /// senpi `SessionManager.open`: fails (rather than panicking) on a non-empty file that does not
    /// parse as a session, with senpi's `Session file is not a valid ... session` message.
    pub fn open(
        path: &str,
        session_dir: Option<&str>,
        cwd_override: Option<&str>,
        options: Option<NewSessionOptions>,
    ) -> Result<Self, String> {
        let process_cwd = std::env::current_dir()
            .map(|cwd| cwd.to_string_lossy().into_owned())
            .unwrap_or_default();
        let resolved_path = resolve_moved_session_path(&resolve_path(
            path,
            &process_cwd,
            &PathInputOptions::default(),
        ));
        crate::session_write_reservation::reserve_session_write(&resolved_path);
        // PERF-DIVERGENCE(senpi session-manager.ts): like upstream's readSessionHeader, open reads only the
        // header for its cwd and hold; set_session_file below is the one full load (the port used to parse
        // the whole file twice). A header past the scan limit falls back to a full read, as upstream does.
        let header = read_session_header(&resolved_path)
            .or_else(|| load_entries_from_file(&resolved_path).into_iter().next());
        let header_cwd = header
            .as_ref()
            .and_then(|header| header.get("cwd"))
            .and_then(Value::as_str)
            .map(resolve_moved_session_path);
        let cwd = cwd_override
            .map(str::to_owned)
            .or(header_cwd)
            .unwrap_or_else(|| process_cwd.clone());
        let opening_hold = if let Some(id) = header
            .as_ref()
            .and_then(|header| header.get("id"))
            .and_then(Value::as_str)
        {
            Some(
                crate::schedule::runner_lease::hold_session_file(
                    Path::new(&resolved_path),
                    id,
                    &cwd,
                    true,
                )
                .map_err(|error| error.to_string())?,
            )
        } else {
            None
        };
        // The final unterminated or torn line is settled by set_session_file, on every append-open path.
        // If no session_dir is provided, derive it from the file's parent directory.
        let dir = match session_dir {
            Some(session_dir) => normalize_path(session_dir, &PathInputOptions::default()),
            None => Path::new(&resolved_path)
                .parent()
                .map(|parent| parent.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        let mut manager = Self::build(&cwd, &dir, true);
        manager.set_session_file(&resolved_path, options)?;
        drop(opening_hold);
        if header.is_some() {
            manager.resident_store.spill_resident();
        }
        // The load's transient parse buffers are free now; hand their pages back instead of keeping
        // them as fragmented heap for the life of the session.
        maho_tool_child::allocator::reclaim_unused_heap();
        Ok(manager)
    }

    /// senpi `continueRecent`: the cwd filter applies only to a custom session dir, and a resumed
    /// session keeps the launch cwd; set_session_file settles its final line like every append-open path (senpi#4295).
    pub fn continue_recent(cwd: &str, session_dir: Option<&str>) -> Result<Self, String> {
        let dir = match session_dir {
            Some(session_dir) => normalize_path(session_dir, &PathInputOptions::default()),
            None => get_default_session_dir(cwd),
        };
        let filter_cwd =
            session_dir.is_some() && dir != get_default_session_dir_path(cwd, &get_agent_dir());
        match find_most_recent_session(&dir, filter_cwd.then_some(cwd)) {
            Some(path) => Self::continue_recent_file(cwd, session_dir, &path),
            None => Ok(Self::create(cwd, Some(&dir), None)),
        }
    }

    /// Opens an already-resolved recent session file with continue_recent launch-cwd semantics,
    /// avoiding a duplicate directory scan when the caller already located the path.
    pub fn continue_recent_file(
        cwd: &str,
        session_dir: Option<&str>,
        path: &str,
    ) -> Result<Self, String> {
        let dir = match session_dir {
            Some(session_dir) => normalize_path(session_dir, &PathInputOptions::default()),
            None => get_default_session_dir(cwd),
        };
        let mut manager = Self::build(cwd, &dir, true);
        manager.set_session_file(path, None)?;
        Ok(manager)
    }

    pub fn in_memory(
        cwd: &str,
        options: Option<NewSessionOptions>,
        entries: Option<Vec<Value>>,
    ) -> Self {
        let mut manager = Self::build(cwd, "", false);
        manager.new_session(options);
        if let Some(entries) = entries
            && !entries.is_empty()
        {
            let header = entries
                .iter()
                .find(|entry| entry_type(entry) == "session")
                .cloned();
            if let Some(header) = header {
                manager.file_entries = entries;
                manager.session_id = header
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                migrate_to_current_version(&mut manager.file_entries);
            } else {
                manager.new_session(None);
                manager.file_entries.extend(entries);
            }
            manager.externalize_file_entries();
            manager.build_index();
        }
        manager
    }

    pub fn reload_from_disk(&mut self) -> Result<(), String> {
        let Some(session_file) = self.session_file.clone() else {
            return Ok(());
        };
        if !Path::new(&session_file).exists() {
            return Ok(());
        }
        // Only whether the file holds a valid session matters here; set_session_file does the one full load.
        if read_session_header(&session_file).is_none()
            && load_entries_from_file(&session_file).is_empty()
        {
            return Ok(());
        }
        self.set_session_file_inner(&session_file, None, false)
    }

    pub fn set_session_file(
        &mut self,
        session_file: &str,
        options: Option<NewSessionOptions>,
    ) -> Result<(), String> {
        self.set_session_file_inner(session_file, options, true)
    }

    /// Rejects a replacement session file that holds no session while it is not empty, the same error a load
    /// of it reports, so the live session goes on writing where it was (senpi#8483).
    fn reject_invalid_switch_candidate(&self, session_file: &str) -> Result<(), String> {
        let Ok(metadata) = std::fs::metadata(session_file) else {
            return Ok(());
        };
        if metadata.is_dir() || metadata.len() == 0 {
            return Ok(());
        }
        if read_session_header(session_file).is_some()
            || !load_entries_from_file(session_file).is_empty()
        {
            return Ok(());
        }
        Err(invalid_session_file(session_file))
    }

    fn set_session_file_inner(
        &mut self,
        session_file: &str,
        options: Option<NewSessionOptions>,
        trim_at_load: bool,
    ) -> Result<(), String> {
        let candidate = resolve_moved_session_path(session_file);
        // senpi#8483: a headerless replacement is rejected before the writer's path, fence or resident history move.
        self.reject_invalid_switch_candidate(&candidate)?;
        self.owned_header_file = None;
        let session_file = candidate.as_str();
        if self.persist {
            let resolved = resolve_path(session_file, session_file, &PathInputOptions::default());
            crate::session_write_reservation::reserve_session_write(&resolved);
            self.write_fence
                .opened(&resolved)
                .map_err(|error| error.to_string())?;
        }
        let resolved_file = resolve_path(session_file, session_file, &PathInputOptions::default());
        let recovery_cause = if self.session_file.as_deref() == Some(resolved_file.as_str())
            && self.tail_may_be_torn
        {
            self.torn_tail_cause
        } else {
            crate::session_write_recovery::SessionRecoveryCause::Unknown
        };
        self.first_unpersisted_entry = None;
        self.tail_may_be_torn = false;
        self.torn_tail_cause = crate::session_write_recovery::SessionRecoveryCause::Unknown;
        self.session_file = Some(resolved_file);
        self.transcript_file.reset();
        self.mirror_trimmed = false;
        self.trimmed_entry_count = 0;
        self.resident_store.clear();
        self.malformed_move_id_at_load = false;
        self.deferred_migration_hash = None;
        let Some(current) = self.session_file.clone() else {
            return Ok(());
        };
        let result = self.load_session_file(&current, options, recovery_cause, trim_at_load);
        if result.is_ok() {
            self.journal_replace();
        }
        result
    }

    fn load_session_file(
        &mut self,
        current: &str,
        options: Option<NewSessionOptions>,
        recovery_cause: crate::session_write_recovery::SessionRecoveryCause,
        trim_at_load: bool,
    ) -> Result<(), String> {
        let current = current.to_owned();
        if Path::new(&current).exists() {
            // This process opens the session for append; a final line torn by an interrupted write is set aside
            // now (senpi#4295: every open path, `-c` included), never from read-only load_entries_from_file callers.
            // Only a file whose header the loader accepts is repaired (senpi#8483): even adding a newline would
            // change a rejected file the caller may still be able to recover.
            if self.persist && read_session_header(&current).is_some() {
                self.settle_final_line(&current, recovery_cause)?;
            }
            self.deferred_migration_hash = None;
            let original_raw_hash = if self.persist && is_legacy_session_file(&current) {
                Some(hash_file_raw_bytes(&current).map_err(|error| {
                    format!("Failed to read legacy session before migration: {error}")
                })?)
            } else {
                None
            };
            // PERF-DIVERGENCE(senpi session-manager.ts): upstream parses every entry, then externalizes the
            // list. Here each entry's large strings move into a staging store as its line is parsed and are
            // handed to the resident store once this session's blob directory is settled, so loading never
            // holds the whole parsed history and leaves far less fragmented heap. Same entries and strings.
            //
            // The threshold matches the idle park's 1 KiB rather than the 32 KiB
            // `externalize_in_place` default: measured on a 131 MiB session, strings below 32 KiB were
            // 82.5 MiB of the 122.7 MiB of string payload (8-32 KiB: 48.2 MiB over 3,160 strings,
            // 1-8 KiB: 34.3 MiB over 10,106), so a 32 KiB floor left most of the payload resident for the
            // whole session. Every string externalized here is one the idle park would externalize, but
            // the park then spills all of them to disk while this only sends what exceeds the store's
            // budget there.
            const LOAD_EXTERNALIZE_MIN_BYTES: usize = 1024;
            let staging = crate::session_resident_store::ResidentStringStore::new(
                crate::session_resident_store::ResidentStringStoreOptions {
                    max_bytes: Some(usize::MAX),
                    blobs_dir: None,
                },
            );
            // senpi `foldAtLoad`: the load sees every entry with its strings once, so the reducers a reader
            // answers synchronously fold here, before the strings become resident tokens.
            let mut folds = crate::session_history_reduce::LoadFolds::create();
            let mut malformed_move_id = false;
            let mut prepare = |entry: &mut Value| {
                folds.add(entry);
                crate::session_move::extension_state::fold_malformed_move_id(
                    &mut malformed_move_id,
                    entry,
                );
                staging.externalize_in_place_with_min(entry, LOAD_EXTERNALIZE_MIN_BYTES);
                shrink_json_to_fit(entry);
            };
            let (entries, identity, loaded) = if self.captures_transcript_base {
                crate::session_entry_file::load_entries_from_file_with_identity_prepared(
                    &current,
                    &mut prepare,
                )
            } else {
                (
                    load_entries_from_file_prepared(&current, &mut prepare),
                    None,
                    None,
                )
            };
            if self.captures_transcript_base && !entries.is_empty() {
                self.transcript_file
                    .capture(identity, Some(&entries), loaded);
            }
            if entries.is_empty() {
                let size = std::fs::metadata(&current)
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                if size > 0 {
                    return Err(invalid_session_file(&current));
                }
                // An empty file carries no identity yet, so a caller-supplied id (or the file name's) still applies.
                self.reset_to_new_session(with_file_name_id(&current, options));
                self.sync_session_file_ownership();
                self.check_session_hold()?;
                self.rewrite_file();
                // No header reached the disk: an append now would leave a headerless file.
                self.flushed = self.last_persistence_error().is_none();
                return Ok(());
            }
            self.file_entries = entries;
            self.malformed_move_id_at_load = malformed_move_id;
            self.invalidate_entries_cache();
            self.session_id = self
                .file_entries
                .iter()
                .find(|entry| entry_type(entry) == "session")
                .and_then(|header| header.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(create_session_id);
            self.sync_session_file_hold(true);
            self.check_session_hold()?;
            self.sync_resident_blobs_dir();
            // Blobs left under this id by a process that is gone are a disposable cache: the JSONL
            // is the authority for every entry, so clearing them bounds the directory to one process lifetime.
            self.release_blobs_dir_unless_shared();
            self.resident_store.absorb(&staging);
            let mut migration_deferred = false;
            if migrate_to_current_version(&mut self.file_entries) {
                #[cfg(test)]
                tests::run_before_migration_recheck_hook();
                if self.persist {
                    let expected = original_raw_hash.ok_or_else(|| {
                        "Failed to fingerprint legacy session before migration".to_owned()
                    })?;
                    match crate::session_file_lock::lock_transcript(&current) {
                        Ok(_lock) => {
                            let on_disk = hash_file_raw_bytes(&current).map_err(|error| {
                                format!("Failed to verify session before migration: {error}")
                            })?;
                            if on_disk != expected {
                                return Err(
                                    "Session changed during migration; reopen it before writing"
                                        .to_owned(),
                                );
                            }
                            self.last_write_error = None;
                            if let Err(error) = self.rewrite_file_locked(&current) {
                                return Err(format!("Failed to rewrite migrated session: {error}"));
                            }
                        }
                        Err(error) if crate::session_file_lock::unavailable(&error) => {
                            self.last_write_error = None;
                            self.deferred_migration_hash = Some(expected);
                            migration_deferred = true;
                        }
                        Err(error) => {
                            return Err(format!("Failed to lock session for migration: {error}"));
                        }
                    }
                }
                // The migration rewrote the entries with their ids and current shape, so the load folds
                // start over on those (senpi foldAtLoad, #571).
                folds = crate::session_history_reduce::LoadFolds::create();
                for entry in &self.file_entries {
                    folds.add(&self.resident_store.materialize_cow(entry));
                }
            }
            self.build_index();
            // Seeded before the trim below relinks the mirror (senpi foldAtLoad, #571).
            folds.seed(
                &self.history_reductions,
                &self.file_entries,
                self.leaf_id.as_deref(),
                self.history_generation,
                self.full_entry_count,
            );
            self.flushed = !migration_deferred;
            // senpi#7762: the history before the latest compaction is only ever read through a
            // whole-history read, so an open folds it into one stub-sized mirror now instead of keeping
            // every pre-compaction entry of a long session resident. The same trim a live compaction
            // applies, applied to the file's own last compaction.
            if trim_at_load && !migration_deferred {
                self.trim_mirror_at_load();
            }
            // A load that keeps the whole mirror (a window the trim refuses, a deferred migration, a
            // reload) still holds every entry the compaction superseded.
            if !self.mirror_trimmed {
                self.pack_superseded_entries();
            }
        } else {
            // A caller-chosen id (or the id the file name carries) is already held in the caller's own
            // records: the file has to answer to it now, or a reopen before the first reply would mint another.
            let created = with_file_name_id(&current, options);
            let explicit_id = created.as_ref().and_then(|options| options.id.clone());
            self.reset_to_new_session(created);
            self.sync_session_file_ownership();
            self.check_session_hold()?;
            if explicit_id.is_some() {
                self.rewrite_file();
                self.flushed = true;
            }
        }
        Ok(())
    }

    /// Packs (`pack_entry`) the loaded entries before the kept window of the latest compaction on
    /// the current branch. No context reads them again while the leaf stays after that window, but
    /// the branch, tree, export and state-restoring readers do, so they are packed, not dropped.
    // PERF-DIVERGENCE(senpi session-manager.ts): upstream keeps every loaded entry as an object;
    // here the entries a compaction superseded are held as JSON text until they are read. Same
    // values.
    fn pack_superseded_entries(&mut self) {
        let context = context_entry_refs(self.resident_path_refs(self.leaf_id.as_deref()));
        if context
            .first()
            .is_none_or(|entry| entry_type(entry) != "compaction")
        {
            return;
        }
        // The earliest context entry, which is the compaction itself when it keeps none, so a file
        // that lists a child before its parent never has a context entry packed.
        let Some(kept_from) = context
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .filter_map(|id| self.by_id.get(id).copied())
            .min()
        else {
            return;
        };
        for entry in &mut self.file_entries[..kept_from] {
            crate::session_resident_store::pack_entry(entry);
        }
    }

    /// Undoes `pack_superseded_entries` before the leaf moves to where packed entries may be context.
    fn unpack_entries(&mut self) {
        self.file_entries
            .iter_mut()
            .for_each(crate::session_resident_store::unpack_entry);
    }

    pub fn new_session(&mut self, options: Option<NewSessionOptions>) -> Option<String> {
        let timestamp = self.reset_to_new_session(options);
        self.owned_header_file = None;
        if self.persist {
            let file_timestamp = timestamp.replace([':', '.'], "-");
            let path = Path::new(&self.session_dir)
                .join(format!("{file_timestamp}_{}.jsonl", self.session_id))
                .to_string_lossy()
                .into_owned();
            crate::session_write_reservation::reserve_session_write(&path);
            self.session_file = Some(path);
        }
        self.sync_session_file_ownership();
        self.journal_replace();
        self.session_file.clone()
    }

    fn reset_to_new_session(&mut self, options: Option<NewSessionOptions>) -> String {
        if let Some(id) = options.as_ref().and_then(|options| options.id.as_deref()) {
            assert_valid_session_id(id);
        }
        // Capture the previous backing before the id changes: clear() below resolves against the
        // new id, so it would otherwise leak the old session's blob directory on disk.
        let previous_blobs_dir = self.resident_store.resolved_blobs_dir();
        self.session_id = options
            .as_ref()
            .and_then(|options| options.id.clone())
            .unwrap_or_else(create_session_id);
        self.sync_resident_blobs_dir();
        let timestamp = now_iso_millis();
        let mut header = Map::new();
        header.insert("type".to_owned(), Value::from("session"));
        header.insert("version".to_owned(), Value::from(CURRENT_SESSION_VERSION));
        header.insert(
            "engineVersion".to_owned(),
            Value::from(
                crate::engine_build_identity::engine_build_identity()
                    .text
                    .clone(),
            ),
        );
        header.insert("id".to_owned(), Value::from(self.session_id.clone()));
        header.insert("timestamp".to_owned(), Value::from(timestamp.clone()));
        header.insert("cwd".to_owned(), Value::from(self.cwd.clone()));
        if let Some(parent_session) = options
            .as_ref()
            .and_then(|options| options.parent_session.clone())
        {
            header.insert("parentSession".to_owned(), Value::from(parent_session));
        }
        if let Some(forked_from_leaf_id) = options
            .as_ref()
            .and_then(|options| options.forked_from_leaf_id.clone())
        {
            header.insert(
                "forkedFromLeafId".to_owned(),
                Value::from(forked_from_leaf_id),
            );
        }
        if let Some(spawned_by) = options
            .as_ref()
            .and_then(|options| options.spawned_by.as_ref())
            && let Ok(val) = serde_json::to_value(spawned_by)
        {
            header.insert("spawnedBy".to_owned(), val);
        }
        self.file_entries = vec![Value::Object(header)];
        self.transcript_file.reset();
        self.history_generation += 1;
        self.verbatim_from_count = 0;
        self.invalidate_entries_cache();
        self.mirror_trimmed = false;
        self.trimmed_entry_count = 0;
        self.full_entry_count = 0;
        self.resident_store.clear();
        self.malformed_move_id_at_load = false;
        if let Some(previous_blobs_dir) = previous_blobs_dir {
            self.resident_store
                .release_blobs(Some(previous_blobs_dir.as_str()));
        }
        self.by_id.clear();
        self.labels_by_id.clear();
        self.label_timestamps_by_id.clear();
        self.leaf_id = None;
        self.session_name_cache = None;
        self.archived_cache = false;
        self.settled_cache = crate::session_settled::NOT_SETTLED;
        self.usage_totals = UsageTotals::default();
        self.flushed = false;
        self.first_unpersisted_entry = None;
        self.deferred_migration_hash = None;
        timestamp
    }

    fn build_index(&mut self) {
        if !self.mirror_trimmed {
            self.verbatim_from_count = 0;
            self.archived_cache = false;
            self.settled_cache = crate::session_settled::NOT_SETTLED;
        }
        self.history_generation += 1;
        self.by_id.clear();
        self.labels_by_id.clear();
        self.label_timestamps_by_id.clear();
        self.leaf_id = None;
        self.session_name_cache = None;
        self.usage_totals = UsageTotals::default();
        // Nothing in the loop reads the mirror, so it is lent to it instead of cloned.
        let entries = std::mem::take(&mut self.file_entries);
        let mut full_entry_count = 0;
        for (order, entry) in entries.iter().enumerate() {
            if entry_type(entry) == "session" {
                continue;
            }
            full_entry_count += 1;
            let Some(id) = entry.get("id").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            self.by_id.insert(id.clone(), order);
            self.leaf_id = Some(id.clone());
            let unpacked = crate::session_resident_store::unpacked_entry(entry);
            self.accumulate_usage(&unpacked);
            if !self.mirror_trimmed {
                self.note_session_flags(&unpacked);
            }
            if entry_type(entry) == "session_info" {
                // A name of 1 KiB or more is a resident-store token at this point; caching the token
                // would show it as the session title and, through the label path below, persist it.
                self.session_name_cache = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|name| self.resident_store.materialize_string(name, None))
                    .map(|name| name.trim().to_owned())
                    .filter(|name| !name.is_empty());
            }
            if entry_type(entry) == "label" {
                let target = entry
                    .get("targetId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                match entry
                    .get("label")
                    .and_then(Value::as_str)
                    .map(|label| self.resident_store.materialize_string(label, None))
                    .filter(|label| !label.is_empty())
                {
                    Some(label) => {
                        self.labels_by_id.insert(target.clone(), label.to_owned());
                        if let Some(timestamp) = entry.get("timestamp").and_then(Value::as_str) {
                            self.label_timestamps_by_id
                                .insert(target, timestamp.to_owned());
                        }
                    }
                    None => {
                        self.labels_by_id.remove(&target);
                        self.label_timestamps_by_id.remove(&target);
                    }
                }
            }
        }
        self.file_entries = entries;
        // A trimmed mirror cannot replace the full-history count.
        if !self.mirror_trimmed {
            self.full_entry_count = full_entry_count;
        }
    }

    fn note_session_flags(&mut self, entry: &Value) {
        if let Some(archived) = crate::session_archived::archived_flag_of(entry, &self.session_id) {
            self.archived_cache = archived;
        }
        if let Some(settled) = crate::session_settled::settled_state_of(entry, &self.session_id) {
            self.settled_cache = settled;
        }
    }

    fn accumulate_usage(&mut self, entry: &Value) {
        if entry_type(entry) != "message" {
            return;
        }
        let Some(message) = entry.get("message") else {
            return;
        };
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            return;
        }
        let Some(usage) = message.get("usage") else {
            return;
        };
        self.usage_totals.input += usage.get("input").and_then(Value::as_i64).unwrap_or(0);
        self.usage_totals.output += usage.get("output").and_then(Value::as_i64).unwrap_or(0);
        self.usage_totals.cache_read += usage.get("cacheRead").and_then(Value::as_i64).unwrap_or(0);
        self.usage_totals.cache_write +=
            usage.get("cacheWrite").and_then(Value::as_i64).unwrap_or(0);
        self.usage_totals.cost += usage
            .get("cost")
            .and_then(|cost| cost.get("total"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if usage
            .get("costUnknown")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            self.usage_totals.cost_unknown = true;
        }
        let cache_read = usage.get("cacheRead").and_then(Value::as_i64).unwrap_or(0);
        let latest_prompt_tokens = usage.get("input").and_then(Value::as_i64).unwrap_or(0)
            + cache_read
            + usage.get("cacheWrite").and_then(Value::as_i64).unwrap_or(0);
        self.usage_totals.latest_cache_hit_rate = (latest_prompt_tokens > 0)
            .then(|| cache_read as f64 / latest_prompt_tokens as f64 * 100.0);
    }

    /// senpi `persistHeaderNow`: a session exposed to other processes needs its id on disk before the first
    /// assistant message would write it; later entries then append at once.
    pub fn persist_header_now(&mut self) -> Result<(), String> {
        if !self.persist || self.session_file.is_none() || self.flushed {
            return Ok(());
        }
        self.first_flush().map_err(|error| error.to_string())
    }

    /// senpi `discardHeaderOnlyFile`: removes the session file when this process created it with
    /// `persist_header_now` and it holds only setup entries (header, model, thinking level,
    /// configuration, labels), `custom` entries their writer marked `startupBookkeeping` and engine
    /// lifecycle bookkeeping (senpi#3864), then returns to buffering so a later entry cannot recreate a
    /// header-less file (senpi#3263). Any message, delivered `custom_message`, session name, other
    /// `custom` entry or usage record keeps the file, and a file opened from disk is never deleted here.
    pub fn discard_header_only_file(&mut self) -> bool {
        let Some(session_file) = self.session_file.clone() else {
            return false;
        };
        if !self.persist
            || !self.flushed
            || self.owned_header_file.as_deref() != Some(&session_file)
        {
            return false;
        }
        if self.mirror_trimmed || !self.file_entries.iter().all(is_disposable_entry) {
            return false;
        }
        let mut expected = String::new();
        for entry in &self.file_entries {
            expected.push_str(&serialize_entry(&self.materialize_for_write(entry)));
            expected.push('\n');
        }
        let Ok(_lock) = crate::session_file_lock::lock_transcript(&session_file) else {
            return false;
        };
        match std::fs::read(&session_file) {
            Ok(actual) if actual == expected.as_bytes() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return false,
        }
        if crate::session_write_reservation::has_other_live_session_writer(
            &session_file,
            &self.writer_owner(),
        ) {
            return false;
        }
        if let Err(error) = std::fs::remove_file(&session_file)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return false;
        }
        self.owned_header_file = None;
        self.flushed = false;
        self.first_unpersisted_entry = None;
        self.transcript_file.reset();
        // Eval output is written before the first message, so a discarded session can have some (senpi#3508).
        crate::session_artifacts::remove_session_artifacts(&session_file);
        true
    }

    /// Writes the buffered entries for the first time. A second manager that opened the minted path may have written it
    /// first (senpi#3904): a file holding just this session's header is taken over, and any other content is left alone,
    /// because writing the buffered entries over it would lose it. Only a file this manager created is its to discard.
    ///
    /// SAFETY-DIVERGENCE(packages/coding-agent/src/core/session-manager.ts): upstream's writers share no lock, so it
    /// appends after the header and checks where its bytes landed. Every writer here takes the transcript lock, which
    /// covers the check and the write.
    fn first_flush(&mut self) -> std::io::Result<()> {
        let Some(session_file) = self.session_file.clone() else {
            return Ok(());
        };
        self.check_session_hold().map_err(std::io::Error::other)?;
        if self.deferred_migration_hash.is_some() {
            // The file this session was opened from; the rewrite compares it with what was read, and marks it flushed.
            self.rewrite_file();
            return match self.last_write_error.take() {
                Some(error) => Err(std::io::Error::other(error)),
                None => {
                    self.flushed = true;
                    Ok(())
                }
            };
        }
        let _lock = crate::session_file_lock::lock_transcript(&session_file)?;
        self.assert_complete_transcript()
            .map_err(std::io::Error::other)?;
        let adopted = written_header(&session_file, &self.file_entries[0])?;
        let created = adopted.is_none();
        if let Some(header) = adopted {
            self.invalidate_entries_cache();
            self.file_entries[0] = header;
        }
        let written = self.rewrite_file_locked(&session_file);
        self.last_write_error = None;
        // When only the directory sync failed, the file is in place.
        self.flushed = written.as_ref().err().is_none_or(is_replace_committed);
        if self.flushed && created {
            self.owned_header_file = Some(session_file);
        }
        written
    }

    /// Whether the current session file still waits for its version migration (senpi#8483). A session branched off it
    /// writes its own file and is not held back.
    fn migration_deferred(&self) -> bool {
        self.deferred_migration_hash.is_some()
    }

    /// senpi `_assertCompleteTranscript` (senpi#8483): a rewrite may only write the whole history. A trimmed
    /// mirror holds the tail only, and an entry set without its header would write a file that reads as a
    /// session and is not.
    fn assert_complete_transcript(&self) -> Result<(), String> {
        if self.mirror_trimmed || self.file_entries.first().map(entry_type) != Some("session") {
            return Err("Cannot rewrite a session from an incomplete transcript".to_owned());
        }
        Ok(())
    }

    fn record_rewrite_failure(&mut self, session_file: &str, message: &str) {
        self.last_write_error = Some(message.to_owned());
        crate::hidden_stdout_log::append_debug_note(&format!(
            "cannot rewrite session {session_file}: {message}"
        ));
    }

    fn rewrite_file(&mut self) {
        if let Err(error) = self.check_session_hold() {
            eprintln!("cannot rewrite session: {error}");
            return;
        }
        if !self.persist {
            return;
        }
        let Some(session_file) = self.session_file.clone() else {
            return;
        };
        let _lock = match crate::session_file_lock::lock_transcript(&session_file) {
            Ok(lock) => lock,
            Err(error) => {
                self.last_write_error = Some(error.to_string());
                return;
            }
        };
        // senpi#8483: a rewrite may only write the whole history. A trimmed mirror holds the tail only, and an
        // entry set without its header would write a file that reads as a session and is not.
        if let Err(error) = self.assert_complete_transcript() {
            self.record_rewrite_failure(&session_file, &error);
            return;
        }
        if let Some(expected) = self.deferred_migration_hash.clone() {
            match hash_file_raw_bytes(&session_file) {
                Ok(on_disk) if on_disk == expected => {}
                Ok(_) => {
                    self.last_write_error = Some(
                        "Session changed during migration; reopen it before writing".to_owned(),
                    );
                    return;
                }
                Err(error) => {
                    self.last_write_error = Some(error.to_string());
                    return;
                }
            }
        }
        self.last_write_error = None;
        match self.rewrite_file_locked(&session_file) {
            Ok(()) => {
                if self.deferred_migration_hash.take().is_some() {
                    self.flushed = true;
                }
            }
            Err(error) if is_replace_committed(&error) => {
                if self.deferred_migration_hash.take().is_some() {
                    self.flushed = true;
                }
            }
            Err(_) => {}
        }
    }

    fn rewrite_file_locked(&mut self, session_file: &str) -> std::io::Result<()> {
        if let Err(error) = self.write_fence.assert_owned(session_file) {
            eprintln!("cannot rewrite session: {error}");
            self.last_write_error = Some(error.to_string());
            return Err(std::io::Error::other(error.to_string()));
        }
        crate::session_write_reservation::reserve_session_write(session_file);
        let mut content = String::new();
        for entry in &self.file_entries {
            // PERF-DIVERGENCE(senpi session-manager.ts): upstream serializes each stored object directly; this borrows entries without resident tokens instead of deep-cloning them through materialize. Serialized text is identical.
            content.push_str(&serialize_entry(&self.materialize_for_write(entry)));
            content.push('\n');
        }
        let mut captured: Option<Option<crate::session_file_identity::FileIdentity>> = None;
        let mut record = |identity: Option<crate::session_file_identity::FileIdentity>| {
            captured = Some(identity)
        };
        let written = crate::session_file_replace::replace_file_atomically(
            Path::new(session_file),
            &[content.as_bytes()],
            if self.captures_transcript_base {
                Some(&mut record as crate::session_file_replace::CaptureIdentity<'_>)
            } else {
                None
            },
        );
        if let Some(identity) = captured {
            self.capture_written_base(identity);
        }
        match written {
            Ok(()) => {
                self.first_unpersisted_entry = None;
                // The file on disk is now the complete serialized history (every line newline-terminated),
                // so a torn tail recorded for the old file no longer describes it.
                self.tail_may_be_torn = false;
                self.torn_tail_cause = crate::session_write_recovery::SessionRecoveryCause::Unknown;
                Ok(())
            }
            Err(error) => {
                // The rename landed and only the directory sync failed: the file on disk is the
                // new one, so the rewrite did not leave an unpersisted tail behind. The error is
                // still reported: durability is not the same thing as a clean write.
                if is_replace_committed(&error) {
                    self.first_unpersisted_entry = None;
                    self.tail_may_be_torn = false;
                    self.torn_tail_cause =
                        crate::session_write_recovery::SessionRecoveryCause::Unknown;
                }
                self.last_write_error = Some(error.to_string());
                crate::hidden_stdout_log::append_debug_note(&format!(
                    "cannot rewrite session {session_file}: {error}"
                ));
                Err(error)
            }
        }
    }

    /// The flushed session file is gone (an outside process removed it, or the directory around it) and an entry is
    /// due. Writes the whole history back from memory, or refuses when memory no longer holds all of it, and tells the
    /// person once either way: the file comes back complete, or the failure is named instead of only logged.
    fn rewrite_vanished_file(&mut self, session_file: &str) -> std::io::Result<()> {
        let result = self.rewrite_history_from_memory(session_file);
        match &result {
            Ok(()) => {
                self.unsaved_missing_file = None;
                // The file is new, so no earlier failed append left a fragment in it.
                self.tail_may_be_torn = false;
                self.report_recovery(
                    crate::session_write_recovery::SessionRecovery::file_missing(
                        session_file,
                        None,
                    ),
                );
            }
            // Every append meets the same missing file until it can be written; the person hears of it once.
            Err(error) if self.unsaved_missing_file.as_deref() != Some(session_file) => {
                self.unsaved_missing_file = Some(session_file.to_owned());
                self.report_recovery(
                    crate::session_write_recovery::SessionRecovery::file_missing(
                        session_file,
                        Some(&error.to_string()),
                    ),
                );
            }
            Err(_) => {}
        }
        result
    }

    fn rewrite_history_from_memory(&mut self, session_file: &str) -> std::io::Result<()> {
        // A trimmed mirror holds only the history after the last compaction; the entries before it lived in the file
        // that is gone. Writing the mirror out would leave a file that reads as the whole session and is not, so refuse.
        if self.mirror_trimmed {
            return Err(std::io::Error::other(
                "only the part of the history after the last compaction is still in memory",
            ));
        }
        // Strings the resident store spilled live in `resident-blobs` beside the session file and went with it; a
        // write would persist their placeholder tokens as the text.
        if self.file_entries.iter().any(|entry| {
            crate::session_resident_store::contains_resident_token(
                &self.materialize_for_write(entry),
            )
        }) {
            return Err(std::io::Error::other(
                "some message contents were kept only in the session directory, which is gone",
            ));
        }
        self.check_session_hold().map_err(std::io::Error::other)?;
        if !self.persist {
            return Ok(());
        }
        self.write_fence
            .assert_owned(session_file)
            .map_err(std::io::Error::other)?;
        if let Some(parent) = Path::new(session_file).parent() {
            std::fs::create_dir_all(parent)?;
        }
        let _lock = crate::session_file_lock::lock_transcript(session_file)?;
        crate::session_write_reservation::reserve_session_write(session_file);
        let mut content = String::new();
        for entry in &self.file_entries {
            content.push_str(&serialize_entry(&self.materialize_for_write(entry)));
            content.push('\n');
        }
        let mut captured: Option<Option<crate::session_file_identity::FileIdentity>> = None;
        let mut record = |identity: Option<crate::session_file_identity::FileIdentity>| {
            captured = Some(identity)
        };
        let written = crate::session_file_replace::create_file_atomically_if_absent(
            Path::new(session_file),
            &[content.as_bytes()],
            if self.captures_transcript_base {
                Some(&mut record as crate::session_file_replace::CaptureIdentity<'_>)
            } else {
                None
            },
        );
        if let Some(identity) = captured {
            self.capture_written_base(identity);
        }
        match written {
            Ok(()) => {
                self.last_write_error = None;
                self.first_unpersisted_entry = None;
                self.tail_may_be_torn = false;
                self.torn_tail_cause = crate::session_write_recovery::SessionRecoveryCause::Unknown;
                Ok(())
            }
            Err(error) => {
                if is_replace_committed(&error) {
                    self.first_unpersisted_entry = None;
                    self.tail_may_be_torn = false;
                    self.torn_tail_cause =
                        crate::session_write_recovery::SessionRecoveryCause::Unknown;
                }
                self.last_write_error = Some(error.to_string());
                Err(error)
            }
        }
    }

    fn persist_entry(&mut self, order: usize) -> std::io::Result<()> {
        self.check_session_hold().map_err(std::io::Error::other)?;
        if !self.persist {
            return Ok(());
        }
        let Some(session_file) = self.session_file.clone() else {
            return Ok(());
        };
        self.write_fence
            .assert_owned(&session_file)
            .map_err(std::io::Error::other)?;
        crate::session_write_reservation::reserve_session_write(&session_file);
        if let Some(expected) = self.deferred_migration_hash.clone() {
            // senpi#8483: the entry stays in memory and the old file stays whole; say why nothing was written.
            let still_deferred = |error: std::io::Error| {
                std::io::Error::new(
                    error.kind(),
                    format!(
                        "Session migration deferred. Restore write access to the session directory before appending: {error}"
                    ),
                )
            };
            let _lock =
                crate::session_file_lock::lock_transcript(&session_file).map_err(still_deferred)?;
            let on_disk = hash_file_raw_bytes(&session_file)?;
            if on_disk != expected {
                return Err(std::io::Error::other(
                    "Session changed during migration; reopen it before writing",
                ));
            }
            self.last_write_error = None;
            match self.rewrite_file_locked(&session_file) {
                Ok(()) => {}
                Err(error) if is_replace_committed(&error) => {
                    self.deferred_migration_hash = None;
                    self.flushed = true;
                    return Err(error);
                }
                Err(error) => return Err(still_deferred(error)),
            }
            self.deferred_migration_hash = None;
            self.flushed = true;
            return Ok(());
        }
        // PERF-DIVERGENCE(senpi session-manager.ts _persist): upstream scans every entry for an assistant message on each append; once flushed both branches below append the line regardless, so this skips the O(n) scan (and the materialize) then. Bytes written are identical.
        if self.flushed {
            let start = self.first_unpersisted_entry.unwrap_or(order).min(order);
            // SAFETY-DIVERGENCE(packages/coding-agent/src/core/session-manager.ts): upstream's appendFileSync recreates a session file that is gone holding only the newest entry (no header, parent ids into lost entries) or throws when its directory is gone, and nothing tells the person; mhc never appends to a vanished file: it writes the whole history back from memory (or refuses when memory no longer holds all of it) and warns once.
            if std::fs::metadata(&session_file)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                let result = self.rewrite_vanished_file(&session_file);
                if result
                    .as_ref()
                    .is_err_and(|error| !is_replace_committed(error))
                {
                    self.first_unpersisted_entry = Some(start);
                }
                return result;
            }
            // Present again: a later disappearance is a new one.
            self.unsaved_missing_file = None;
            let lock = match crate::session_file_lock::lock_transcript(&session_file) {
                Ok(lock) => lock,
                Err(error) => {
                    self.first_unpersisted_entry = Some(start);
                    return Err(error);
                }
            };
            let mut separator = false;
            if self.tail_may_be_torn {
                let repair = match crate::session_write_recovery::truncate_to_last_complete_line(
                    Path::new(&session_file),
                    self.torn_tail_cause,
                ) {
                    Ok(repair) => repair,
                    Err(error) => {
                        self.first_unpersisted_entry = Some(start);
                        return Err(error);
                    }
                };
                self.tail_may_be_torn = false;
                match repair {
                    Some(crate::session_write_recovery::TailRepair::Complete) => separator = true,
                    Some(crate::session_write_recovery::TailRepair::SetAside(recovery)) => {
                        self.report_recovery(recovery)
                    }
                    None => {}
                }
            }
            for index in start..=order {
                let persisted_entry = self.materialize_for_write(&self.file_entries[index]);
                match append_line(&session_file, &persisted_entry, separator) {
                    Ok(()) => {
                        separator = false;
                    }
                    // Removed since the check above: `append_line` never creates the file.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        // The rewrite below takes the same non-reentrant transcript lock itself; release ours first.
                        drop(lock);
                        let result = self.rewrite_vanished_file(&session_file);
                        if result
                            .as_ref()
                            .is_err_and(|error| !is_replace_committed(error))
                        {
                            self.first_unpersisted_entry = Some(index);
                        }
                        return result;
                    }
                    Err(error) => {
                        drop(lock);
                        self.first_unpersisted_entry = Some(index);
                        self.tail_may_be_torn = true;
                        self.torn_tail_cause =
                            crate::session_write_recovery::session_recovery_cause(&error);
                        return Err(error);
                    }
                }
            }
            drop(lock);
            self.first_unpersisted_entry = None;
            return Ok(());
        }
        let durable_lifecycle = {
            let entry = &self.file_entries[order];
            entry_type(entry) == "custom"
                && entry
                    .get("customType")
                    .and_then(Value::as_str)
                    .map(|ct| {
                        matches!(ct, "session-lifecycle" | "work-custody" | "child-lifecycle")
                    })
                    .unwrap_or(false)
        };
        let has_assistant = durable_lifecycle
            || self.file_entries.iter().any(|candidate| {
                entry_type(candidate) == "message"
                    && candidate
                        .get("message")
                        .and_then(|message| message.get("role"))
                        .and_then(Value::as_str)
                        == Some("assistant")
            });
        if has_assistant {
            // Lifecycle bookkeeping can create this file before any conversation; an empty session can still discard it
            // (senpi#3864).
            self.first_flush()?;
        }
        Ok(())
    }

    fn append_entry(&mut self, entry: Value) {
        self.append_entry_owned_by(entry, None);
    }

    fn append_entry_owned_by(
        &mut self,
        entry: Value,
        recovery_owner: Option<&crate::session_recovery_identity::RecoveryCarrier>,
    ) {
        crate::session_move::extension_state::fold_malformed_move_id(
            &mut self.malformed_move_id_at_load,
            &entry,
        );
        // PERF-DIVERGENCE(senpi session-manager.ts): upstream keeps one object per entry; the port deep-cloned each appended entry for externalize, for the push, and again for persist, so this moves the entry through externalize into file_entries and persists from there. Stored and written values are identical.
        let entry = self.resident_store.externalize_owned(entry);
        let id = entry.get("id").and_then(Value::as_str).map(str::to_owned);
        self.invalidate_entries_cache();
        if let Some(id) = id {
            self.by_id.insert(id.clone(), self.file_entries.len());
            self.leaf_id = Some(id);
        }
        self.full_entry_count += 1;
        self.accumulate_usage(&entry);
        self.note_session_flags(&entry);
        if entry_type(&entry) == "session_info" {
            self.session_name_cache = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
        }
        if entry_type(&entry) == "label" {
            let target = entry
                .get("targetId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            match entry
                .get("label")
                .and_then(Value::as_str)
                .filter(|label| !label.is_empty())
            {
                Some(label) => {
                    self.labels_by_id.insert(target.clone(), label.to_owned());
                    if let Some(timestamp) = entry.get("timestamp").and_then(Value::as_str) {
                        self.label_timestamps_by_id
                            .insert(target, timestamp.to_owned());
                    }
                }
                None => {
                    self.labels_by_id.remove(&target);
                    self.label_timestamps_by_id.remove(&target);
                }
            }
        }
        // senpi's appendFileSync throws to the appending caller; the append_* surface here returns
        // the entry rather than a Result, so a failed write is reported instead of dropped.
        self.file_entries.push(entry);
        let order = self.file_entries.len() - 1;
        self.last_write_error = None;
        if let Err(error) = self.persist_entry(order) {
            // A committed replace (`is_replace_committed`) already left this entry on disk: the rewrite
            // path keeps `first_unpersisted_entry` clear for it, so a retry must not write it again.
            if self.flushed
                && self.first_unpersisted_entry.is_none()
                && !is_replace_committed(&error)
            {
                self.first_unpersisted_entry = Some(order);
            }
            self.last_write_error = Some(error.to_string());
            crate::output_guard::maho_write_stderr(&format!(
                "Failed to persist session entry to {}: {error}\n",
                self.session_file.as_deref().unwrap_or_default()
            ));
            return;
        }
        if self.transcript_journal.is_some() {
            let committed = &self.file_entries[self.file_entries.len() - 1];
            let id = committed
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let serialized = serialize_entry(&self.materialize_for_write(committed));
            let persistence = self.transcript_persistence();
            if let Some(journal) = &mut self.transcript_journal {
                journal.record([
                    crate::session_transcript_journal::TranscriptTransition::Append {
                        id,
                        entry: Some(serialized),
                        persistence,
                        owning_message_id: recovery_owner.map(|owner| owner.message_id.clone()),
                        recovery_epoch: recovery_owner.map(|owner| owner.epoch.clone()),
                    },
                ]);
            }
        }
    }

    /// Receives each repair of this session's file once (senpi#4295): a torn tail set aside on open, or the
    /// fragment of a failed append set aside before the next one. Repairs made before a listener exists are
    /// delivered on registration.
    pub fn on_recovery(&mut self, listener: RecoveryListener) {
        for recovery in std::mem::take(&mut self.pending_recoveries) {
            (listener.0)(&recovery);
        }
        self.recovery_listener = Some(listener);
    }

    /// Unregisters the recovery listener (senpi `onRecovery`'s returned disposer).
    pub fn clear_recovery_listener(&mut self) {
        self.recovery_listener = None;
    }

    fn report_recovery(&mut self, recovery: crate::session_write_recovery::SessionRecovery) {
        match &self.recovery_listener {
            Some(listener) => (listener.0)(&recovery),
            None => self.pending_recoveries.push(recovery),
        }
    }

    fn settle_final_line(
        &mut self,
        session_file: &str,
        cause: crate::session_write_recovery::SessionRecoveryCause,
    ) -> Result<(), String> {
        let lock = match crate::session_file_lock::lock_transcript(session_file) {
            Ok(lock) => lock,
            Err(error) if crate::session_file_lock::unavailable(&error) => {
                self.tail_may_be_torn = true;
                self.torn_tail_cause = cause;
                return Ok(());
            }
            Err(error) => return Err(error.to_string()),
        };
        let repair =
            crate::session_entry_file::terminate_final_session_line(Path::new(session_file), cause);
        drop(lock);
        let outcome = match repair {
            Ok(outcome) => outcome,
            Err(error) if crate::session_file_lock::unavailable(&error) => {
                self.tail_may_be_torn = true;
                self.torn_tail_cause = cause;
                return Ok(());
            }
            Err(error) => return Err(error.to_string()),
        };
        match outcome {
            Some(crate::session_entry_file::FinalLineRepair::SetAside(recovery)) => {
                self.report_recovery(recovery)
            }
            Some(crate::session_entry_file::FinalLineRepair::Deferred) => {
                self.tail_may_be_torn = true;
                self.torn_tail_cause = cause;
            }
            None => {}
        }
        Ok(())
    }

    /// The identity of the descriptor that wrote the whole file is the base the written entries form.
    fn capture_written_base(
        &mut self,
        identity: Option<crate::session_file_identity::FileIdentity>,
    ) {
        let Self {
            transcript_file,
            file_entries,
            ..
        } = self;
        transcript_file.capture(identity, Some(file_entries.as_slice()), None);
        let persistence = self.transcript_persistence_with(true);
        let unavailable = self.transcript_file.unavailable;
        if let Some(journal) = &mut self.transcript_journal {
            if let Some(persistence) = persistence {
                journal.record([
                    crate::session_transcript_journal::TranscriptTransition::Persisted {
                        persistence,
                    },
                ]);
            } else if let Some(reason) = unavailable {
                journal.record([
                    crate::session_transcript_journal::TranscriptTransition::Unavailable { reason },
                ]);
            }
        }
    }

    /// Starts journaling committed transcript changes and returns the whole transcript they follow (R3.C1.1).
    pub fn begin_transcript_journal(
        &mut self,
    ) -> Vec<crate::session_transcript_journal::TranscriptTransition> {
        self.transcript_journal =
            Some(crate::session_transcript_journal::TranscriptJournal::default());
        self.transcript_snapshot()
    }

    /// The transcript changes committed since the journal began or was last drained.
    pub fn drain_transcript(
        &mut self,
    ) -> Vec<crate::session_transcript_journal::TranscriptTransition> {
        self.transcript_journal
            .as_mut()
            .map(crate::session_transcript_journal::TranscriptJournal::drain)
            .unwrap_or_default()
    }

    fn journal_replace(&mut self) {
        if self.transcript_journal.is_none() {
            return;
        }
        let snapshot = self.transcript_snapshot();
        if let Some(journal) = &mut self.transcript_journal {
            journal.record(snapshot);
        }
    }

    fn journal_leaf(&mut self) {
        let leaf_id = self.leaf_id.clone();
        if let Some(journal) = &mut self.transcript_journal {
            journal.record([
                crate::session_transcript_journal::TranscriptTransition::Leaf { leaf_id },
            ]);
        }
    }

    fn transcript_snapshot(&self) -> Vec<crate::session_transcript_journal::TranscriptTransition> {
        if let Some(reason) = self.transcript_file.unavailable {
            return vec![
                crate::session_transcript_journal::TranscriptTransition::Unavailable { reason },
            ];
        }
        let base = self.transcript_file.base.clone();
        let len = self.file_entries.len() as i64;
        let unpersisted = if base.is_some() {
            self.full_entry_count as i64 - self.transcript_file.history as i64
        } else {
            len
        };
        let resident = if base.is_some() {
            len - 1
        } else if self.mirror_trimmed {
            -1
        } else {
            len
        };
        let tail = (unpersisted >= 0 && unpersisted <= resident)
            .then(|| &self.file_entries[(len - unpersisted) as usize..]);
        crate::session_transcript_journal::snapshot_transcript(
            base,
            tail,
            self.leaf_id.as_deref(),
            &mut |entry| serialize_entry(&self.materialize_for_write(entry)),
            self.transcript_persistence().as_ref(),
        )
    }

    fn transcript_persistence(
        &self,
    ) -> Option<crate::session_transcript_journal::TranscriptPersistence> {
        self.transcript_persistence_with(self.flushed)
    }

    fn transcript_persistence_with(
        &self,
        flushed: bool,
    ) -> Option<crate::session_transcript_journal::TranscriptPersistence> {
        if !flushed {
            return None;
        }
        Some(crate::session_transcript_journal::TranscriptPersistence {
            file_identity: self.transcript_file.identity.clone()?,
            count: self.full_entry_count + 1,
        })
    }

    pub fn last_persistence_error(&self) -> Option<&str> {
        self.last_write_error.as_deref()
    }

    pub fn take_write_error(&mut self) -> Option<String> {
        self.last_write_error.take()
    }

    pub fn append_entry_raw(&mut self, entry: Value) {
        self.append_entry(entry);
    }

    fn next_entry_id(&self) -> String {
        generate_id(|id| self.by_id.contains_key(id))
    }

    fn base_entry(&self, entry_type_name: &str) -> Map<String, Value> {
        let mut entry = Map::new();
        entry.insert("type".to_owned(), Value::from(entry_type_name));
        entry.insert("id".to_owned(), Value::from(self.next_entry_id()));
        match &self.leaf_id {
            Some(leaf) => entry.insert("parentId".to_owned(), Value::from(leaf.clone())),
            None => entry.insert("parentId".to_owned(), Value::Null),
        };
        entry.insert("timestamp".to_owned(), Value::from(now_iso_millis()));
        entry
    }

    pub fn append_message(&mut self, message: Value) -> Value {
        let mut entry = self.base_entry("message");
        entry.insert("message".to_owned(), message);
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    /// senpi `appendOwnedMessage`: `input_source` is where a user message came from (the `source` its
    /// `input` event reported). It is stored on the entry only, never on the provider message.
    pub fn append_owned_message(
        &mut self,
        message: Value,
        input_source: Option<maho_ext_api::InputSource>,
    ) -> Value {
        self.append_owned_message_with_recovery(message, input_source, None)
    }

    /// `appendOwnedMessage` with its `recoveryOwner`: the journal records the owning message id and
    /// recovery epoch; the record's bytes do not change.
    pub fn append_owned_message_with_recovery(
        &mut self,
        message: Value,
        input_source: Option<maho_ext_api::InputSource>,
        recovery_owner: Option<&crate::session_recovery_identity::RecoveryCarrier>,
    ) -> Value {
        let entry = self.owned_message_entry(message, input_source);
        self.append_entry_owned_by(entry.clone(), recovery_owner);
        entry
    }

    /// MessageEnd needs this entry's identity even when its disk write was refused.
    pub(crate) fn append_owned_message_id(
        &mut self,
        message: Value,
        input_source: Option<maho_ext_api::InputSource>,
        recovery_owner: Option<&crate::session_recovery_identity::RecoveryCarrier>,
    ) -> Option<String> {
        let entry = self.owned_message_entry(message, input_source);
        let id = entry.get("id").and_then(Value::as_str).map(str::to_owned);
        self.append_entry_owned_by(entry, recovery_owner);
        id
    }

    fn owned_message_entry(
        &self,
        message: Value,
        input_source: Option<maho_ext_api::InputSource>,
    ) -> Value {
        let mut entry = self.base_entry("message");
        entry.insert("message".to_owned(), message);
        if let Some(source) = input_source {
            let name = match source {
                maho_ext_api::InputSource::Interactive => "interactive",
                maho_ext_api::InputSource::Rpc => "rpc",
                maho_ext_api::InputSource::Extension => "extension",
                maho_ext_api::InputSource::SessionControl => "session_control",
            };
            entry.insert("inputSource".to_owned(), Value::from(name));
        }
        Value::Object(entry)
    }

    pub fn append_thinking_level_change(
        &mut self,
        thinking_level: &str,
        thinking_selection: Option<Value>,
    ) -> Value {
        self.append_thinking_level_change_with_model(thinking_level, thinking_selection, None)
    }

    pub fn append_thinking_level_change_with_model(
        &mut self,
        thinking_level: &str,
        thinking_selection: Option<Value>,
        model: Option<(&str, &str)>,
    ) -> Value {
        self.append_thinking_level_change_context(thinking_level, thinking_selection, None, model)
    }

    pub fn append_thinking_level_change_with_context(
        &mut self,
        thinking_level: &str,
        thinking_selection: Option<Value>,
        source: Option<&str>,
        model: Option<&maho_ai::types::Model>,
    ) -> Value {
        self.append_thinking_level_change_context(
            thinking_level,
            thinking_selection,
            source,
            model.map(|model| (model.provider.as_str(), model.id.as_str())),
        )
    }

    fn append_thinking_level_change_context(
        &mut self,
        thinking_level: &str,
        thinking_selection: Option<Value>,
        source: Option<&str>,
        model: Option<(&str, &str)>,
    ) -> Value {
        let mut entry = self.base_entry("thinking_level_change");
        if let Some(source) = source {
            entry.insert("source".into(), Value::from(source));
        }
        entry.insert("thinkingLevel".to_owned(), Value::from(thinking_level));
        if let Some(selection) = thinking_selection {
            entry.insert("thinkingSelection".to_owned(), selection);
        }
        if let Some((provider, model_id)) = model {
            entry.insert("provider".to_owned(), Value::from(provider));
            entry.insert("modelId".to_owned(), Value::from(model_id));
        }
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    /// senpi `appendConfigurationUpdate`: a durable Responses configuration update.
    pub fn append_configuration_update(&mut self, effort: &str) -> Value {
        let mut entry = self.base_entry("configuration_update");
        entry.insert("reasoning".to_owned(), json!({ "effort": effort }));
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    /// senpi `appendModelChangeRejected` (#1526): record a refused model switch, which otherwise
    /// leaves no trace because no `model_change` is written. Budget numbers are present only for
    /// the context-budget reason.
    pub fn append_model_change_rejected(
        &mut self,
        provider: &str,
        model_id: &str,
        reason: &str,
        detail: &str,
        budget: Option<Map<String, Value>>,
    ) -> Value {
        let mut entry = self.base_entry("model_change_rejected");
        entry.insert("provider".to_owned(), Value::from(provider));
        entry.insert("modelId".to_owned(), Value::from(model_id));
        entry.insert("reason".to_owned(), Value::from(reason));
        entry.insert("detail".to_owned(), Value::from(detail));
        entry.extend(budget.unwrap_or_default());
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    pub fn append_model_change(
        &mut self,
        provider: &str,
        model_id: &str,
        reason: Option<&str>,
        original: Option<(&str, &str)>,
    ) -> Value {
        let mut entry = self.base_entry("model_change");
        entry.insert("provider".to_owned(), Value::from(provider));
        entry.insert("modelId".to_owned(), Value::from(model_id));
        if let Some(reason) = reason {
            entry.insert("reason".to_owned(), Value::from(reason));
        }
        if let Some((original_provider, original_model_id)) = original {
            entry.insert(
                "originalProvider".to_owned(),
                Value::from(original_provider),
            );
            entry.insert("originalModelId".to_owned(), Value::from(original_model_id));
        }
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    /// senpi `appendCompaction` without a reply language: the append reads no history (senpi#8472), so the entry
    /// records none. A caller that holds the context this compaction replaces uses `append_compaction_with`.
    pub fn append_compaction(
        &mut self,
        summary: &str,
        first_kept_entry_id: &str,
        tokens_before: i64,
        details: Option<Value>,
        usage: Option<Value>,
        from_hook: Option<bool>,
    ) -> Value {
        self.append_compaction_with(
            summary,
            first_kept_entry_id,
            tokens_before,
            CompactionEntryExtras {
                details,
                usage,
                from_hook,
                reply_language: None,
            },
        )
    }

    /// senpi `appendCompaction(..., replyLanguage)`: `extras.reply_language` is what the caller read from the
    /// context this compaction replaces; the entry records it as it was handed in.
    pub fn append_compaction_with(
        &mut self,
        summary: &str,
        first_kept_entry_id: &str,
        tokens_before: i64,
        extras: CompactionEntryExtras,
    ) -> Value {
        let CompactionEntryExtras {
            details,
            usage,
            from_hook,
            reply_language,
        } = extras;
        let mut entry = self.base_entry("compaction");
        entry.insert("summary".to_owned(), Value::from(summary));
        entry.insert(
            "firstKeptEntryId".to_owned(),
            Value::from(first_kept_entry_id),
        );
        entry.insert("tokensBefore".to_owned(), Value::from(tokens_before));
        if let Some(details) = details {
            entry.insert("details".to_owned(), details);
        }
        if let Some(usage) = usage {
            entry.insert("usage".to_owned(), usage);
        }
        if let Some(from_hook) = from_hook {
            entry.insert("fromHook".to_owned(), Value::from(from_hook));
        }
        if let Some(brief) = self.brief_before_kept_window(first_kept_entry_id) {
            entry.insert("firstUserMessage".to_owned(), brief);
        }
        for (field, value) in reply_language.into_iter().flatten() {
            entry.insert(field, value);
        }
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        self.trim_mirror_after_compaction(&entry);
        entry
    }

    pub(crate) fn brief_before_kept_window(&self, first_kept_entry_id: &str) -> Option<Value> {
        let path = self.current_branch();
        let located = crate::session_brief::find_session_brief_in_entries(&path)?;
        if located.holder.get("type").and_then(Value::as_str) == Some("message")
            && !first_kept_entry_id.is_empty()
        {
            let kept_index = path.iter().position(|entry| {
                entry.get("id").and_then(Value::as_str) == Some(first_kept_entry_id)
            });
            let holder_index = path.iter().position(|entry| {
                entry.get("id").and_then(Value::as_str)
                    == located.holder.get("id").and_then(Value::as_str)
            });
            if let (Some(kept), Some(holder)) = (kept_index, holder_index)
                && holder >= kept
            {
                return None;
            }
        }
        let holder = self
            .materialize_refs(std::iter::once(&located.holder))
            .into_iter()
            .next()
            .unwrap_or_else(|| located.holder.clone());
        let brief = if holder.get("type").and_then(Value::as_str) == Some("compaction") {
            holder.get("firstUserMessage").cloned()
        } else if holder.get("type").and_then(Value::as_str) == Some("message") {
            holder.get("message").and_then(|message| {
                (message.get("role").and_then(Value::as_str) == Some("user")).then(|| {
                    json!({
                        "entryId": holder.get("id").and_then(Value::as_str).unwrap_or_default(),
                        "message": message.clone(),
                    })
                })
            })
        } else {
            None
        }?;
        let message = brief.get("message")?.clone();
        Some(json!({
            "entryId": brief.get("entryId").and_then(Value::as_str).unwrap_or_default(),
            "message": self.resident_store.materialize(&message),
        }))
    }

    fn trim_mirror_after_compaction(&mut self, compaction: &Value) {
        // An unflushed mirror or one with pending unpersisted appends holds the only copy of those entries.
        if !self.persist || !self.flushed || self.first_unpersisted_entry.is_some() {
            return;
        }
        let first_kept_entry_id = compaction
            .get("firstKeptEntryId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let compaction_id = compaction
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.trim_mirror_to(first_kept_entry_id.as_deref(), compaction_id.as_deref());
    }

    /// Trims the mirror to the window the active leaf's latest compaction already declared (senpi#7762).
    ///
    /// A load reads the whole file, so without this a reopen of a long session holds every pre-compaction
    /// entry until the next compaction happens. Only the newest compaction on the active leaf's ancestor
    /// chain is honoured: a compaction on an abandoned branch appended later in the file is ignored.
    fn trim_mirror_at_load(&mut self) {
        if !self.persist || !self.flushed || self.mirror_trimmed {
            return;
        }
        let last_compaction = self
            .resident_path_refs(self.leaf_id.as_deref())
            .into_iter()
            .rev()
            .find(|entry| entry_type(entry) == "compaction")
            .cloned();
        let Some(compaction) = last_compaction else {
            return;
        };
        let first_kept_entry_id = compaction
            .get("firstKeptEntryId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let compaction_id = compaction
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.trim_mirror_to(first_kept_entry_id.as_deref(), compaction_id.as_deref());
    }

    /// The one trim both a live compaction and a load apply: the mirror becomes the file header, the
    /// bookkeeping entries retained before the window (re-chained linearly), and the kept window itself.
    /// Within the window, entries whose `parentId` was the boundary parent right before `first_kept_entry_id`
    /// attach to the retained prefix; all other internal tree links stay untouched.
    ///
    /// Conservative fallback (matching `session_loaded_tail::plan_loaded_tail`): if the window does not
    /// resolve, `first_kept_entry_id` is not on the active leaf's branch, or any entry inside the window
    /// points to a dropped pre-window parent other than the boundary parent, the mirror is left whole.
    fn trim_mirror_to(&mut self, first_kept_entry_id: Option<&str>, compaction_id: Option<&str>) {
        // The file of a deferred migration still holds the old version: whole-history reads must keep coming from
        // the migrated mirror (senpi#8483).
        if self.migration_deferred() {
            return;
        }
        let position = |id: Option<&str>| {
            self.file_entries
                .iter()
                .position(|entry| id.is_some() && entry.get("id").and_then(Value::as_str) == id)
        };
        let (Some(first_kept_index), Some(compaction_index)) =
            (position(first_kept_entry_id), position(compaction_id))
        else {
            return;
        };
        if compaction_index < first_kept_index {
            return;
        }
        let branch_ids: std::collections::HashSet<String> = self
            .resident_path_refs(self.leaf_id.as_deref())
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let branch_id_refs: std::collections::HashSet<&str> =
            branch_ids.iter().map(String::as_str).collect();
        let Some(first_kept_id) = first_kept_entry_id else {
            return;
        };
        if !branch_id_refs.contains(first_kept_id) {
            return;
        }
        let boundary_parent: Option<String> = self.file_entries[first_kept_index]
            .get("parentId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let window_ids: std::collections::HashSet<&str> = self.file_entries[first_kept_index..]
            .iter()
            .filter(|entry| entry_type(entry) != "session")
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .collect();
        for entry in &self.file_entries[first_kept_index..] {
            if entry_type(entry) == "session" {
                continue;
            }
            if let Some(parent) = entry.get("parentId").and_then(Value::as_str)
                && Some(parent) != boundary_parent.as_deref()
                && !window_ids.contains(parent)
            {
                return;
            }
        }
        let verbatim_start = self.file_entries.len().saturating_sub(
            self.full_entry_count
                .saturating_sub(self.verbatim_from_count),
        );
        if first_kept_index >= verbatim_start {
            self.verbatim_from_count = self
                .full_entry_count
                .saturating_sub(self.file_entries.len() - first_kept_index);
        }
        let header = self
            .file_entries
            .iter()
            .find(|entry| entry_type(entry) == "session")
            .cloned();
        let mut retained_before: Vec<Value> = crate::session_loaded_tail::retained_before_window(
            &self.file_entries[..first_kept_index],
            &branch_id_refs,
        )
        .into_iter()
        .cloned()
        .collect();
        let mut prefix_tail = Value::Null;
        for entry in &mut retained_before {
            entry["parentId"] = prefix_tail;
            prefix_tail = entry.get("id").cloned().unwrap_or(Value::Null);
        }
        let mut retained = retained_before;
        for mut entry in self.file_entries[first_kept_index..]
            .iter()
            .filter(|entry| entry_type(entry) != "session")
            .cloned()
        {
            if entry.get("parentId").and_then(Value::as_str) == boundary_parent.as_deref() {
                entry["parentId"] = prefix_tail.clone();
            }
            retained.push(entry);
        }
        self.resident_store.spill_resident();
        self.mirror_trimmed = true;
        self.trimmed_entry_count = self.full_entry_count;
        self.file_entries = header.into_iter().chain(retained).collect();
        self.invalidate_entries_cache();
        self.externalize_file_entries();
        // A trim keeps the history; only a replacement of it changes the reduction memo's generation.
        let generation = self.history_generation;
        self.build_index();
        self.history_generation = generation;
    }

    pub fn append_branch_summary(
        &mut self,
        from_id: &str,
        summary: &str,
        details: Option<Value>,
        usage: Option<Value>,
        from_hook: Option<bool>,
    ) -> Value {
        let mut entry = self.base_entry("branch_summary");
        entry.insert("fromId".to_owned(), Value::from(from_id));
        entry.insert("summary".to_owned(), Value::from(summary));
        if let Some(details) = details {
            entry.insert("details".to_owned(), details);
        }
        if let Some(usage) = usage {
            entry.insert("usage".to_owned(), usage);
        }
        if let Some(from_hook) = from_hook {
            entry.insert("fromHook".to_owned(), Value::from(from_hook));
        }
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    pub fn append_custom(&mut self, custom_type: &str, data: Option<Value>) -> Value {
        self.append_custom_marked(custom_type, data, false)
    }

    /// senpi `appendCustomEntry(customType, data, { startupBookkeeping })`: a marked entry does not keep a
    /// conversation-free session's file (senpi#3263).
    pub fn append_custom_marked(
        &mut self,
        custom_type: &str,
        data: Option<Value>,
        startup_bookkeeping: bool,
    ) -> Value {
        let mut entry = self.base_entry("custom");
        entry.insert("customType".to_owned(), Value::from(custom_type));
        if let Some(data) = data {
            entry.insert("data".to_owned(), data);
        }
        if startup_bookkeeping {
            entry.insert("startupBookkeeping".to_owned(), Value::Bool(true));
        }
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    pub fn append_custom_message(
        &mut self,
        custom_type: &str,
        content: Value,
        display: bool,
        details: Option<Value>,
    ) -> Value {
        self.append_custom_message_with_recovery(custom_type, content, display, details, None)
    }

    /// `appendCustomMessageEntry` with its `recoveryOwner` (journal only; record bytes unchanged).
    pub fn append_custom_message_with_recovery(
        &mut self,
        custom_type: &str,
        content: Value,
        display: bool,
        details: Option<Value>,
        recovery_owner: Option<&crate::session_recovery_identity::RecoveryCarrier>,
    ) -> Value {
        let mut entry = self.base_entry("custom_message");
        entry.insert("customType".to_owned(), Value::from(custom_type));
        entry.insert("content".to_owned(), content);
        entry.insert("display".to_owned(), Value::from(display));
        if let Some(details) = details {
            entry.insert("details".to_owned(), details);
        }
        let entry = Value::Object(entry);
        // Ticket consumption can append at message_start, before message_end sees the existing entry.
        let _persist = (custom_type
            == crate::extensions::session_control_types::SESSION_CONTROL_DELIVERY_TYPE)
            .then(|| {
                crate::delivery_timing::begin_delivery_phase(
                    crate::delivery_timing::DeliveryPhase::Persist,
                )
            })
            .flatten();
        self.append_entry_owned_by(entry.clone(), recovery_owner);
        entry
    }

    pub fn append_label(&mut self, target_id: &str, label: Option<&str>) -> Result<Value, String> {
        if !self.by_id.contains_key(target_id) {
            return Err(format!("Entry {target_id} not found"));
        }
        let mut entry = self.base_entry("label");
        entry.insert("targetId".to_owned(), Value::from(target_id));
        match label {
            Some(label) => entry.insert("label".to_owned(), Value::from(label)),
            None => entry.insert("label".to_owned(), Value::Null),
        };
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        Ok(entry)
    }

    pub fn append_session_info(&mut self, name: Option<&str>) -> Value {
        let mut entry = self.base_entry("session_info");
        if let Some(name) = name {
            let sanitized: String = name
                .split(['\r', '\n'])
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            entry.insert("name".to_owned(), Value::from(sanitized.trim()));
        }
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// senpi `getEntryCount`: the maintained non-header entry count without loading or
    /// materializing history.
    pub fn get_entry_count(&self) -> usize {
        self.full_entry_count
    }

    /// Returns the last appended resident entry's timestamp without loading history.
    pub fn last_entry_timestamp(&self) -> Option<&Value> {
        let last = self.file_entries.last()?;
        if entry_type(last) == "session" {
            return None;
        }
        last.get("timestamp")
    }

    pub fn session_dir(&self) -> &str {
        &self.session_dir
    }

    pub fn uses_default_session_dir(&self) -> bool {
        self.session_dir == get_default_session_dir_path(&self.cwd, &get_agent_dir())
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn session_file(&self) -> Option<&str> {
        self.session_file.as_deref()
    }

    pub fn malformed_move_id_at_load(&self) -> bool {
        self.malformed_move_id_at_load
    }

    pub fn is_persisted(&self) -> bool {
        self.persist
    }

    /// Give an unclaimed in-memory session its first file without rebuilding or changing its identity.
    pub fn enable_persistence(&mut self) -> std::io::Result<()> {
        if self.persist {
            return Ok(());
        }
        let invalid = |message: &str| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, message.to_owned())
        };
        let header = self
            .file_entries
            .first()
            .filter(|entry| entry_type(entry) == "session");
        let Some(header_id) = header
            .and_then(|header| header.get("id"))
            .and_then(Value::as_str)
            .filter(|id| *id == self.session_id)
        else {
            return Err(invalid(
                "Cannot persist a session without a matching header",
            ));
        };
        if !is_valid_session_id(header_id) {
            return Err(invalid("Cannot persist an invalid session id"));
        }
        let Some(stamp) = header
            .and_then(|header| header.get("timestamp"))
            .and_then(Value::as_str)
            .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).ok())
        else {
            return Err(invalid("Cannot persist an invalid session timestamp"));
        };
        let stamp = stamp
            .with_timezone(&chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            .replace([':', '.'], "-");
        let dir = get_default_session_dir_path(&self.cwd, &get_agent_dir());
        let candidate = Path::new(&dir).join(format!("{stamp}_{}.jsonl", self.session_id));
        if candidate.parent() != Some(Path::new(&dir)) {
            return Err(invalid("Invalid session file location"));
        }
        std::fs::create_dir_all(&dir)?;
        let path = candidate.to_string_lossy().into_owned();
        crate::session_write_reservation::reserve_session_write(&path);
        self.session_dir = dir;
        self.session_file = Some(path);
        self.persist = true;
        self.writer_token
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .persisted = true;
        crate::session_write_reservation::register_session_writer(&self.writer_owner());
        self.sync_session_file_ownership();
        Ok(())
    }

    pub fn is_flushed(&self) -> bool {
        self.flushed
    }

    pub fn leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    pub fn usage_totals(&self) -> &UsageTotals {
        &self.usage_totals
    }

    pub fn extension_usage_totals(&self) -> Value {
        let totals = self.usage_totals();
        serde_json::json!({
            "input": totals.input,
            "output": totals.output,
            "cacheRead": totals.cache_read,
            "cacheWrite": totals.cache_write,
            "cost": totals.cost,
            "latestCacheHitRate": totals.latest_cache_hit_rate,
        })
    }

    /// Exposes the resident store for out-of-band string lifecycles such as the agent's runtime
    /// message state (tokenized while idle, hydrated per turn).
    pub fn resident_store(&self) -> &crate::session_resident_store::ResidentStringStore {
        &self.resident_store
    }

    /// Brings strings whose blob is gone back into the resident store, from the session file: it is the authority
    /// for every string the store ever spilled (senpi#1631). Reads the file once, however many strings are missing,
    /// and resolves the ids it does not hold.
    pub fn restore_resident_strings(
        &self,
        ids: &HashSet<String>,
    ) -> std::io::Result<HashSet<String>> {
        restore_resident_strings_from_file(self.session_file.as_deref(), &self.resident_store, ids)
    }

    pub fn resident_store_stats(&self) -> crate::session_resident_store::ResidentStoreStats {
        self.resident_store.stats()
    }

    /// The mirror's size for the memory report: entries it holds and ids its index maps to them (senpi
    /// `getIndexFigures`).
    pub fn index_figures(
        &self,
    ) -> crate::memory_report::memory_report_registry::SessionIndexFigures {
        crate::memory_report::memory_report_registry::SessionIndexFigures {
            file_entries: self.file_entries.len(),
            indexed_entries: self.by_id.len(),
        }
    }

    fn load_full_history_entries(&self) -> Vec<Value> {
        match &self.session_file {
            Some(session_file) => load_entries_from_file(session_file),
            None => self.file_entries.clone(),
        }
    }

    /// Materializes an entry for a write, recovering from the JSONL when the store no longer holds a
    /// string: the resident store is a bounded cache and `release_blobs_dir_unless_shared` may have
    /// dropped its directory, and a write that fell back to the token would persist it as the text.
    /// Borrows the entry unchanged when it holds no token, which is the common case.
    fn materialize_for_write<'a>(&self, entry: &'a Value) -> Cow<'a, Value> {
        let Cow::Owned(materialized) = self.resident_store.materialize_cow(entry) else {
            return Cow::Borrowed(entry);
        };
        if !crate::session_resident_store::contains_resident_token(&materialized) {
            return Cow::Owned(materialized);
        }
        let missing = std::cell::Cell::new(false);
        let recovered = self.resident_store.materialize_with(
            &materialized,
            Some(&|_| {
                missing.set(true);
                None
            }),
        );
        if missing.get() {
            return Cow::Owned(self.materialize_entry(entry));
        }
        Cow::Owned(recovered)
    }

    fn materialize_entry(&self, entry: &Value) -> Value {
        let missing = std::cell::Cell::new(false);
        let materialized = self.resident_store.materialize_with(
            entry,
            Some(&|_| {
                missing.set(true);
                None
            }),
        );
        // The resident store is a bounded cache; the JSONL stays authoritative for an evicted blob.
        if missing.get()
            && let Some(session_file) = &self.session_file
        {
            let id = entry.get("id");
            if let Some(persisted) = find_persisted_entry(session_file, |candidate| {
                id.is_some() && candidate.get("id") == id
            }) {
                return persisted;
            }
        }
        materialized
    }

    /// The resident mirror's entries, materialized; after a compaction trim this is the bounded
    /// post-compaction view rather than the full history.
    /// Materialized once per mutation and shared by `get_tree` calls, which borrow the same `Arc`.
    fn compact_entries(&self) -> Arc<Vec<Value>> {
        let mut cache = self
            .entries_cache
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cache.as_ref() {
            return Arc::clone(cached);
        }
        let entries = self
            .file_entries
            .iter()
            .filter(|entry| entry_type(entry) != "session");
        let materialized = Arc::new(
            crate::session_entry_materializer::materialize_session_entries(
                entries,
                &self.resident_store,
                || self.load_full_history_entries(),
                |_| {},
            ),
        );
        *cache = Some(Arc::clone(&materialized));
        materialized
    }

    pub fn header(&self) -> Option<Value> {
        self.file_entries
            .iter()
            .find(|entry| entry_type(entry) == "session")
            .map(|header| self.resident_store.materialize(header))
    }

    /// The entries appended after the first `skip` of the full history, materialized from the
    /// resident tail. `None` when `skip` exceeds the history or the tail no longer holds every
    /// entry after it (a compaction trim dropped some), so callers fall back to `entries()`.
    pub fn entries_after(&self, skip: usize) -> Option<Vec<Value>> {
        Some(
            self.resident_entries_after(skip)?
                .into_iter()
                .map(|entry| self.materialize_entry(entry))
                .collect(),
        )
    }

    /// `entries_after(skip)` before materialization: the resident entries it would materialize.
    fn resident_entries_after(&self, skip: usize) -> Option<Vec<&Value>> {
        if self.mirror_trimmed && skip < self.trimmed_entry_count {
            return None;
        }
        let count = self.full_entry_count.checked_sub(skip)?;
        let mut resident: Vec<&Value> = self
            .file_entries
            .iter()
            .filter(|entry| entry_type(entry) != "session")
            .collect();
        let start = resident.len().checked_sub(count)?;
        Some(resident.split_off(start))
    }

    /// Folds the whole history (every branch, append order, like `entries()`) without keeping a
    /// full-history view (senpi#2537): the history is read once per load, later calls fold only the
    /// entries appended since. See `HistoryReducer` for the reducer contract.
    pub fn reduce_history<S: Clone + Send + 'static>(
        &self,
        reducer: &'static crate::session_history_reduce::HistoryReducer<S>,
    ) -> S {
        self.history_reductions
            .reduce(reducer, &ManagerHistory(self))
    }

    /// Folds the path from the root to `branch`, including entries before the latest compaction,
    /// leaving `reduce_history`'s append-order memo and materialized cache untouched. An unknown
    /// id yields the initial state.
    pub fn reduce_history_branch<S: Clone + Send + 'static>(
        &self,
        reducer: &'static crate::session_history_reduce::HistoryReducer<S>,
        branch: &str,
    ) -> S {
        self.history_reductions
            .reduce_branch(reducer, branch, &ManagerHistory(self))
    }

    /// `reduce_history` for a fold the caller keys itself (senpi#7600): an extension-side `'static` reducer is
    /// addressed by its own address, and its state lives in this session for as long as the history does.
    pub(crate) fn reduce_history_keyed<S: Clone + Send + 'static>(
        &self,
        key: usize,
        initial: fn() -> S,
        add: fn(&mut S, &Value),
    ) -> S {
        self.history_reductions
            .reduce_keyed(key, initial, add, &ManagerHistory(self))
    }

    /// `reduce_history_keyed` along the branch to `tip` (senpi `reduceHistory(reducer, { branch })`):
    /// the branch state folded at the initial load answers when the branch is unchanged, and a verbatim
    /// tail chain extends it; any other tip folds its path.
    pub(crate) fn reduce_branch_history_keyed<S: Clone + Send + 'static>(
        &self,
        key: usize,
        tip: &str,
        initial: fn() -> S,
        add: fn(&mut S, &Value),
    ) -> S {
        self.history_reductions.reduce_branch_keyed(
            key,
            initial,
            add,
            tip,
            self.history_generation,
            self.full_entry_count,
            |from| self.appended_since(from),
            |tip: &str, visit: &mut dyn FnMut(&Value)| self.visit_branch_entries(tip, visit),
        )
    }

    fn visit_branch_entries(&self, tip: &str, visit: &mut dyn FnMut(&Value)) {
        let mut by_id: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
        self.for_each_entry(&|_| true, &mut |entry| {
            if let Some(id) = entry.get("id").and_then(Value::as_str) {
                by_id.insert(id.to_owned(), entry);
            }
        });
        let mut path: Vec<&Value> = Vec::new();
        let mut visited = std::collections::HashSet::new();
        let mut current = Some(tip.to_owned());
        while let Some(id) = current {
            if !visited.insert(id.clone()) {
                break;
            }
            let Some(entry) = by_id.get(&id) else {
                break;
            };
            current = entry
                .get("parentId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            path.push(entry);
        }
        for entry in path.into_iter().rev() {
            visit(entry);
        }
    }

    fn appended_since(&self, count: usize) -> Option<Vec<Value>> {
        if count < self.verbatim_from_count {
            return None;
        }
        let wanted = self.full_entry_count.checked_sub(count)?;
        let missing = std::cell::Cell::new(false);
        let mut appended = Vec::new();
        for entry in self.file_entries.iter().rev() {
            if appended.len() >= wanted || entry_type(entry) == "session" {
                break;
            }
            appended.push(self.resident_store.materialize_with(
                entry,
                Some(&|_| {
                    missing.set(true);
                    None
                }),
            ));
        }
        if missing.get() || appended.len() < wanted {
            return None;
        }
        appended.reverse();
        Some(appended)
    }

    /// The entries of `entries()` that `keep` accepts, in the same order, each materialized only for
    /// its own visit, so a scan never holds a copy of the whole history. `keep` sees the resident
    /// form, where strings of 32 KiB and more are tokens, and so may be the objects and arrays of an
    /// entry before the latest compaction (`pack_entry`): it must read only short identifying fields
    /// (`type`, `customType`, `id`, `message.role`).
    pub fn for_each_entry(&self, keep: &dyn Fn(&Value) -> bool, visit: &mut dyn FnMut(Value)) {
        if self.mirror_trimmed
            && let Some(session_file) = &self.session_file
        {
            visit_persisted_entries(session_file, &mut |entry| {
                if entry_type(&entry) != "session" && keep(&entry) {
                    visit(self.resident_store.materialize(&entry));
                }
                ControlFlow::Continue(())
            });
            return;
        }
        for entry in &self.file_entries {
            if entry_type(entry) != "session" && keep(entry) {
                visit(self.materialize_entry(entry));
            }
        }
    }

    /// Whether any entry of `entries()` matches, read in order and stopped at the first match, never materializing
    /// the history (senpi#7967): `matches` sees the resident form and must read only short identifying fields.
    pub fn any_entry(&self, matches: &dyn Fn(&Value) -> bool) -> bool {
        if self.mirror_trimmed
            && let Some(session_file) = &self.session_file
        {
            let mut found = false;
            visit_persisted_entries(session_file, &mut |entry| {
                if entry_type(&entry) != "session" && matches(&entry) {
                    found = true;
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            });
            // The resident entries appended after the trim are `entries()`'s own tail: `file_entries` holds
            // value-equal copies of the persisted prefix, then that tail.
            if !found
                && let Some(tail) = self
                    .file_entries
                    .get(self.trimmed_entry_count.saturating_sub(1) + 1..)
            {
                found = tail
                    .iter()
                    .any(|entry| entry_type(entry) != "session" && matches(entry));
            }
            return found;
        }
        self.file_entries
            .iter()
            .any(|entry| entry_type(entry) != "session" && matches(entry))
    }

    /// The entries of `entries()` whose `type` is one of `kinds`, in order. Bookkeeping readers
    /// (custom records, delivered notices) get them without materializing the rest of the history.
    pub fn entries_of_types(&self, kinds: &[&str]) -> Vec<Value> {
        let mut entries = Vec::new();
        self.for_each_entry(&|entry| kinds.contains(&entry_type(entry)), &mut |entry| {
            entries.push(entry)
        });
        entries
    }

    pub fn entries(&self) -> Vec<Value> {
        if self.mirror_trimmed && self.session_file.is_some() {
            let mut entries = Vec::with_capacity(self.full_entry_count);
            self.for_each_entry(&|_| true, &mut |entry| entries.push(entry));
            return entries;
        }
        // PERF-DIVERGENCE(senpi session-manager.ts): upstream copies a list of shared entry objects;
        // the port filled the shared materialized view and cloned it, leaving a second full history
        // resident until the next append. The caller gets the only copy.
        self.materialize_refs(
            self.file_entries
                .iter()
                .filter(|entry| entry_type(entry) != "session"),
        )
    }

    /// The last `count` entries of `entries()`, in the same order (senpi#8731 `entries({ tail })`): a recent-entries
    /// poll materializes only those. The resident tail answers when it holds every one of them; a range that
    /// crosses a mirror trim reads the history from the file but materializes only its suffix.
    pub fn entries_tail(&self, count: usize) -> Vec<Value> {
        if let Some(tail) = self.entries_after(self.full_entry_count.saturating_sub(count)) {
            return tail;
        }
        if self.mirror_trimmed
            && let Some(session_file) = &self.session_file
        {
            let mut suffix = std::collections::VecDeque::new();
            visit_persisted_entries(session_file, &mut |entry| {
                if entry_type(&entry) != "session" {
                    suffix.push_back(entry);
                    if suffix.len() > count {
                        suffix.pop_front();
                    }
                }
                ControlFlow::Continue(())
            });
            return suffix
                .iter()
                .map(|entry| self.resident_store.materialize(entry))
                .collect();
        }
        let resident: Vec<&Value> = self
            .file_entries
            .iter()
            .filter(|entry| entry_type(entry) != "session")
            .collect();
        let start = resident.len().saturating_sub(count);
        self.materialize_refs(resident.into_iter().skip(start))
    }

    /// Visits the same entries as `entries()`, in the same order, without materializing them:
    /// resident entries keep their spilled-string tokens. For readers that never look at large
    /// string content (types, roles, usage), so a footer refresh does not rehydrate the history.
    pub fn visit_history_unmaterialized(&self, visit: &mut dyn FnMut(&Value)) {
        self.visit_history_fields(None, visit);
    }

    /// `visit_history_unmaterialized` for a visitor that reads only short scalar fields (`type`,
    /// `customType`, `message.role`, ...) and the message fields named in `fields`: any other object
    /// or array may still be a packed token, so old entries are not parsed again for it. `None`
    /// restores every field.
    pub fn visit_history_fields(&self, fields: Option<&[&str]>, visit: &mut dyn FnMut(&Value)) {
        if self.mirror_trimmed
            && let Some(session_file) = &self.session_file
        {
            visit_persisted_entries(session_file, &mut |entry| {
                if entry_type(&entry) != "session" {
                    visit(&entry);
                }
                ControlFlow::Continue(())
            });
            return;
        }
        for entry in &self.file_entries {
            if entry_type(entry) != "session" {
                let entry = match fields {
                    Some(fields) => {
                        crate::session_resident_store::with_unpacked_fields(entry, fields)
                    }
                    None => crate::session_resident_store::unpacked_entry(entry),
                };
                visit(&entry);
            }
        }
    }

    /// Whether `entries()` holds a `custom` entry of `custom_type`, read from the unmaterialized
    /// entries (`type` and `customType` are short fields), so the history is not copied.
    pub fn has_custom_entry(&self, custom_type: &str) -> bool {
        let mut found = false;
        self.visit_history_fields(Some(&[]), &mut |entry| {
            found = found
                || (entry_type(entry) == "custom"
                    && entry.get("customType").and_then(Value::as_str) == Some(custom_type));
        });
        found
    }

    /// `pick` of the `data` of the newest `custom` entry of `custom_type` (all branches, append
    /// order) for which `pick` returns `Some`, as the scan of `entries_of_types(&["custom"])`
    /// newest-first. An untrimmed mirror is the whole history. A trimmed mirror keeps only the
    /// newest marker per kind on the leaf path before the window
    /// (`session_loaded_tail::retained_before_window`), so only its verbatim tail
    /// (`full_entry_count - verbatim_from_count` entries) is searched; a miss falls back to the
    /// file scan. Only candidates are materialized.
    pub fn find_latest_custom_data(
        &self,
        custom_type: &str,
        pick: &mut maho_ext_api::CustomDataPick<'_>,
    ) -> Option<Value> {
        let trimmed = self.mirror_trimmed && self.session_file.is_some();
        let resident = self
            .file_entries
            .iter()
            .rev()
            .filter(|entry| entry_type(entry) != "session");
        let searched = if trimmed {
            self.full_entry_count
                .saturating_sub(self.verbatim_from_count)
        } else {
            usize::MAX
        };
        for entry in resident.take(searched) {
            if entry_type(entry) != "custom" {
                continue;
            }
            let Some(stored) = entry.get("customType") else {
                continue;
            };
            // A spilled type is compared on its materialized text below.
            if !crate::session_resident_store::contains_resident_token(stored)
                && stored.as_str() != Some(custom_type)
            {
                continue;
            }
            let entry = self.materialize_entry(entry);
            if entry.get("customType").and_then(Value::as_str) != Some(custom_type) {
                continue;
            }
            let Some(data) = entry.get("data") else {
                continue;
            };
            if let Some(found) = pick(data) {
                return Some(found);
            }
        }
        if !trimmed {
            return None;
        }
        self.entries_of_types(&["custom"])
            .into_iter()
            .rev()
            .filter(|entry| entry.get("customType").and_then(Value::as_str) == Some(custom_type))
            .find_map(|entry| {
                let data = entry.get("data")?.clone();
                pick(&data)
            })
    }

    /// Index-only presence check: unlike `entry`, it never materializes the stored JSON.
    pub fn contains_entry(&self, id: &str) -> bool {
        self.by_id.contains_key(id)
    }

    pub fn entry(&self, id: &str) -> Option<Value> {
        if let Some(entry) = self
            .by_id
            .get(id)
            .and_then(|order| self.file_entries.get(*order))
        {
            return Some(self.materialize_entry(entry));
        }
        if self.mirror_trimmed
            && let Some(session_file) = &self.session_file
        {
            return find_persisted_entry(session_file, |candidate| {
                candidate.get("id").and_then(Value::as_str) == Some(id)
            })
            .map(|persisted| self.resident_store.materialize(&persisted));
        }
        None
    }

    pub fn leaf_entry(&self) -> Option<Value> {
        self.leaf_id.as_deref().and_then(|id| self.entry(id))
    }

    /// senpi `getChildren`: direct children of an entry.
    pub fn children(&self, parent_id: &str) -> Vec<Value> {
        self.file_entries
            .iter()
            .filter(|entry| {
                entry_type(entry) != "session"
                    && entry.get("parentId").and_then(Value::as_str) == Some(parent_id)
            })
            .map(|entry| crate::session_resident_store::unpacked_entry(entry).into_owned())
            .collect()
    }

    /// senpi `getMessageEntryPosition`: the append position of the persisted entry carrying this exact
    /// message. Native messages are values, so the runtime identity map becomes the latest entry whose
    /// materialized message equals `message`.
    pub fn message_entry_position(&self, message: &Value) -> Option<(String, usize)> {
        self.file_entries
            .iter()
            .enumerate()
            .rev()
            .find_map(|(order, entry)| {
                if entry_type(entry) != "message" {
                    return None;
                }
                // Cheap identity prefilter before materializing resident strings.
                if entry
                    .get("message")
                    .and_then(|stored| stored.get("timestamp"))
                    != message.get("timestamp")
                {
                    return None;
                }
                let materialized = self.materialize_entry(entry);
                (materialized.get("message") == Some(message))
                    .then(|| {
                        materialized
                            .get("id")
                            .and_then(Value::as_str)
                            .map(|id| (id.to_owned(), order))
                    })
                    .flatten()
            })
    }

    /// senpi `getEntryOrder`: the runtime/file append position of an entry.
    pub fn entry_order(&self, entry_id: &str) -> Option<usize> {
        self.by_id.get(entry_id).copied()
    }

    pub fn has_context_messages(&self) -> bool {
        self.has_branch_entry(|entry| match entry_type(entry) {
            "message" | "custom_message" | "compaction" => true,
            "branch_summary" => entry
                .get("summary")
                .and_then(Value::as_str)
                .is_some_and(|summary| !summary.is_empty()),
            _ => false,
        })
    }

    /// `has_context_messages` widened to every entry `session_entry_to_context_messages` projects
    /// a message for: a `configuration_update` entry (from [`Self::append_configuration_update`])
    /// emits a `configurationUpdate` context message, so a branch holding only one of those still
    /// carries context. Callers that must agree with `!current_context().messages.is_empty()`
    /// use this to get that answer without materializing the branch.
    pub fn has_context_messages_for_switch(&self) -> bool {
        self.has_branch_entry(|entry| match entry_type(entry) {
            "message" | "custom_message" | "compaction" | "configuration_update" => true,
            "branch_summary" => entry
                .get("summary")
                .and_then(Value::as_str)
                .is_some_and(|summary| !summary.is_empty()),
            _ => false,
        })
    }

    pub fn has_thinking_level_changes(&self) -> bool {
        self.has_branch_entry(|entry| entry_type(entry) == "thinking_level_change")
    }

    pub fn count_compactions(&self) -> usize {
        self.file_entries
            .iter()
            .filter(|entry| entry_type(entry) == "compaction")
            .count()
    }

    fn has_branch_entry(&self, predicate: impl Fn(&Value) -> bool) -> bool {
        self.resident_ancestors(self.leaf_entry_ref())
            .any(predicate)
    }

    /// The resident entry indexed for the current leaf.
    fn leaf_entry_ref(&self) -> Option<&Value> {
        self.leaf_id
            .as_deref()
            .and_then(|id| self.by_id.get(id))
            .and_then(|order| self.file_entries.get(*order))
    }

    /// `start` and its ancestors, newest-first, following `parentId` through `by_id`. Stops at the
    /// first revisited id, as `resident_path_refs` and `session_path_refs` do, so a `parentId`
    /// cycle (duplicate ids, where `by_id` keeps the later entry) ends the walk instead of looping
    /// forever under the session-manager lock.
    fn resident_ancestors<'a>(
        &'a self,
        start: Option<&'a Value>,
    ) -> impl Iterator<Item = &'a Value> + 'a {
        let mut visited = std::collections::HashSet::new();
        let mut current = start;
        std::iter::from_fn(move || {
            let entry = current.take()?;
            if let Some(id) = entry.get("id").and_then(Value::as_str)
                && !visited.insert(id)
            {
                return None;
            }
            current = entry
                .get("parentId")
                .and_then(Value::as_str)
                .and_then(|parent| self.by_id.get(parent))
                .and_then(|order| self.file_entries.get(*order));
            Some(entry)
        })
    }

    /// Id of the entry nearest the current leaf whose `type` is `kind` (and, when `role` is given,
    /// whose `message.role` matches), walking resident entries by reference via `parentId` the
    /// way `current_branch()` does, without materializing anything: `type`, `id`, `parentId` and
    /// `role` are short strings that are never externalized.
    pub fn latest_branch_entry_id_by_type(&self, kind: &str, role: Option<&str>) -> Option<String> {
        self.resident_ancestors(self.leaf_entry_ref())
            .find(|entry| {
                entry_type(entry) == kind
                    && role.is_none_or(|role| {
                        entry
                            .get("message")
                            .and_then(|message| message.get("role"))
                            .and_then(Value::as_str)
                            == Some(role)
                    })
            })
            .and_then(|entry| entry.get("id").and_then(Value::as_str).map(str::to_owned))
    }

    /// `latest_branch_entry_id_by_type`, falling back to the materialized `current_branch()` when
    /// the leaf is not indexed (a trimmed mirror), so the result always equals
    /// `current_branch().iter().rev().find(..)`.
    pub fn latest_current_branch_entry_id(&self, kind: &str, role: Option<&str>) -> Option<String> {
        let leaf = self.leaf_id.as_deref()?;
        if self.entry_order(leaf).is_none() {
            return self
                .current_branch()
                .into_iter()
                .rev()
                .find(|entry| {
                    entry["type"] == kind
                        && role.is_none_or(|role| entry["message"]["role"] == role)
                })
                .and_then(|entry| entry["id"].as_str().map(str::to_owned));
        }
        self.latest_branch_entry_id_by_type(kind, role)
    }

    /// The newest entry of `current_branch()` whose `type` is `kind`, materializing only that
    /// entry: the walk of `latest_current_branch_entry_id`, with the same fallback to the
    /// materialized branch when the leaf is not indexed.
    pub fn latest_current_branch_entry_of_type(&self, kind: &str) -> Option<Value> {
        let leaf = self.leaf_id.as_deref()?;
        if self.entry_order(leaf).is_none() {
            return self
                .current_branch()
                .into_iter()
                .rev()
                .find(|entry| entry["type"] == kind);
        }
        self.resident_ancestors(self.leaf_entry_ref())
            .find(|entry| entry_type(entry) == kind)
            .map(|entry| self.materialize_entry(entry))
    }

    /// Whether `current_branch()` holds an entry whose `id` (read as a string, `""` when absent)
    /// is `id`: the ext-api `has_entry` default, which compares `get_branch()` ids, without
    /// materializing the branch. Walks from the leaf by reference (`id` is never externalized)
    /// and falls back to the materialized branch when the leaf is not indexed.
    // PERF-DIVERGENCE(senpi session-manager.ts getBranch): upstream filters its in-memory branch;
    // the default `has_entry` copied and materialized the whole branch on each pending-reduction
    // `message_end`.
    pub fn current_branch_has_entry(&self, id: &str) -> bool {
        let matches = |entry: &Value| entry["id"].as_str().unwrap_or_default() == id;
        let mut found = false;
        if self.walk_current_branch_from_leaf(&mut |entry| {
            found = matches(entry);
            found
        }) {
            return found;
        }
        self.current_branch().iter().any(matches)
    }

    /// Walks the current branch newest-first, by reference via `parentId` exactly as
    /// `latest_branch_entry_id_by_type` and `current_branch_tail` do, materializing nothing, until
    /// `stop` returns `true` for a resident entry. Returns `false` without visiting anything when
    /// the leaf is set but not indexed (a trimmed mirror): `current_branch()` then comes from the
    /// full history and the caller must read that instead. A null leaf is an empty branch.
    pub fn walk_current_branch_from_leaf(&self, stop: &mut dyn FnMut(&Value) -> bool) -> bool {
        let Some(leaf) = self.leaf_id.as_deref() else {
            return true;
        };
        let Some(order) = self.entry_order(leaf) else {
            return false;
        };
        for entry in self.resident_ancestors(self.file_entries.get(order)) {
            if stop(&crate::session_resident_store::unpacked_entry(entry)) {
                break;
            }
        }
        true
    }

    /// A resident entry visited by `walk_current_branch_from_leaf`, materialized exactly as
    /// `current_branch_tail` materializes it (recovered from the JSONL when a string is gone).
    pub fn materialize_branch_entry(&self, entry: &Value) -> Value {
        self.materialize_entry(entry)
    }

    /// The newest suffix of `current_branch()` plus the TRUE branch length, without materializing
    /// the whole branch: walks resident entries by reference from the leaf via `parentId`,
    /// materializing only the suffix. The suffix holds at least `min_entries` entries (or the whole
    /// branch) and extends further back until `satisfied` (called on each materialized entry,
    /// newest-first) has returned `true` once; a predicate that never returns `true` covers the
    /// whole branch. Falls back to the materialized branch when the leaf
    /// is not indexed, so the result always equals the matching suffix of `current_branch()`.
    pub fn current_branch_tail(
        &self,
        min_entries: usize,
        satisfied: &mut dyn FnMut(&Value) -> bool,
    ) -> (usize, Vec<Value>) {
        let Some(leaf) = self.leaf_id.as_deref() else {
            return (0, Vec::new());
        };
        let Some(order) = self.entry_order(leaf) else {
            let mut branch = self.current_branch();
            let len = branch.len();
            let mut start = len;
            let mut done = false;
            while start > 0 && (len - start < min_entries || !done) {
                start -= 1;
                if !done {
                    done = satisfied(&branch[start]);
                }
            }
            return (len, branch.split_off(start));
        };
        let mut tail = Vec::new();
        let mut len = 0;
        let mut done = false;
        for entry in self.resident_ancestors(self.file_entries.get(order)) {
            len += 1;
            if tail.len() < min_entries || !done {
                let materialized = self.materialize_entry(entry);
                if !done {
                    done = satisfied(&materialized);
                }
                tail.push(materialized);
            }
        }
        tail.reverse();
        (len, tail)
    }

    /// The entries of `current_branch_tail(0, ..)` that `keep` accepts, where the walk stops at the
    /// newest kept entry for which `satisfied` (called on each kept entry's `data` newest-first)
    /// returns `true`, or covers the whole branch when none does. `keep` runs on the resident form,
    /// so entries it rejects are never materialized.
    pub fn current_branch_tail_where(
        &self,
        keep: &dyn Fn(&Value) -> bool,
        satisfied: &mut dyn FnMut(&Value) -> bool,
    ) -> Vec<Value> {
        let Some(leaf) = self.leaf_id.as_deref() else {
            return Vec::new();
        };
        if self.entry_order(leaf).is_none() {
            let (_, tail) =
                self.current_branch_tail(0, &mut |entry| keep(entry) && satisfied(entry));
            return tail.into_iter().filter(|entry| keep(entry)).collect();
        }
        let mut tail = Vec::new();
        for entry in self.resident_path_refs(Some(leaf)).into_iter().rev() {
            // Callers read block fields in `keep` too, so it never sees the packed form.
            let entry = crate::session_resident_store::unpacked_entry(entry);
            if !keep(&entry) {
                continue;
            }
            let materialized = self.materialize_entry(&entry);
            let done = satisfied(&materialized);
            tail.push(materialized);
            if done {
                break;
            }
        }
        tail.reverse();
        tail
    }

    /// The entries of `current_branch()` that `keep` accepts, newest first, each materialized only
    /// for its own visit, until `visit` breaks. `keep` sees the resident form, as in
    /// `for_each_entry`.
    pub fn for_each_current_branch_entry_rev(
        &self,
        keep: &dyn Fn(&Value) -> bool,
        visit: &mut dyn FnMut(Value) -> ControlFlow<()>,
    ) {
        let Some(leaf) = self.leaf_id.as_deref() else {
            return;
        };
        if self.entry_order(leaf).is_none() {
            for entry in self.current_branch().into_iter().rev() {
                if keep(&entry) && visit(entry).is_break() {
                    return;
                }
            }
            return;
        }
        for entry in self.resident_path_refs(Some(leaf)).into_iter().rev() {
            if keep(entry) && visit(self.materialize_entry(entry)).is_break() {
                return;
            }
        }
    }

    pub fn label(&self, id: &str) -> Option<&str> {
        self.labels_by_id.get(id).map(String::as_str)
    }

    pub fn label_timestamp(&self, id: &str) -> Option<&str> {
        self.label_timestamps_by_id.get(id).map(String::as_str)
    }

    pub fn session_name(&self) -> Option<&str> {
        self.session_name_cache.as_deref()
    }

    pub fn is_archived(&self) -> bool {
        self.archived_cache
    }

    pub fn set_archived(&mut self, archived: bool) -> Value {
        crate::session_archived::set_session_archived(self, archived)
    }

    pub fn get_settled(&self) -> crate::session_settled::SessionSettled {
        self.settled_cache.clone()
    }

    pub fn set_settled(&mut self, state: &crate::session_settled::SessionSettled) -> Value {
        crate::session_settled::set_session_settled(self, state)
    }

    pub fn operating_state(&self, held: bool) -> crate::session_settled::SessionOperatingState {
        crate::session_settled::resolve_session_operating_state(
            self.archived_cache,
            self.settled_cache.settled,
            held,
        )
    }

    pub fn fork_provenance(&self) -> Option<maho_ext_api::ForkProvenance> {
        let header = self.header()?;
        let parent_session = header
            .get("parentSession")
            .and_then(Value::as_str)?
            .to_owned();
        if let Some(leaf_val) = header.get("forkedFromLeafId") {
            let inherited_through_entry_id = leaf_val.as_str().map(str::to_owned);
            return Some(maho_ext_api::ForkProvenance {
                parent_session,
                inherited_through_entry_id,
            });
        }
        // Old forks without the field: treat as fork only if parentSession is set and the parent
        // session file is readable; boundary = last entry id present in both; else no seeding.
        let resolved_parent = resolve_moved_session_path(&resolve_path(
            &parent_session,
            &parent_session,
            &PathInputOptions::default(),
        ));
        if !Path::new(&resolved_parent).exists() {
            return None;
        }
        let parent_entries = load_entries_from_file(&resolved_parent);
        if parent_entries.is_empty()
            || !parent_entries
                .iter()
                .any(|entry| entry_type(entry) == "session")
        {
            return None;
        }
        let parent_ids: std::collections::HashSet<&str> = parent_entries
            .iter()
            .filter(|e| entry_type(e) != "session")
            .filter_map(|e| e.get("id").and_then(Value::as_str))
            .collect();
        if parent_ids.is_empty() {
            return None;
        }
        let boundary = self.entries().iter().rev().find_map(|e| {
            let id = e.get("id").and_then(Value::as_str)?;
            if parent_ids.contains(id) {
                Some(id.to_owned())
            } else {
                None
            }
        })?;
        Some(maho_ext_api::ForkProvenance {
            parent_session,
            inherited_through_entry_id: Some(boundary),
        })
    }

    pub fn branch(&self, leaf_id: Option<&str>) -> Vec<Value> {
        if let Some(id) = leaf_id
            && !self.by_id.contains_key(id)
            && self.mirror_trimmed
            && self.session_file.is_some()
        {
            return build_session_path(&self.entries(), leaf_id);
        }
        self.materialize_refs(self.resident_path_refs(leaf_id))
    }

    /// senpi `getFullBranch(leafId)`: the root-to-`leaf_id` path over the whole persisted history,
    /// following each entry's own `parentId`. `branch` walks the resident mirror, which a
    /// compaction trim cuts to the latest window with `parentId` rewritten, so a fork read there
    /// would drop every earlier entry. Empty when `leaf_id` is in neither.
    pub fn full_branch(&self, leaf_id: &str) -> Vec<Value> {
        if !(self.mirror_trimmed && self.session_file.is_some()) {
            if !self.by_id.contains_key(leaf_id) {
                return Vec::new();
            }
            return self.branch(Some(leaf_id));
        }
        let entries = self.entries();
        if !entries
            .iter()
            .any(|entry| entry.get("id").and_then(Value::as_str) == Some(leaf_id))
        {
            return Vec::new();
        }
        build_session_path(&entries, Some(leaf_id))
    }

    /// The entries of `current_branch()` whose `type` is one of `kinds`, in branch order, materializing
    /// only those: the same result as filtering `current_branch()`, without building the shared
    /// materialized view of the whole history.
    pub fn current_branch_of_types(&self, kinds: &[&str]) -> Vec<Value> {
        if self.leaf_id.is_none() {
            return Vec::new();
        }
        self.materialize_refs(
            self.resident_path_refs(self.leaf_id.as_deref())
                .into_iter()
                .filter(|entry| kinds.contains(&entry_type(entry))),
        )
    }

    /// The entries of `branch(None)` after the one whose id is `after_id` (the whole path when
    /// `None`) whose `type` is one of `kinds`, in branch order; `None` when `after_id` is not on
    /// that path. Walks the resident path by reference and materializes only the returned entries.
    pub fn latest_branch_after_of_types(
        &self,
        after_id: Option<&str>,
        kinds: &[&str],
    ) -> Option<Vec<Value>> {
        let path = self.resident_path_refs(None);
        let position = |path: &[&Value], id: &str| {
            path.iter()
                .position(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
        };
        let start = match after_id {
            None => 0,
            Some(id) => match position(&path[..], id) {
                Some(index) => index + 1,
                // Not on the walked path: answer from `branch(None)` itself, so a trimmed mirror
                // or an index that disagrees with it can never hide an entry it would return.
                None => {
                    let branch = self.branch(None);
                    let refs: Vec<&Value> = branch.iter().collect();
                    let start = position(&refs[..], id)? + 1;
                    return Some(
                        branch
                            .into_iter()
                            .skip(start)
                            .filter(|entry| kinds.contains(&entry_type(entry)))
                            .collect(),
                    );
                }
            },
        };
        Some(
            self.materialize_refs(
                path[start..]
                    .iter()
                    .copied()
                    .filter(|entry| kinds.contains(&entry_type(entry))),
            ),
        )
    }

    /// `session_path_refs` over the resident mirror (header excluded), walked through `by_id`.
    // PERF-DIVERGENCE(senpi session-manager.ts): upstream walks its byId map of entry objects; the port
    // used to materialize (and cache) every resident entry first. Walking the resident entries by
    // reference reads only id/parentId, so callers materialize just the entries they return.
    fn resident_path_refs(&self, leaf_id: Option<&str>) -> Vec<&Value> {
        let lookup = |id: &str| {
            self.by_id
                .get(id)
                .and_then(|order| self.file_entries.get(*order))
        };
        let last = || {
            self.file_entries
                .iter()
                .rev()
                .find(|entry| entry_type(entry) != "session")
        };
        let mut leaf = match leaf_id {
            None => last(),
            Some("") => return Vec::new(),
            Some(id) => lookup(id).or_else(last),
        };
        let mut path = Vec::new();
        let mut visited = std::collections::HashSet::new();
        while let Some(current) = leaf {
            if let Some(id) = current.get("id").and_then(Value::as_str)
                && !visited.insert(id)
            {
                break;
            }
            path.push(current);
            leaf = current
                .get("parentId")
                .and_then(Value::as_str)
                .and_then(lookup);
        }
        path.reverse();
        path
    }

    /// Materializes resident entries, repairing any whose evicted strings are gone from the JSONL.
    fn materialize_refs<'a>(&self, refs: impl IntoIterator<Item = &'a Value>) -> Vec<Value> {
        crate::session_entry_materializer::materialize_session_entries(
            refs,
            &self.resident_store,
            || self.load_full_history_entries(),
            |_| {},
        )
    }

    /// senpi `getBranch()` with no argument: the path to the current leaf. A null leaf (after
    /// `reset_leaf`) is empty rather than the path of the last-appended entry.
    /// Visits every entry on the current branch in root-to-leaf order without materializing
    /// spilled string payloads.
    pub fn visit_branch_unmaterialized(&self, visit: &mut dyn FnMut(&Value)) {
        let Some(leaf_id) = self.leaf_id.as_deref() else {
            return;
        };
        for entry in self.resident_path_refs(Some(leaf_id)) {
            visit(&crate::session_resident_store::unpacked_entry(entry));
        }
    }

    pub fn current_branch(&self) -> Vec<Value> {
        match self.leaf_id.as_deref() {
            Some(id) => self.branch(Some(id)),
            None => Vec::new(),
        }
    }

    /// The context entries a transcript replay renders, visited unmaterialized in order, each with
    /// a materializer that returns that entry exactly as the materialized selection holds it.
    /// While the resident mirror holds every entry (`entries_after(0)` is `Some`) the selection is
    /// `current_context_entries()`; otherwise it is `build_context_entries(&entries(), leaf_id())`
    /// over the full on-disk history. The selection reads only `type`, `id`, `parentId` and
    /// `firstKeptEntryId`, which are never externalized, so selecting on the resident entries
    /// picks the same entries.
    // PERF-DIVERGENCE(senpi interactive-mode.ts renderSessionEntries): upstream reads its in-memory
    // context entries; the port used to materialize (and clone) every one of them, and to
    // materialize the whole resident history only to test `entries_after(0)`.
    pub fn visit_replay_context_entries<F>(&self, visit: &mut F)
    where
        F: FnMut(&Value, &dyn Fn(&Value) -> Value) + ?Sized,
    {
        if self.resident_entries_after(0).is_some() {
            let materialize =
                |entry: &Value| self.materialize_refs(std::iter::once(entry)).remove(0);
            let path = self.resident_path_refs(Some(self.leaf_id.as_deref().unwrap_or_default()));
            for entry in context_entry_refs(path) {
                visit(entry, &materialize);
            }
            return;
        }
        if self.mirror_trimmed && self.session_file.is_some() {
            let all: Vec<Value> = self
                .load_full_history_entries()
                .into_iter()
                .filter(|entry| entry_type(entry) != "session")
                .collect();
            let materialize = |entry: &Value| self.resident_store.materialize(entry);
            for entry in context_entry_refs(session_path_refs(&all, self.leaf_id.as_deref())) {
                visit(entry, &materialize);
            }
            return;
        }
        let materialized = |entry: &Value| entry.clone();
        for entry in build_context_entries(&self.entries(), self.leaf_id.as_deref()) {
            visit(&entry, &materialized);
        }
    }

    /// senpi `buildContextEntries()`: compaction-aware entries from the current leaf.
    pub fn current_context_entries(&self) -> Vec<Value> {
        self.context_entries(Some(self.leaf_id.as_deref().unwrap_or_default()))
    }

    /// senpi `buildSessionContext()`: the LLM context from the current leaf (empty when null).
    pub fn current_context(&self) -> SessionContext {
        self.build_context(Some(self.leaf_id.as_deref().unwrap_or_default()))
    }

    /// `current_context().messages` before materialization: the same entries of the same resident
    /// path projected as they are held, resident tokens included. Materializing a returned message
    /// with the resident store gives the message `current_context()` builds, because the
    /// projection only copies the strings it reads into the message. `None` when the path holds an
    /// `omit-unsafe-v1` checkpoint, whose retained-message repair rewrites message content.
    // PERF-DIVERGENCE(senpi session-manager.ts): upstream builds the whole context; the admission
    // estimate reads text only from its trailing and image-bearing messages, so it hydrates those.
    pub fn current_context_messages_unmaterialized(&self) -> Option<Vec<Cow<'_, Value>>> {
        let path = self.resident_path_refs(Some(self.leaf_id.as_deref().unwrap_or_default()));
        if path
            .iter()
            .any(|entry| is_retained_message_checkpoint(entry))
        {
            return None;
        }
        Some(
            project_session_path(path, |selected| {
                selected.into_iter().map(Cow::Borrowed).collect()
            })
            .into_iter()
            .map(|(_, message)| message)
            .collect(),
        )
    }

    /// `current_context().model`: the same settings scan over the same resident path, without
    /// building (and materializing) the context messages.
    // PERF-DIVERGENCE(senpi session-manager.ts): upstream reads `buildSessionContext().model`; the model
    // settings scan reads only short fields, so this walks the path by reference and materializes nothing.
    pub fn current_context_model(&self) -> Option<(String, String)> {
        get_session_context_settings(
            &self.resident_path_refs(Some(self.leaf_id.as_deref().unwrap_or_default())),
        )
        .model
    }

    pub fn context_entries(&self, leaf_id: Option<&str>) -> Vec<Value> {
        self.materialize_refs(context_entry_refs(self.resident_path_refs(leaf_id)))
    }

    pub fn build_context(&self, leaf_id: Option<&str>) -> SessionContext {
        build_session_context_from_path(self.resident_path_refs(leaf_id), |selected| {
            self.materialize_refs(selected)
                .into_iter()
                .map(Cow::Owned)
                .collect()
        })
    }

    /// senpi `branch(branchFromId)` (a `None` target is `resetLeaf()`): move the leaf so the
    /// next append starts a new branch. An id unknown to the mirror triggers one reload from disk
    /// and is an error when still missing.
    pub fn set_leaf(&mut self, leaf_id: Option<&str>) -> Result<(), String> {
        let Some(id) = leaf_id else {
            self.reset_leaf();
            return Ok(());
        };
        if !self.by_id.contains_key(id) && self.session_file.is_some() {
            self.reload_from_disk()?;
        }
        if !self.by_id.contains_key(id) {
            return Err(format!("Entry {id} not found"));
        }
        self.unpack_entries();
        self.leaf_id = Some(id.to_owned());
        self.journal_leaf();
        Ok(())
    }

    /// senpi `resetLeaf`: the next append creates a new root entry (parentId = null).
    pub fn reset_leaf(&mut self) {
        self.leaf_id = None;
        self.journal_leaf();
    }

    /// senpi `branchWithSummary`: move the leaf to `branch_from_id` (None = root) and append a
    /// branch_summary there whose `fromId` is the abandoned leaf (or "root").
    pub fn branch_with_summary(
        &mut self,
        branch_from_id: Option<&str>,
        summary: &str,
        details: Option<Value>,
        usage: Option<Value>,
        from_hook: Option<bool>,
    ) -> Result<Value, String> {
        if let Some(id) = branch_from_id
            && !self.by_id.contains_key(id)
        {
            return Err(format!("Entry {id} not found"));
        }
        let from_id = self.leaf_id.clone().unwrap_or_else(|| "root".to_owned());
        self.unpack_entries();
        self.leaf_id = branch_from_id.map(str::to_owned);
        Ok(self.append_branch_summary(&from_id, summary, details, usage, from_hook))
    }

    /// senpi `createBranchedSession`: replace this manager's session with a new one holding only
    /// the root-to-`leaf_id` path. Label entries are dropped from the path (re-chaining the
    /// retained entries and any compaction `firstKeptEntryId` that pointed at one) and the
    /// resolved labels are re-appended at the tail. Returns the new session file when persisting.
    pub fn create_branched_session(&mut self, leaf_id: &str) -> Result<Option<String>, String> {
        let previous_session_file = self.session_file.clone();
        let path = self.full_branch(leaf_id);
        if path.is_empty() {
            return Err(format!("Entry {leaf_id} not found"));
        }
        self.transcript_file.reset();
        let mut path_without_labels: Vec<Value> = Vec::new();
        let mut replacement_by_label_id: HashMap<String, String> = HashMap::new();
        let mut pending_label_ids: Vec<String> = Vec::new();
        let mut path_parent_id = Value::Null;
        for mut entry in path {
            let id = entry
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if entry_type(&entry) == "label" {
                pending_label_ids.push(id);
                continue;
            }
            for label_id in pending_label_ids.drain(..) {
                replacement_by_label_id.insert(label_id, id.clone());
            }
            entry["parentId"] = path_parent_id;
            if entry_type(&entry) == "compaction"
                && let Some(replacement) = entry
                    .get("firstKeptEntryId")
                    .and_then(Value::as_str)
                    .and_then(|first_kept| replacement_by_label_id.get(first_kept))
            {
                entry["firstKeptEntryId"] = Value::from(replacement.clone());
            }
            path_parent_id = Value::from(id);
            path_without_labels.push(entry);
        }

        let new_session_id = create_session_id();
        let timestamp = now_iso_millis();
        let file_timestamp = timestamp.replace([':', '.'], "-");
        let new_session_file = Path::new(&self.session_dir)
            .join(format!("{file_timestamp}_{new_session_id}.jsonl"))
            .to_string_lossy()
            .into_owned();
        let mut header = Map::new();
        header.insert("type".to_owned(), Value::from("session"));
        header.insert("version".to_owned(), Value::from(CURRENT_SESSION_VERSION));
        header.insert(
            "engineVersion".to_owned(),
            Value::from(
                crate::engine_build_identity::engine_build_identity()
                    .text
                    .clone(),
            ),
        );
        header.insert("id".to_owned(), Value::from(new_session_id.clone()));
        header.insert("timestamp".to_owned(), Value::from(timestamp));
        header.insert("cwd".to_owned(), Value::from(self.cwd.clone()));
        if self.persist
            && let Some(previous) = &previous_session_file
        {
            header.insert("parentSession".to_owned(), Value::from(previous.clone()));
        }

        let mut path_entry_ids: HashMap<String, Value> = path_without_labels
            .iter()
            .filter_map(|entry| {
                entry
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| (id.to_owned(), Value::Null))
            })
            .collect();
        let mut labels_to_write: Vec<(String, String, Option<String>)> = self
            .labels_by_id
            .iter()
            .filter(|(target_id, _)| path_entry_ids.contains_key(*target_id))
            .map(|(target_id, label)| {
                (
                    target_id.clone(),
                    label.clone(),
                    self.label_timestamps_by_id.get(target_id).cloned(),
                )
            })
            .collect();
        // Map iteration order is unspecified; keep label entries in path order.
        let order: HashMap<&str, usize> = path_without_labels
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                entry
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| (id, index))
            })
            .collect();
        labels_to_write.sort_by_key(|(target_id, _, _)| order.get(target_id.as_str()).copied());
        let mut parent_id = path_without_labels
            .last()
            .and_then(|entry| entry.get("id"))
            .cloned()
            .unwrap_or(Value::Null);
        let mut label_entries = Vec::new();
        for (target_id, label, label_timestamp) in labels_to_write {
            let id = generate_id(|candidate| path_entry_ids.contains_key(candidate));
            path_entry_ids.insert(id.clone(), Value::Null);
            label_entries.push(json!({
                "type": "label",
                "id": id,
                "parentId": parent_id,
                "timestamp": label_timestamp.unwrap_or_else(now_iso_millis),
                "targetId": target_id,
                "label": label,
            }));
            parent_id = Value::from(id);
        }

        let mut file_entries = vec![Value::Object(header)];
        file_entries.extend(path_without_labels);
        file_entries.extend(label_entries);

        if self.persist {
            crate::session_write_reservation::reserve_session_write(&new_session_file);
            self.release_blobs_dir_unless_shared();
            self.session_id = new_session_id;
            self.session_file = Some(new_session_file.clone());
            self.sync_session_file_ownership();
            self.check_session_hold()?;
            self.file_entries = file_entries;
            self.first_unpersisted_entry = None;
            self.invalidate_entries_cache();
            // The new mirror holds the whole branch (senpi resets `mirrorTrimmed`/`trimmedIds`); a
            // trimmed flag would send whole-history readers to a file not written yet. With it
            // cleared, `build_index` also resets `verbatim_from_count`, `full_entry_count` and the
            // usage/settled/archived caches the trim had kept.
            self.mirror_trimmed = false;
            self.trimmed_entry_count = 0;
            self.build_index();
            // Defer the write to the first assistant response when the branch has none, matching
            // the new_session contract.
            let has_assistant = self.file_entries.iter().any(|entry| {
                entry_type(entry) == "message"
                    && entry
                        .get("message")
                        .and_then(|message| message.get("role"))
                        .and_then(Value::as_str)
                        == Some("assistant")
            });
            if has_assistant {
                self.rewrite_file();
                self.flushed = true;
            } else {
                self.flushed = false;
            }
            self.journal_replace();
            return Ok(Some(new_session_file));
        }

        self.file_entries = file_entries;
        self.first_unpersisted_entry = None;
        self.invalidate_entries_cache();
        self.session_id = new_session_id;
        self.mirror_trimmed = false;
        self.trimmed_entry_count = 0;
        self.build_index();
        self.journal_replace();
        Ok(None)
    }

    /// senpi `getTree`: every root, with orphaned entries (broken parent chain) also returned as
    /// roots and children sorted by timestamp (oldest first). Built iteratively so deep sessions
    /// cannot overflow the stack.
    pub fn get_tree(&self) -> Vec<SessionTreeNode> {
        // PERF-DIVERGENCE(senpi session-manager.ts getTree): upstream reads shared entry objects; entries() deep-copied the whole materialized history, so this borrows the shared cached view unless the mirror is trimmed (then the full history is loaded as before). Same entries and order.
        let owned_entries;
        let shared_entries;
        let entries: &[Value] = if self.mirror_trimmed && self.session_file.is_some() {
            owned_entries = self.entries();
            &owned_entries
        } else {
            shared_entries = self.compact_entries();
            shared_entries.as_slice()
        };
        let index_by_id: HashMap<&str, usize> = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                entry
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| (id, index))
            })
            .collect();
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
        let mut roots = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let id = entry.get("id").and_then(Value::as_str);
            match entry.get("parentId").and_then(Value::as_str) {
                Some(parent) if Some(parent) != id => match index_by_id.get(parent) {
                    Some(&parent_index) => children[parent_index].push(index),
                    None => roots.push(index),
                },
                _ => roots.push(index),
            }
        }
        for siblings in &mut children {
            siblings.sort_by_key(|&index| parse_entry_timestamp(&entries[index]));
        }
        let mut built: Vec<Option<SessionTreeNode>> = (0..entries.len()).map(|_| None).collect();
        let mut stack: Vec<(usize, bool)> =
            roots.iter().rev().map(|&index| (index, false)).collect();
        while let Some((index, expanded)) = stack.pop() {
            if expanded {
                let child_nodes = children[index]
                    .iter()
                    .filter_map(|&child| built[child].take())
                    .collect();
                let id = entries[index]
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                built[index] = Some(SessionTreeNode {
                    entry: entries[index].clone(),
                    children: child_nodes,
                    label: self.labels_by_id.get(id).cloned(),
                    label_timestamp: self.label_timestamps_by_id.get(id).cloned(),
                });
            } else {
                stack.push((index, true));
                stack.extend(children[index].iter().map(|&child| (child, false)));
            }
        }
        roots
            .iter()
            .filter_map(|&index| built[index].take())
            .collect()
    }
}

impl SessionManager {
    /// senpi `SessionManager.list(cwd, sessionDir)`: one project's sessions, newest first. A custom
    /// session dir that is not this cwd's default dir is filtered to sessions started in `cwd`;
    /// published partial rows are filtered the same way.
    pub fn list(
        cwd: &str,
        session_dir: Option<&str>,
        mut on_progress: Option<crate::session_discovery::SessionListProgress<'_>>,
    ) -> Vec<crate::session_discovery::SessionInfo> {
        let options = PathInputOptions::default();
        let dir = session_dir
            .map(|dir| normalize_path(dir, &options))
            .unwrap_or_else(|| get_default_session_dir(cwd));
        let filter_cwd =
            session_dir.is_some() && dir != get_default_session_dir_path(cwd, &get_agent_dir());
        let resolved_cwd = resolve_path(cwd, cwd, &options);
        let include = |session: &crate::session_discovery::SessionInfo| {
            !filter_cwd
                || (!session.cwd.is_empty()
                    && resolve_path(&session.cwd, &session.cwd, &options) == resolved_cwd)
        };
        let mut forward =
            |loaded: usize,
             total: usize,
             rows: Option<Vec<crate::session_discovery::SessionInfo>>| {
                if let Some(progress) = on_progress.as_deref_mut() {
                    progress(
                        loaded,
                        total,
                        rows.map(|rows| rows.into_iter().filter(|row| include(row)).collect()),
                    );
                }
            };
        let mut sessions: Vec<_> =
            crate::session_discovery::list_sessions_from_dir(&dir, Some(&mut forward), 0, None)
                .into_iter()
                .filter(|session| include(session))
                .collect();
        sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
        sessions
    }

    /// senpi `SessionManager.listAll(sessionDir)`: every session in a custom dir, or across every
    /// project directory under the agent sessions dir, newest first. `on_progress` reports
    /// `(loaded, total)` across every directory and publishes partial rows every
    /// [`crate::session_discovery::ALL_SESSION_LIST_PUBLISH_INTERVAL`] files. Files load newest first
    /// across all directories (see [`crate::session_discovery::session_files_newest_first`]).
    pub fn list_all(
        session_dir: Option<&str>,
        on_progress: Option<crate::session_discovery::SessionListProgress<'_>>,
    ) -> Vec<crate::session_discovery::SessionInfo> {
        let mut sessions = match session_dir {
            Some(dir) => crate::session_discovery::list_sessions_from_dir(
                &normalize_path(dir, &PathInputOptions::default()),
                on_progress,
                0,
                None,
            ),
            None => {
                let dirs: Vec<PathBuf> = std::fs::read_dir(get_sessions_dir())
                    .map(|entries| {
                        entries
                            .filter_map(Result::ok)
                            .map(|entry| entry.path())
                            .filter(|path| path.is_dir())
                            .collect()
                    })
                    .unwrap_or_default();
                let files = crate::session_discovery::session_files_newest_first(&dirs);
                crate::session_discovery::list_session_files(
                    &files,
                    on_progress,
                    0,
                    files.len(),
                    crate::session_discovery::ALL_SESSION_LIST_PUBLISH_INTERVAL,
                )
            }
        };
        sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
        sessions
    }
}

pub fn now_iso_millis() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn serialize_entry(entry: &Value) -> String {
    serde_json::to_string(entry).unwrap_or_else(|_| "null".to_owned())
}

fn is_legacy_session_file(file_path: &str) -> bool {
    let Ok(file) = std::fs::File::open(file_path) else {
        return false;
    };
    let mut reader = std::io::BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        match std::io::BufRead::read_line(&mut reader, &mut line) {
            Ok(0) => return false,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(header) = serde_json::from_str::<Value>(trimmed) else {
                    return true;
                };
                let version = header.get("version").and_then(Value::as_i64).unwrap_or(1);
                return !(entry_type(&header) == "session" && version >= CURRENT_SESSION_VERSION);
            }
            Err(_) => return true,
        }
    }
}

fn hash_file_raw_bytes(file_path: &str) -> std::io::Result<String> {
    use sha2::Digest;
    let mut file = std::fs::File::open(file_path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Appends one entry to a session file that exists. It never creates the file: a vanished one is rewritten whole by
/// the caller, not recreated here as a fragment holding only this entry.
fn append_line(session_file: &str, entry: &Value, separator: bool) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(session_file)?;
    // PERF-DIVERGENCE(senpi session-manager.ts): upstream appendFileSync builds the line once; the port allocated a second String via format!, this appends the newline to the serialized line. Bytes appended are identical.
    let mut line = if separator {
        String::from("\n")
    } else {
        String::new()
    };
    line.push_str(&serialize_entry(entry));
    line.push('\n');
    file.write_all(line.as_bytes())
}

/// Validates the `sessionRetentionDays` setting: unset means keep forever; negative, fractional,
/// non-finite or out-of-range numbers are rejected.
pub fn parse_retention_days(value: Option<f64>) -> Result<Option<u64>, String> {
    match value {
        None => Ok(None),
        Some(days)
            if days.is_finite() && days >= 1.0 && days.fract() == 0.0 && days <= 36_500.0 =>
        {
            Ok(Some(days as u64))
        }
        Some(days) => Err(format!(
            "Invalid sessionRetentionDays {days}: expected a whole number of days between 1 and 36500; sessions are not pruned"
        )),
    }
}

/// Deletes `*.jsonl` session files under `root` (the root itself and its direct project
/// directories) last modified more than `days` days before `now`. Symlinks are never followed,
/// `keep` is never deleted, and a session whose sidecar lock (`<file>.lock`) another process
/// holds is skipped.
// SAFETY-DIVERGENCE(packages/coding-agent/src/core/session-manager.ts): upstream never deletes session transcripts; mhc opt-in prunes idle *.jsonl older than `sessionRetentionDays` under the default sessions root, skipping symlinks, the open session and any session whose sidecar lock another process holds (no lock is ever taken on the session file itself, so Windows mandatory locks cannot break writes).
pub fn prune_sessions(
    root: &Path,
    days: u64,
    keep: &Path,
    now: std::time::SystemTime,
) -> std::io::Result<usize> {
    let Some(cutoff) = now.checked_sub(std::time::Duration::from_secs(days.saturating_mul(86_400)))
    else {
        return Ok(0);
    };
    let keep = std::fs::canonicalize(keep).unwrap_or_else(|_| keep.to_path_buf());
    let mut removed = 0;
    let mut dirs = vec![root.to_path_buf()];
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".jsonl.lock"))
            {
                collect_orphan_sidecar(&path);
                continue;
            }
            if !meta.is_file() || path.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            if !meta.modified().is_ok_and(|modified| modified < cutoff) {
                continue;
            }
            if std::fs::canonicalize(&path).is_ok_and(|resolved| resolved == keep) {
                continue;
            }
            // Held across the delete so a session starting now cannot slip in between.
            let lock = match open_retention_lock(&path) {
                Ok(lock) => lock,
                Err(error) => {
                    if error.kind() != std::io::ErrorKind::WouldBlock {
                        crate::hidden_stdout_log::append_debug_note(&format!(
                            "session retention: cannot lock {}: {error}",
                            path.display()
                        ));
                    }
                    continue;
                }
            };
            // A session may have written between the scan and the lock; re-check under the lock.
            if !is_idle_since(&path, cutoff) {
                continue;
            }
            // Session first, then its sidecar, then the lock is released.
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    removed += 1;
                    lock.unlink_sidecar();
                }
                Err(error) => crate::hidden_stdout_log::append_debug_note(&format!(
                    "session retention: cannot remove {}: {error}",
                    path.display()
                )),
            }
            drop(lock);
        }
    }
    Ok(removed)
}

/// Whether `path` is a regular file (not a symlink) last modified before `cutoff`.
fn is_idle_since(path: &Path, cutoff: std::time::SystemTime) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.modified().is_ok_and(|modified| modified < cutoff))
}

/// Removes a `*.jsonl.lock` sidecar whose session file is gone (for example after a crash), but
/// only while holding a verified lock on it, so a live session's sidecar is never touched.
fn collect_orphan_sidecar(sidecar: &Path) {
    let Some(session) = sidecar.to_str().and_then(|path| path.strip_suffix(".lock")) else {
        return;
    };
    let session = Path::new(session);
    if std::fs::symlink_metadata(session).is_ok() {
        return;
    }
    let Ok(lock) = open_retention_lock(session) else {
        return;
    };
    if std::fs::symlink_metadata(session).is_err() {
        lock.unlink_sidecar();
    }
}

pub fn sessions_dir() -> String {
    get_sessions_dir()
}

pub fn seek_end_of_file(file: &mut std::fs::File) -> std::io::Result<u64> {
    file.seek(SeekFrom::End(0))
}

struct ManagerHistory<'a>(&'a SessionManager);

impl crate::session_history_reduce::HistorySource for ManagerHistory<'_> {
    fn generation(&self) -> u64 {
        self.0.history_generation
    }

    fn count(&self) -> usize {
        self.0.full_entry_count
    }

    fn appended_since(&self, count: usize) -> Option<Vec<Value>> {
        self.0.appended_since(count)
    }

    fn visit_all(&self, visit: &mut dyn FnMut(Value)) {
        self.0.for_each_entry(&|_| true, visit);
    }

    fn visit_branch(&self, tip: &str, visit: &mut dyn FnMut(Value)) {
        let manager = self.0;
        if manager.mirror_trimmed
            && let Some(session_file) = manager.session_file.as_deref()
        {
            let mut graph: HashMap<String, (Option<String>, usize)> = HashMap::new();
            let mut seq = 0usize;
            visit_persisted_entries(session_file, &mut |entry| {
                let current = seq;
                seq += 1;
                if entry_type(&entry) != "session"
                    && let Some(id) = entry.get("id").and_then(Value::as_str)
                {
                    let parent = entry
                        .get("parentId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    graph.insert(id.to_owned(), (parent, current));
                }
                ControlFlow::Continue(())
            });
            // Entries that only reached memory (a failed append after trimming) are part of the
            // branch graph too, numbered after the ones on disk.
            let disk_seq = seq;
            let tail_start = manager.first_unpersisted_entry;
            if let Some(first) = tail_start {
                for entry in manager.file_entries.iter().skip(first) {
                    let current = seq;
                    seq += 1;
                    if let Some(id) = entry.get("id").and_then(Value::as_str) {
                        let parent = entry
                            .get("parentId")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        graph.insert(id.to_owned(), (parent, current));
                    }
                }
            }
            if !graph.contains_key(tip) {
                return;
            }
            let mut path_seqs: Vec<usize> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let mut cursor = Some(tip.to_owned());
            while let Some(id) = cursor {
                if !seen.insert(id.clone()) {
                    break;
                }
                let Some((parent, order)) = graph.get(&id) else {
                    break;
                };
                path_seqs.push(*order);
                cursor = parent.clone();
            }
            path_seqs.reverse();
            let ordered_in_file = path_seqs.windows(2).all(|window| window[0] < window[1]);
            let mut wanted: std::collections::HashSet<usize> = path_seqs.iter().copied().collect();
            let mut scan = 0usize;
            if ordered_in_file {
                visit_persisted_entries(session_file, &mut |entry| {
                    let current = scan;
                    scan += 1;
                    if current >= disk_seq {
                        return ControlFlow::Break(());
                    }
                    if wanted.remove(&current) {
                        visit(manager.resident_store.materialize(&entry));
                        if wanted.is_empty() {
                            return ControlFlow::Break(());
                        }
                    }
                    ControlFlow::Continue(())
                });
                for order in path_seqs.iter().copied().filter(|order| *order >= disk_seq) {
                    if wanted.remove(&order)
                        && let Some(first) = tail_start
                        && let Some(entry) = manager.file_entries.get(first + order - disk_seq)
                    {
                        visit(manager.materialize_entry(entry));
                    }
                }
            } else {
                let mut collected: HashMap<usize, Value> = HashMap::with_capacity(path_seqs.len());
                visit_persisted_entries(session_file, &mut |entry| {
                    let current = scan;
                    scan += 1;
                    if current >= disk_seq {
                        return ControlFlow::Break(());
                    }
                    if wanted.remove(&current) {
                        collected.insert(current, manager.resident_store.materialize(&entry));
                        if wanted.is_empty() {
                            return ControlFlow::Break(());
                        }
                    }
                    ControlFlow::Continue(())
                });
                for order in path_seqs.iter().copied().filter(|order| *order >= disk_seq) {
                    if let Some(first) = tail_start
                        && let Some(entry) = manager.file_entries.get(first + order - disk_seq)
                    {
                        collected.insert(order, manager.materialize_entry(entry));
                    }
                }
                for order in path_seqs {
                    if let Some(entry) = collected.remove(&order) {
                        visit(entry);
                    }
                }
            }
            return;
        }
        if !manager.by_id.contains_key(tip) {
            return;
        }
        for entry in manager.resident_path_refs(Some(tip)) {
            visit(manager.materialize_entry(entry));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        static BEFORE_MIGRATION_RECHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn run_before_migration_recheck_hook() {
        let hook = BEFORE_MIGRATION_RECHECK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    #[test]
    fn enable_persistence_rejects_invalid_in_memory_header_before_allocating() {
        for (id, timestamp) in [
            ("group/subgroup", "1970-01-01T00:00:00.000Z"),
            ("sdk", "not/a/time"),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dir = tmp.path().to_string_lossy().into_owned();
            let mut session = SessionManager::in_memory(
                &dir,
                None,
                Some(vec![json!({
                    "type": "session",
                    "id": id,
                    "timestamp": timestamp,
                    "cwd": dir,
                    "version": 3,
                })]),
            );
            assert!(session.enable_persistence().is_err());
            assert!(!session.is_persisted());
            assert!(session.session_file().is_none());
        }
    }

    #[test]
    fn opening_a_v2_file_refuses_a_same_length_change_before_migration() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let path = tmp.path().join("legacy.jsonl");
        let fixture = format!(
            "{}\n{}\n",
            json!({"type":"session","version":2,"id":"legacy","timestamp":"2026-01-01T00:00:00.000Z","cwd":dir}),
            json!({"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"hello","timestamp":1}})
        );
        let replacement = fixture.replace("hello", "peer!");
        assert_eq!(fixture.len(), replacement.len());
        std::fs::write(&path, &fixture).expect("write fixture");
        let hook_path = path.clone();
        let hook_replacement = replacement.clone();
        BEFORE_MIGRATION_RECHECK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::write(&hook_path, &hook_replacement).expect("peer write");
            }));
        });
        let err = SessionManager::open(&path.to_string_lossy(), Some(&dir), None, None)
            .expect_err("migration must refuse changed source");
        assert!(err.to_lowercase().contains("changed"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), replacement);
        let entries: Vec<String> = std::fs::read_dir(tmp.path())
            .expect("dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            entries.iter().all(|name| {
                matches!(
                    name.as_str(),
                    "legacy.jsonl" | "legacy.jsonl.lock" | "session-holders"
                )
            }),
            "unexpected staging or lock artifacts left behind: {entries:?}"
        );
    }

    #[test]
    fn opening_a_v2_file_refuses_migration_when_peer_appends_torn_bytes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let path = tmp.path().join("legacy-torn.jsonl");
        let fixture = format!(
            "{}\n{}\n",
            json!({"type":"session","version":2,"id":"legacy-torn","timestamp":"2026-01-01T00:00:00.000Z","cwd":dir}),
            json!({"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"hello","timestamp":1}})
        );
        let torn = format!("{fixture}{{\"type\":\"message\",\"id\":\"peer");
        std::fs::write(&path, &fixture).expect("write fixture");
        let hook_path = path.clone();
        let hook_torn = torn.clone();
        BEFORE_MIGRATION_RECHECK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::write(&hook_path, &hook_torn).expect("peer torn write");
            }));
        });
        let err = SessionManager::open(&path.to_string_lossy(), Some(&dir), None, None)
            .expect_err("migration must detect unparseable torn bytes added by a peer");
        assert!(err.to_lowercase().contains("changed"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), torn);
    }

    #[test]
    fn opening_a_locked_v2_file_defers_migration_and_rewrites_whole_v3_on_first_write() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let path = tmp.path().join("legacy-locked.jsonl");
        let fixture = format!(
            "{}\n{}\n",
            json!({"type":"session","version":2,"id":"legacy-locked","timestamp":"2026-01-01T00:00:00.000Z","cwd":dir}),
            json!({"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"hello","timestamp":1}})
        );
        std::fs::write(&path, &fixture).expect("write fixture");
        let path_s = path.to_string_lossy().into_owned();

        let held = crate::session_file_lock::lock_transcript(&path_s).expect("hold lock");
        let mut manager = SessionManager::open(&path_s, Some(&dir), None, None)
            .expect("locked v2 file opens with deferred migration");
        assert!(!manager.flushed);
        assert!(manager.deferred_migration_hash.is_some());
        assert_eq!(
            std::fs::read_to_string(&path).expect("disk unchanged"),
            fixture
        );

        manager.append_message(json!({"role":"user","content":"while-locked","timestamp":2}));
        assert!(manager.last_write_error.is_some());
        assert_eq!(std::fs::read_to_string(&path).expect("still v2"), fixture);

        drop(held);
        manager.append_message(json!({"role":"user","content":"after-unlock","timestamp":3}));
        assert_eq!(manager.last_write_error, None);
        assert!(manager.flushed);
        assert!(manager.deferred_migration_hash.is_none());
        let rewritten = load_entries_from_file(&path_s);
        assert_eq!(rewritten[0]["version"], CURRENT_SESSION_VERSION);
        assert!(
            rewritten
                .iter()
                .any(|e| e["message"]["content"] == "while-locked")
        );
        assert!(
            rewritten
                .iter()
                .any(|e| e["message"]["content"] == "after-unlock")
        );
    }

    #[test]
    fn discard_header_only_file_refuses_when_locked_or_modified_by_peer() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.persist_header_now().expect("header");
        let file = manager.session_file().expect("file").to_owned();

        let held = crate::session_file_lock::lock_transcript(&file).expect("lock");
        assert!(!manager.discard_header_only_file());
        assert!(Path::new(&file).exists());
        drop(held);

        let peer_line = format!(
            "{}\n",
            json!({"type":"message","id":"peer","parentId":null,"timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"user","content":"from-peer","timestamp":2}})
        );
        std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .expect("open")
            .write_all(peer_line.as_bytes())
            .expect("append");
        assert!(!manager.discard_header_only_file());
        assert!(
            std::fs::read_to_string(&file)
                .expect("read")
                .contains("from-peer")
        );
    }

    #[test]
    fn deferred_torn_tail_completed_by_peer_adds_newline_separator_without_truncating() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(json!({ "role": "user", "content": "hi", "timestamp": 1 }));
        manager.append_message(
            json!({ "role": "assistant", "content": [], "stopReason": "stop", "timestamp": 2 }),
        );
        let file = manager.session_file().expect("file").to_owned();
        let peer_entry = json!({"type":"custom","customType":"peer-done","id":"p1","parentId":null,"timestamp":"2026-01-01T00:00:03.000Z","data":{"ok":true}});
        std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .expect("open")
            .write_all(serialize_entry(&peer_entry).as_bytes())
            .expect("write unterminated peer line");
        manager.tail_may_be_torn = true;
        manager.append_message(json!({ "role": "user", "content": "after-peer", "timestamp": 4 }));
        let text = std::fs::read_to_string(&file).expect("read");
        let parsed: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid jsonl line"))
            .collect();
        assert!(
            parsed
                .iter()
                .any(|entry| entry["customType"] == "peer-done")
        );
        assert!(
            parsed
                .iter()
                .any(|entry| entry["message"]["content"] == "after-peer")
        );
    }

    fn holder_record(manager: &SessionManager) -> std::path::PathBuf {
        Path::new(manager.session_file().expect("session file"))
            .parent()
            .expect("parent")
            .join("session-holders")
            .join(crate::schedule::runner_lease::encode_session_id(
                manager.session_id(),
            ))
            .join(format!("{}.json", std::process::id()))
    }

    /// senpi test/suite/regressions/8483-live-transcript.test.ts: a rejected switch keeps the writer on the
    /// original session and leaves the invalid file untouched.
    #[test]
    fn a_rejected_switch_keeps_writing_to_the_original_session() {
        let dir = tempfile::tempdir().expect("session dir");
        let dir = dir.path().to_string_lossy();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.persist_header_now().expect("header");
        let first =
            manager.append_message(json!({"role":"user","content":"original","timestamp":1}));
        let original = manager.session_file().expect("file").to_owned();
        let other = format!("{original}.invalid");
        let tail = "{\"type\":\"custom\",\"customType\":\"orphan\"}\n";
        std::fs::write(&other, tail).expect("write invalid");
        let error = manager
            .set_session_file(&other, None)
            .expect_err("rejected");
        assert!(error.contains("is not a valid"), "{error}");
        let next = manager
            .append_message(json!({"role":"user","content":"after rejection","timestamp":2}));
        assert_eq!(std::fs::read_to_string(&other).expect("read invalid"), tail);
        let ids = load_entries_from_file(&original)
            .iter()
            .filter(|entry| entry["type"] == "message")
            .map(|entry| entry["id"].clone())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec![first["id"].clone(), next["id"].clone()]);
    }

    /// A flushed session (a user and an assistant message) in `<tmp>/sessions/project`, so the directory can go
    /// without taking the temp root with it.
    fn flushed_session_in(tmp: &Path) -> (SessionManager, PathBuf, PathBuf) {
        let sessions = tmp.join("sessions").join("project");
        let mut manager = SessionManager::create(
            &tmp.to_string_lossy(),
            Some(&sessions.to_string_lossy()),
            None,
        );
        let path = PathBuf::from(manager.session_file().expect("file"));
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        assert!(manager.is_flushed());
        (manager, sessions, path)
    }

    /// Appends to a session whose file is gone and checks it came back as the whole session: the header first,
    /// every message in order, each parented on the one before, and a single notice for the disappearance.
    fn assert_vanished_file_rewritten_whole(manager: &mut SessionManager, path: &Path) {
        manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 3 }));
        assert_eq!(manager.last_persistence_error(), None);
        let rows: Vec<Value> = std::fs::read_to_string(path)
            .expect("rewritten session file")
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSONL row"))
            .collect();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0]["type"], "session");
        assert_eq!(rows[0]["id"], manager.session_id());
        let contents: Vec<&Value> = rows[1..]
            .iter()
            .map(|row| &row["message"]["content"])
            .collect();
        assert_eq!(contents, [&json!("a"), &json!([]), &json!("b")]);
        assert_eq!(rows[1]["parentId"], Value::Null);
        assert_eq!(rows[2]["parentId"], rows[1]["id"]);
        assert_eq!(rows[3]["parentId"], rows[2]["id"]);
        assert_eq!(manager.pending_recoveries.len(), 1);
        assert_eq!(
            manager.pending_recoveries[0].cause,
            crate::session_write_recovery::SessionRecoveryCause::FileMissing
        );
        assert!(
            manager.pending_recoveries[0]
                .notice
                .contains("rewrote it from memory")
        );
        manager.append_message(json!({ "role": "user", "content": "c", "timestamp": 4 }));
        assert_eq!(load_entries_from_file(&path.to_string_lossy()).len(), 5);
        assert_eq!(manager.pending_recoveries.len(), 1);
    }

    #[test]
    fn a_session_file_deleted_with_its_directory_is_rewritten_whole_from_memory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut manager, sessions, path) = flushed_session_in(tmp.path());
        std::fs::remove_dir_all(&sessions).expect("delete the session directory");
        assert_vanished_file_rewritten_whole(&mut manager, &path);
    }

    #[test]
    fn a_session_file_deleted_alone_is_rewritten_whole_from_memory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut manager, _sessions, path) = flushed_session_in(tmp.path());
        std::fs::remove_file(&path).expect("delete the session file");
        assert_vanished_file_rewritten_whole(&mut manager, &path);
    }

    #[test]
    fn a_locked_append_is_not_lost_when_a_later_append_succeeds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut manager, _sessions, path) = flushed_session_in(tmp.path());
        let file = path.to_string_lossy().into_owned();
        let held = crate::session_file_lock::lock_transcript(&file).expect("hold lock");

        manager.append_message(json!({"role":"user","content":"while-locked","timestamp":3}));
        assert!(manager.last_persistence_error().is_some());
        drop(held);
        manager.append_message(json!({"role":"user","content":"after-unlock","timestamp":4}));

        let entries = load_entries_from_file(&file);
        assert!(
            entries
                .iter()
                .any(|entry| entry["message"]["content"] == "while-locked")
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry["message"]["content"] == "after-unlock")
        );
    }

    #[test]
    fn a_vanished_file_rewrite_refuses_to_replace_a_recreated_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut manager, _sessions, path) = flushed_session_in(tmp.path());
        let peer_contents = "{\"type\":\"session\",\"id\":\"peer\"}\n";
        std::fs::write(&path, peer_contents).expect("peer recreated file");

        let result = manager.rewrite_history_from_memory(&path.to_string_lossy());

        assert!(
            result.is_err(),
            "a recreated transcript must not be replaced"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("peer file"),
            peer_contents
        );
    }

    #[test]
    fn a_vanished_file_is_not_rewritten_from_a_trimmed_mirror() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut manager, sessions, path) = flushed_session_in(tmp.path());
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 3 }));
        manager.append_compaction(
            "digest",
            kept["id"].as_str().expect("kept id"),
            10,
            None,
            None,
            None,
        );
        assert!(manager.mirror_trimmed);
        std::fs::remove_dir_all(&sessions).expect("delete the session directory");
        manager.append_message(json!({ "role": "user", "content": "after", "timestamp": 4 }));
        assert!(
            manager
                .last_persistence_error()
                .expect("refused")
                .contains("after the last compaction")
        );
        manager.append_message(json!({ "role": "user", "content": "again", "timestamp": 5 }));
        assert!(manager.last_persistence_error().is_some());
        assert!(!path.exists(), "no file posing as the whole session");
        // The person hears about the disappearance once, not with every refused append.
        assert_eq!(manager.pending_recoveries.len(), 1);
        assert!(
            manager.pending_recoveries[0]
                .notice
                .contains("could not be saved")
        );
    }

    #[test]
    fn a_vanished_file_is_not_rewritten_with_spilled_strings_left_as_tokens() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sessions = tmp.path().join("sessions").join("project");
        let mut manager = SessionManager::create(
            &tmp.path().to_string_lossy(),
            Some(&sessions.to_string_lossy()),
            None,
        );
        let path = PathBuf::from(manager.session_file().expect("file"));
        manager
            .append_message(json!({ "role": "user", "content": "x".repeat(2048), "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        // Idle parking moves the long string out to `resident-blobs` beside the session file.
        assert!(manager.park_idle_memory());
        std::fs::remove_dir_all(&sessions).expect("delete the session directory");
        manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 3 }));
        assert!(
            manager
                .last_persistence_error()
                .expect("refused")
                .contains("kept only in the session directory")
        );
        assert!(!path.exists());
        assert_eq!(manager.pending_recoveries.len(), 1);
    }

    #[test]
    fn appending_to_a_missing_session_file_fails_instead_of_creating_a_fragment() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("gone.jsonl");
        let error = append_line(
            &path.to_string_lossy(),
            &json!({ "type": "message" }),
            false,
        )
        .expect_err("nothing to append to");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(!path.exists());
    }

    #[test]
    fn persisted_manager_publishes_holder_before_first_flush_and_releases_on_drop() {
        // Given
        let dir = tempfile::tempdir().expect("session dir");
        let dir = dir.path().to_string_lossy();
        // When
        let manager = SessionManager::create(&dir, Some(&dir), None);
        let record = holder_record(&manager);
        // Then
        assert!(!Path::new(manager.session_file().expect("session file")).exists());
        let holder: Value = serde_json::from_slice(&std::fs::read(&record).expect("holder record"))
            .expect("holder JSON");
        assert_eq!(holder["pid"], std::process::id());
        assert!(
            holder["processStartedAtMs"]
                .as_u64()
                .is_some_and(|start| start > 0)
        );
        assert!(holder["bootAtMs"].as_u64().is_some_and(|boot| boot > 0));
        drop(manager);
        assert!(!record.exists());
    }

    #[test]
    fn switching_session_releases_old_holder_and_dispose_releases_new_holder() {
        // Given
        let dir = tempfile::tempdir().expect("session dir");
        let dir = dir.path().to_string_lossy();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let old = holder_record(&manager);
        // When
        manager.new_session(None);
        // Then
        let new = holder_record(&manager);
        assert_ne!(old, new);
        assert!(!old.exists());
        assert!(new.exists());
        manager.dispose();
        assert!(!new.exists());
    }

    #[test]
    fn separate_managers_share_holder_until_the_last_writer_disposes() {
        // Given
        let dir = tempfile::tempdir().expect("session dir");
        let dir = dir.path().to_string_lossy();
        let mut first = SessionManager::create(&dir, Some(&dir), None);
        first.append_message(json!({"role":"assistant", "content":"ready", "timestamp":1}));
        let record = holder_record(&first);
        let mut second = SessionManager::open(
            first.session_file().expect("file"),
            Some(&dir),
            Some(&dir),
            None,
        )
        .expect("open");
        // When
        first.dispose();
        // Then
        assert!(record.exists());
        second.dispose();
        assert!(!record.exists());
    }

    fn header(id: &str, version: Option<i64>, cwd: &str) -> Value {
        let mut header = json!({
            "type": "session",
            "id": id,
            "timestamp": "2026-09-24T01:49:15.521Z",
            "cwd": cwd,
        });
        if let Some(version) = version {
            header["version"] = Value::from(version);
        }
        header
    }

    #[test]
    fn round_trips_a_session_file_byte_for_byte() {
        let lines = [
            r#"{"type":"session","version":3,"id":"01a0d11a-4780-7ed0-962e-cf60e634e699","timestamp":"2026-09-24T01:49:15.521Z","cwd":"/home/indo/piratetalk"}"#,
            r#"{"type":"message","id":"ab12cd34","parentId":null,"timestamp":"2026-09-24T01:49:16.000Z","message":{"role":"user","content":"hi","timestamp":1784935756000}}"#,
            r#"{"type":"message","id":"ef56ab78","parentId":"ab12cd34","timestamp":"2026-09-24T01:49:17.000Z","message":{"role":"assistant","content":[{"type":"text","text":"hello"}],"api":"anthropic","provider":"anthropic","model":"claude","usage":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.01}},"stopReason":"stop","timestamp":1784935757000,"unknownField":{"kept":true}}}"#,
            r#"{"type":"label","id":"99887766","parentId":"ef56ab78","timestamp":"2026-09-24T01:49:18.000Z","targetId":"ab12cd34","label":"start"}"#,
            r#"{"type":"custom","id":"11223344","parentId":"99887766","timestamp":"2026-09-24T01:49:19.000Z","customType":"demo","data":{"n":[1,2,3],"f":1.5}}"#,
        ];
        let content = format!("{}\n", lines.join("\n"));
        let entries = parse_session_entries(&content);
        assert_eq!(entries.len(), 5);
        let reserialized: String = entries
            .iter()
            .map(|entry| format!("{}\n", serialize_entry(entry)))
            .collect();
        assert_eq!(reserialized, content);
    }

    #[test]
    fn appending_after_a_read_invalidates_the_shared_entries_cache() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(json!({ "role": "user", "content": "one", "timestamp": 1 }));
        assert_eq!(manager.entries().len(), 1);
        let second =
            manager.append_message(json!({ "role": "user", "content": "two", "timestamp": 2 }));
        let entries = manager.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1]["id"], second["id"]);
        assert_eq!(
            manager.current_branch().last().map(|entry| &entry["id"]),
            Some(&second["id"])
        );
    }

    #[test]
    fn current_branch_tail_is_a_suffix_of_the_materialized_branch_with_its_true_length() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        assert_eq!(
            manager.current_branch_tail(3, &mut |_: &Value| true),
            (0, Vec::new())
        );
        manager.append_message(json!({ "role": "assistant", "content": "old", "timestamp": 1 }));
        for n in 0..6 {
            manager.append_message(
                json!({ "role": "user", "content": format!("u{n}"), "timestamp": n + 2 }),
            );
        }
        let full = manager.current_branch();
        assert_eq!(full.len(), 7);
        let (len, tail) = manager.current_branch_tail(2, &mut |_: &Value| true);
        assert_eq!((len, tail.as_slice()), (7, &full[5..]));
        // The tail extends past `min_entries` until the predicate (here: an assistant) is met.
        let (len, tail) = manager.current_branch_tail(2, &mut |entry: &Value| {
            entry["message"]["role"] == "assistant"
        });
        assert_eq!((len, tail.as_slice()), (7, full.as_slice()));
        let (len, tail) = manager.current_branch_tail(50, &mut |_: &Value| false);
        assert_eq!((len, tail), (7, full));
    }

    #[test]
    fn resident_branch_walks_stop_at_a_parent_cycle_like_current_branch() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let message = |id: &str, parent: Value, role: &str| {
            json!({
                "type": "message",
                "id": id,
                "parentId": parent,
                "timestamp": "2026-12-13T00:00:00.000Z",
                "message": { "role": role, "content": id, "timestamp": 1 },
            })
        };
        manager.append_entry_raw(message("a", Value::Null, "user"));
        manager.append_entry_raw(message("b", json!("a"), "assistant"));
        // A duplicate id: `by_id` keeps this later `a`, whose parent `b` points back at it.
        manager.append_entry_raw(message("a", json!("b"), "user"));
        let full = manager.current_branch();
        assert_eq!(full.len(), 2);
        // A predicate that never returns true walks the whole branch.
        assert_eq!(
            manager.current_branch_tail(0, &mut |_: &Value| false),
            (full.len(), full.clone())
        );
        let mut walked = Vec::new();
        manager.visit_branch_unmaterialized(&mut |entry| walked.push(entry.clone()));
        assert_eq!(walked, full);
        // Both walk the whole cycle: no entry matches.
        assert!(!manager.has_thinking_level_changes());
        assert_eq!(
            manager.latest_current_branch_entry_id("message", Some("system")),
            None
        );
        assert_eq!(
            manager.latest_current_branch_entry_id("message", Some("assistant")),
            Some("b".to_owned())
        );
    }

    #[test]
    fn current_branch_tail_where_is_the_kept_part_of_the_stopping_tail() {
        type Stop<'a> = &'a dyn Fn(&Value) -> bool;
        fn filtered(manager: &SessionManager, keep: Stop<'_>, stop: Stop<'_>) -> Vec<Value> {
            let (_, tail) =
                manager.current_branch_tail(0, &mut |entry: &Value| keep(entry) && stop(entry));
            tail.into_iter().filter(keep).collect()
        }
        let keep = |entry: &Value| entry["message"]["role"] == "toolResult";
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        assert!(
            manager
                .current_branch_tail_where(&keep, &mut |_: &Value| true)
                .is_empty()
        );
        let large = "x".repeat(64 * 1024);
        for n in 0..4 {
            manager.append_message(
                json!({ "role": "user", "content": large.clone(), "timestamp": n }),
            );
            manager.append_message(json!({
                "role": "toolResult",
                "toolCallId": format!("c{n}"),
                "toolName": "todo",
                "content": [{ "type": "text", "text": large.clone() }],
                "details": { "n": n },
                "isError": false,
                "timestamp": n,
            }));
        }
        manager.append_message(json!({ "role": "assistant", "content": "done", "timestamp": 9 }));
        let stops: [Stop<'_>; 4] = [
            &|_: &Value| true,
            &|_: &Value| false,
            &|entry: &Value| entry["message"]["details"]["n"] == 1,
            &|entry: &Value| entry["message"]["details"]["n"] == 0,
        ];
        for mut stop in stops {
            let tail = manager.current_branch_tail_where(&keep, &mut stop);
            assert_eq!(tail, filtered(&manager, &keep, stop));
        }
        assert_eq!(
            manager
                .current_branch_tail_where(&keep, &mut |_: &Value| false)
                .len(),
            4
        );
        assert_eq!(
            manager
                .current_branch_tail_where(&keep, &mut |entry: &Value| {
                    entry["message"]["details"]["n"] == 1
                })
                .len(),
            3
        );
    }

    /// The boundaries the lazy consumers rely on: branch visits run root to leaf (so the last
    /// binding marker seen is the newest), and a tail always keeps the entry whose predicate ended
    /// it - a stored marker, or the Nth distinct id of a bounded window like the tool watch's 256.
    #[test]
    fn branch_visits_run_root_to_leaf_and_tails_keep_the_satisfying_entry() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        for n in 0..5 {
            manager.append_message(
                json!({ "role": "user", "content": format!("u{n}"), "timestamp": n }),
            );
        }
        let full = manager.current_branch();
        let mut visited = Vec::new();
        manager.visit_branch_unmaterialized(&mut |entry: &Value| visited.push(entry["id"].clone()));
        let ids: Vec<Value> = full.iter().map(|entry| entry["id"].clone()).collect();
        assert_eq!(visited, ids);
        let mut seen = 0;
        let (len, tail) = manager.current_branch_tail(0, &mut |_: &Value| {
            seen += 1;
            seen == 2
        });
        assert_eq!((len, tail.as_slice()), (5, &full[3..]));
        let marker = full[1]["id"].clone();
        let (_, tail) = manager.current_branch_tail(0, &mut |entry: &Value| entry["id"] == marker);
        assert_eq!(tail.as_slice(), &full[1..]);
    }

    #[test]
    fn replay_context_entries_materialize_to_the_old_selection() {
        let replay = |manager: &SessionManager| {
            let mut entries = Vec::new();
            manager.visit_replay_context_entries(&mut |entry, materialize| {
                entries.push(materialize(entry));
            });
            entries
        };
        let old = |manager: &SessionManager| {
            if manager.entries_after(0).is_none() {
                build_context_entries(&manager.entries(), manager.leaf_id())
            } else {
                manager.current_context_entries()
            }
        };
        let big = "x".repeat(64 * 1024);
        let dir = tempfile::tempdir().expect("session directory");
        let directory = dir.path().to_string_lossy();
        let mut manager = SessionManager::create(&directory, Some(&directory), None);
        assert_eq!(replay(&manager), old(&manager));

        manager.append_message(json!({ "role": "user", "content": big, "timestamp": 0 }));
        manager.append_custom("note", Some(json!({ "text": big })));
        let kept = manager.append_message(json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": big }],
            "timestamp": 1,
        }));
        assert!(manager.entries_after(0).is_some());
        assert_eq!(replay(&manager), old(&manager));
        assert_eq!(replay(&manager).len(), 3);

        let kept_id = kept["id"].as_str().expect("kept");
        manager.append_compaction(&big, kept_id, 10, None, Some(json!({ "input": 1 })), None);
        manager.append_message(json!({ "role": "user", "content": "after", "timestamp": 2 }));
        assert!(manager.entries_after(0).is_none());
        assert_eq!(replay(&manager), old(&manager));

        assert!(
            manager
                .create_branched_session(kept_id)
                .expect("fork")
                .is_some()
        );
        assert_eq!(replay(&manager), old(&manager));
        assert!(!replay(&manager).is_empty());
    }

    #[test]
    fn latest_branch_entry_id_by_type_matches_materialized_branch_lookup() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        assert_eq!(
            manager.latest_branch_entry_id_by_type("compaction", None),
            None
        );
        let user =
            manager.append_message(json!({ "role": "user", "content": "hi", "timestamp": 1 }));
        let assistant =
            manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        let compaction = manager.append_compaction(
            "summary",
            user["id"].as_str().expect("id"),
            10,
            None,
            None,
            None,
        );
        manager.append_message(json!({ "role": "user", "content": "again", "timestamp": 3 }));
        let expected = |kind: &str, role: Option<&str>| {
            manager
                .current_branch()
                .into_iter()
                .rev()
                .find(|entry| {
                    entry["type"] == kind
                        && role.is_none_or(|role| entry["message"]["role"] == role)
                })
                .and_then(|entry| entry["id"].as_str().map(str::to_owned))
        };
        assert_eq!(
            manager.latest_branch_entry_id_by_type("compaction", None),
            compaction["id"].as_str().map(str::to_owned)
        );
        assert_eq!(
            manager.latest_branch_entry_id_by_type("message", Some("assistant")),
            assistant["id"].as_str().map(str::to_owned)
        );
        for (kind, role) in [
            ("compaction", None),
            ("message", Some("assistant")),
            ("message", Some("user")),
            ("label", None),
        ] {
            assert_eq!(
                manager.latest_branch_entry_id_by_type(kind, role),
                expected(kind, role)
            );
        }
    }

    #[test]
    fn latest_current_branch_entry_of_type_matches_the_branch_lookup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let check = |manager: &SessionManager| {
            for kind in ["compaction", "message", "label"] {
                let expected = manager
                    .current_branch()
                    .into_iter()
                    .rev()
                    .find(|entry| entry["type"] == kind);
                assert_eq!(
                    manager.latest_current_branch_entry_of_type(kind),
                    expected,
                    "kind {kind}"
                );
            }
        };
        check(&manager);
        let user = manager.append_message(
            json!({ "role": "user", "content": "x".repeat(64 * 1024), "timestamp": 1 }),
        );
        let user_id = user["id"].as_str().expect("id").to_owned();
        manager.append_message(json!({ "role": "assistant", "content": [{ "type": "text", "text": "y".repeat(64 * 1024) }], "stopReason": "stop", "timestamp": 2 }));
        check(&manager);
        let compaction = manager.append_compaction(
            &"s".repeat(64 * 1024),
            &user_id,
            10,
            Some(json!({ "files": ["z".repeat(64 * 1024)] })),
            None,
            None,
        );
        manager.append_message(json!({ "role": "user", "content": "again", "timestamp": 3 }));
        check(&manager);
        // The returned entry's spilled strings are read back from their blobs.
        manager.resident_store.spill_resident();
        check(&manager);
        assert_eq!(
            manager
                .latest_current_branch_entry_of_type("compaction")
                .map(|entry| entry["id"].clone()),
            Some(compaction["id"].clone())
        );
        // A leaf moved back before the compaction no longer sees it.
        manager.set_leaf(Some(&user_id)).expect("leaf");
        check(&manager);
        assert_eq!(
            manager.latest_current_branch_entry_of_type("compaction"),
            None
        );
    }

    #[test]
    fn entry_count_tracks_non_header_entries_and_list_reports_progress() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        assert_eq!(manager.get_entry_count(), 0);
        manager.append_message(json!({ "role": "user", "content": "hi", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [{"type": "text", "text": "hello"}], "stopReason": "stop", "timestamp": 2 }));
        assert_eq!(manager.get_entry_count(), 2);
        let path = manager.session_file().expect("session file").to_owned();
        assert_eq!(
            SessionManager::open(&path, Some(&dir), None, None)
                .expect("open")
                .get_entry_count(),
            2
        );
        let mut updates = Vec::new();
        let sessions = SessionManager::list(
            &dir,
            Some(&dir),
            Some(&mut |loaded, total, _rows| updates.push((loaded, total))),
        );
        assert_eq!(sessions.len(), 1);
        assert_eq!(updates, vec![(1, 1)]);
        let mut all_updates = Vec::new();
        SessionManager::list_all(
            Some(&dir),
            Some(&mut |loaded, total, _rows| all_updates.push((loaded, total))),
        );
        assert_eq!(all_updates, vec![(1, 1)]);
    }

    #[test]
    fn round_trips_through_the_manager_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(
            &dir,
            Some(&dir),
            Some(NewSessionOptions {
                id: Some("sess-1".to_owned()),
                ..Default::default()
            }),
        );
        manager.append_message(json!({ "role": "user", "content": "hi", "timestamp": 1 }));
        let assistant = manager.append_message(json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "hello"}],
            "usage": { "input": 3, "output": 4, "cacheRead": 5, "cacheWrite": 6, "cost": { "total": 0.5 } },
            "stopReason": "stop",
            "timestamp": 2,
        }));
        let session_file = manager.session_file().expect("session file").to_owned();
        let first_read = std::fs::read_to_string(&session_file).expect("read");
        let reloaded = load_entries_from_file(&session_file);
        let reserialized: String = reloaded
            .iter()
            .map(|entry| format!("{}\n", serialize_entry(entry)))
            .collect();
        assert_eq!(reserialized, first_read);
        assert_eq!(reloaded.len(), 3);
        assert_eq!(reloaded[0]["id"], "sess-1");
        assert_eq!(reloaded[2]["id"], assistant["id"]);
        let totals = manager.usage_totals();
        assert_eq!(
            (
                totals.input,
                totals.output,
                totals.cache_read,
                totals.cache_write
            ),
            (3, 4, 5, 6)
        );
        assert!((totals.cost - 0.5).abs() < f64::EPSILON);
    }

    /// senpi#6626: a header names the engine build that minted it, apart from the format version, in new and forked
    /// files; reopening an older file never attributes it to the engine that reopened it.
    #[test]
    fn headers_name_the_engine_that_minted_them_and_reopening_does_not_rewrite_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let identity = crate::engine_build_identity::engine_build_identity()
            .text
            .clone();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(json!({ "role": "user", "content": "hi", "timestamp": 1 }));
        let leaf = manager.append_message(json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "hello"}],
            "usage": { "input": 3, "output": 4, "cacheRead": 5, "cacheWrite": 6, "cost": { "total": 0.5 } },
            "stopReason": "stop",
            "timestamp": 2,
        }));
        let source = manager.session_file().expect("session file").to_owned();
        let branched = manager
            .create_branched_session(leaf["id"].as_str().expect("leaf id"))
            .expect("branch")
            .expect("branch file");
        let mut fork = SessionManager::fork_from(&source, &dir, Some(&dir), None).expect("fork");
        let forked = fork.session_file().expect("fork file").to_owned();
        for file in [source.as_str(), branched.as_str(), forked.as_str()] {
            let header = load_entries_from_file(file)
                .into_iter()
                .next()
                .expect("header");
            assert_eq!(header["version"], json!(CURRENT_SESSION_VERSION), "{file}");
            assert_eq!(header["engineVersion"], json!(identity), "{file}");
        }
        fork.dispose();
        manager.dispose();

        let old = header("old", Some(CURRENT_SESSION_VERSION), dir.as_str());
        let path = tmp.path().join("old.jsonl");
        std::fs::write(&path, format!("{}\n", serialize_entry(&old))).expect("write");
        let path = path.to_string_lossy().into_owned();
        let mut reopened = SessionManager::open(&path, Some(&dir), None, None).expect("open");
        reopened.append_message(json!({ "role": "user", "content": "continue", "timestamp": 3 }));
        reopened.append_message(json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "hello"}],
            "usage": { "input": 3, "output": 4, "cacheRead": 5, "cacheWrite": 6, "cost": { "total": 0.5 } },
            "stopReason": "stop",
            "timestamp": 2,
        }));
        reopened.dispose();
        let first = load_entries_from_file(&path)
            .into_iter()
            .next()
            .expect("header");
        assert!(first.get("engineVersion").is_none(), "{first}");
    }

    /// senpi#3904 (fc4e6459de): an entry another writer appended after a torn fragment on the same
    /// line still loads; the fragment itself is skipped.
    #[test]
    fn loads_an_entry_appended_after_a_torn_fragment() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let a = json!({ "type": "custom", "id": "a", "parentId": null, "timestamp": "t", "customType": "fixture", "data": "a" });
        let torn_full = serialize_entry(
            &json!({ "type": "custom", "id": "torn", "parentId": null, "timestamp": "t", "customType": "fixture", "data": { "nested": { "kept": false } } }),
        );
        let b = json!({ "type": "custom", "id": "b", "parentId": "a", "timestamp": "t", "customType": "fixture", "data": { "x": 1 } });
        let path = tmp.path().join("torn.jsonl");
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n{}{}\n\n",
                serialize_entry(&header(
                    "legacy",
                    Some(CURRENT_SESSION_VERSION),
                    dir.as_str()
                )),
                serialize_entry(&a),
                &torn_full[..60],
                serialize_entry(&b),
            ),
        )
        .expect("write torn fixture");
        let entries = load_entries_from_file(path.to_str().expect("path"));
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert_eq!(entries[1], a);
        assert_eq!(entries[2], b);
    }

    #[test]
    fn fork_from_copies_source_entries_into_a_new_session_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let source_dir = tmp.path().join("source");
        let target_dir = tmp.path().join("target");
        std::fs::create_dir_all(&source_dir).expect("source dir");
        std::fs::create_dir_all(&target_dir).expect("target dir");
        let source_file = source_dir.join("source-session.jsonl");
        std::fs::write(
            &source_file,
            format!(
                "{}\n{}\n",
                serialize_entry(&header("source", Some(3), dir.as_str())),
                serialize_entry(
                    &json!({ "type": "message", "id": "entry-1", "message": { "role": "user" } })
                )
            ),
        )
        .expect("write source");
        let mut forked = SessionManager::fork_from(
            source_file.to_str().expect("source path"),
            target_dir.to_str().expect("target path"),
            Some(target_dir.to_str().expect("target dir")),
            Some(NewSessionOptions {
                id: Some("forked-session".to_owned()),
                ..Default::default()
            }),
        )
        .expect("fork");
        let forked_file = forked.session_file().expect("forked session file");
        let entries = load_entries_from_file(forked_file);
        assert_eq!(
            entries
                .first()
                .and_then(|entry| entry.get("parentSession"))
                .and_then(Value::as_str),
            Some(source_file.to_str().expect("source path"))
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.get("id").and_then(Value::as_str) == Some("entry-1"))
        );
        assert_eq!(
            entries
                .first()
                .and_then(|entry| entry.get("cwd"))
                .and_then(Value::as_str),
            Some(target_dir.to_str().expect("target path"))
        );
        forked.dispose();
    }

    // senpi#5930 custom-session-id.test.ts: a fork id ending in a separator is refused before the session folder
    // is created.
    #[test]
    fn fork_from_rejects_an_id_ending_in_a_separator_before_creating_the_session_folder() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let source_file = tmp.path().join("source.jsonl");
        std::fs::write(
            &source_file,
            format!(
                "{}\n",
                serialize_entry(&header("source-session-id", Some(3), dir.as_str()))
            ),
        )
        .expect("write source");
        let target_dir = tmp.path().join("not-yet-created");
        let (source, target) = (
            source_file.to_string_lossy().into_owned(),
            target_dir.to_string_lossy().into_owned(),
        );
        let forked = std::panic::catch_unwind(|| {
            SessionManager::fork_from(
                &source,
                &dir,
                Some(&target),
                Some(NewSessionOptions {
                    id: Some("copy-".to_owned()),
                    ..Default::default()
                }),
            )
        });
        assert!(forked.is_err());
        assert!(!target_dir.exists());
    }

    #[test]
    fn fork_from_forks_a_headerless_source_and_names_what_it_refuses() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target_dir = tmp.path().join("target");
        std::fs::create_dir_all(&target_dir).expect("target dir");
        let target = target_dir.to_string_lossy().into_owned();
        let headerless = tmp.path().join("headerless.jsonl");
        std::fs::write(
            &headerless,
            "{\"type\":\"message\",\"id\":\"a\",\"parentId\":null,\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
        )
        .expect("write");
        let mut forked =
            SessionManager::fork_from(&headerless.to_string_lossy(), &target, Some(&target), None)
                .expect("headerless fork");
        let entries = load_entries_from_file(forked.session_file().expect("file"));
        assert_eq!(entry_type(&entries[0]), "session");
        assert!(entries.iter().any(|entry| entry["id"] == "a"));
        forked.dispose();

        let empty = tmp.path().join("empty.jsonl");
        std::fs::write(&empty, "\n").expect("write");
        let error =
            SessionManager::fork_from(&empty.to_string_lossy(), &target, Some(&target), None)
                .expect_err("empty refused");
        assert!(error.contains("source session file is empty or has no readable entries"));
        let other = tmp.path().join("package.json");
        std::fs::write(&other, "{\"name\":\"x\"}\n").expect("write");
        let error =
            SessionManager::fork_from(&other.to_string_lossy(), &target, Some(&target), None)
                .expect_err("not a session refused");
        assert!(error.contains("source file is not a session file"));
    }

    #[test]
    fn opening_a_session_with_a_torn_tail_backs_it_up_and_reports_it_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("s.jsonl");
        let header = serialize_entry(
            &json!({ "type": "session", "version": CURRENT_SESSION_VERSION, "id": "s", "timestamp": "2026-01-01T00:00:00.000Z", "cwd": "/tmp" }),
        );
        std::fs::write(&path, format!("{header}\n{{\"type\":\"mess")).expect("torn");
        let mut manager =
            SessionManager::open(&path.to_string_lossy(), None, None, None).expect("open");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            format!("{header}\n")
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        manager.on_recovery(RecoveryListener(Arc::new(
            move |recovery: &crate::session_write_recovery::SessionRecovery| {
                sink.lock().expect("seen").push(recovery.clone());
            },
        )));
        let seen = seen.lock().expect("seen").clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].cause,
            crate::session_write_recovery::SessionRecoveryCause::Unknown
        );
        assert_eq!(
            std::fs::read_to_string(&seen[0].backup_path).expect("backup"),
            "{\"type\":\"mess"
        );
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        assert_eq!(load_entries_from_file(&path.to_string_lossy()).len(), 3);
    }

    #[test]
    fn a_failed_append_marks_the_tail_and_the_next_append_sets_the_fragment_aside() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut manager = SessionManager::create(
            &tmp.path().to_string_lossy(),
            Some(&tmp.path().to_string_lossy()),
            None,
        );
        let path = PathBuf::from(manager.session_file().expect("file"));
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        // A write the disk cut short, as a failed flushed append leaves it.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open");
        file.write_all(b"{\"type\":\"mess").expect("fragment");
        manager.tail_may_be_torn = true;
        manager.torn_tail_cause = crate::session_write_recovery::SessionRecoveryCause::DiskFull;
        manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 3 }));
        assert_eq!(load_entries_from_file(&path.to_string_lossy()).len(), 4);
        assert_eq!(manager.pending_recoveries.len(), 1);
        assert!(
            manager.pending_recoveries[0]
                .notice
                .contains("the disk was full")
        );
    }

    #[test]
    fn message_id_identifies_the_written_bytes_with_or_without_a_journal() {
        use crate::session_transcript_journal::TranscriptTransition;
        for journaled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().to_str().unwrap();
            let mut manager = SessionManager::create(cwd, Some(cwd), None);
            let seed = manager.append_message(json!({"role":"assistant","content":[]}));
            if journaled {
                assert!(!manager.begin_transcript_journal().is_empty());
            }
            let carrier = crate::session_recovery_identity::RecoveryCarrier {
                message_id: "message-owner".into(),
                epoch: "owner-epoch".into(),
                durable_entry_id: None,
            };
            let body = json!({"role":"user","content":"appended","timestamp":9});
            let id = manager
                .append_owned_message_id(
                    body.clone(),
                    Some(maho_ext_api::InputSource::Rpc),
                    Some(&carrier),
                )
                .unwrap();
            let disk = std::fs::read_to_string(manager.session_file().unwrap()).unwrap();
            let line = disk.lines().next_back().unwrap();
            let entry: Value = serde_json::from_str(line).unwrap();
            assert_eq!(entry["id"], id);
            assert_eq!(entry["parentId"], seed["id"]);
            assert_ne!(entry["id"], entry["parentId"]);
            assert_eq!(entry["inputSource"], "rpc");
            assert_eq!(entry["message"], body);
            let transitions = manager.drain_transcript();
            eprintln!(
                "RP2_OWNER {}",
                serde_json::json!({"tag": "append", "argv": maho_support::args_lossy().collect::<Vec<_>>(), "exe": std::env::current_exe().expect("current test executable"), "data": {"disk":line,"id":id,"parent":seed["id"],"journaled":journaled,"transitions":transitions}})
            );
            if journaled {
                let [
                    TranscriptTransition::Append {
                        id: journal_id,
                        entry: Some(bytes),
                        owning_message_id,
                        recovery_epoch,
                        ..
                    },
                ] = transitions.as_slice()
                else {
                    panic!("expected one journaled append");
                };
                assert_eq!(journal_id, &id);
                assert_eq!(bytes, line);
                assert_eq!(owning_message_id.as_ref(), Some(&carrier.message_id));
                assert_eq!(recovery_epoch.as_ref(), Some(&carrier.epoch));
            } else {
                assert!(transitions.is_empty());
            }
        }
    }

    #[test]
    fn the_transcript_journal_records_appends_leaves_and_replacements() {
        use crate::session_transcript_journal::TranscriptTransition;
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let snapshot = manager.begin_transcript_journal();
        assert!(matches!(
            snapshot.first(),
            Some(TranscriptTransition::Replace { base: None })
        ));
        assert!(matches!(
            snapshot.last(),
            Some(TranscriptTransition::Leaf { leaf_id: None })
        ));
        let carrier = crate::session_recovery_identity::RecoveryCarrier {
            message_id: "m1".into(),
            epoch: "e1".into(),
            durable_entry_id: None,
        };
        let entry = manager.append_owned_message_with_recovery(
            json!({ "role": "user", "content": "hi" }),
            None,
            Some(&carrier),
        );
        assert!(
            entry.get("owningMessageId").is_none(),
            "record bytes are unchanged"
        );
        manager.reset_leaf();
        let drained = manager.drain_transcript();
        assert_eq!(drained.len(), 2);
        let TranscriptTransition::Append {
            id,
            entry: Some(bytes),
            owning_message_id,
            recovery_epoch,
            ..
        } = &drained[0]
        else {
            panic!("append");
        };
        assert_eq!(Some(id.as_str()), entry["id"].as_str());
        assert_eq!(bytes, &serialize_entry(&entry));
        assert_eq!(owning_message_id.as_deref(), Some("m1"));
        assert_eq!(recovery_epoch.as_deref(), Some("e1"));
        assert_eq!(drained[1], TranscriptTransition::Leaf { leaf_id: None });
        assert!(manager.drain_transcript().is_empty());
        manager.new_session(None);
        assert!(matches!(
            manager.drain_transcript().first(),
            Some(TranscriptTransition::Replace { .. })
        ));
    }

    #[test]
    fn fork_from_writes_boundary_and_fork_provenance_returns_it_after_reopen() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let source_dir = tmp.path().join("source");
        let target_dir = tmp.path().join("target");
        std::fs::create_dir_all(&source_dir).expect("source dir");
        std::fs::create_dir_all(&target_dir).expect("target dir");
        let source_file = source_dir.join("source-session.jsonl");
        std::fs::write(
            &source_file,
            format!(
                "{}\n{}\n{}\n",
                serialize_entry(&header("source", Some(3), dir.as_str())),
                serialize_entry(&json!({ "type": "message", "id": "entry-1", "message": { "role": "user" } })),
                serialize_entry(&json!({ "type": "message", "id": "entry-2", "message": { "role": "assistant" } })),
            ),
        )
        .expect("write source");

        let mut forked = SessionManager::fork_from(
            source_file.to_str().expect("source path"),
            target_dir.to_str().expect("target path"),
            Some(target_dir.to_str().expect("target dir")),
            Some(NewSessionOptions {
                id: Some("forked-session".to_owned()),
                ..Default::default()
            }),
        )
        .expect("fork");
        let forked_file = forked
            .session_file()
            .expect("forked session file")
            .to_owned();

        // Check header directly
        let entries = load_entries_from_file(&forked_file);
        assert_eq!(
            entries
                .first()
                .and_then(|entry| entry.get("forkedFromLeafId"))
                .and_then(Value::as_str),
            Some("entry-2")
        );

        // Check fork_provenance on live manager
        let prov = forked.fork_provenance().expect("fork provenance");
        assert_eq!(
            prov.parent_session,
            source_file.to_str().expect("source path")
        );
        assert_eq!(prov.inherited_through_entry_id.as_deref(), Some("entry-2"));
        forked.dispose();

        // Reopen and check fork_provenance again
        let mut reopened = SessionManager::open(
            &forked_file,
            Some(target_dir.to_str().expect("target dir")),
            Some(target_dir.to_str().expect("target path")),
            None,
        )
        .expect("reopen");
        let prov_reopened = reopened
            .fork_provenance()
            .expect("reopened fork provenance");
        assert_eq!(
            prov_reopened.parent_session,
            source_file.to_str().expect("source path")
        );
        assert_eq!(
            prov_reopened.inherited_through_entry_id.as_deref(),
            Some("entry-2")
        );
        reopened.dispose();

        // Old fork without forkedFromLeafId:
        let old_fork_file = target_dir.join("old-fork.jsonl");
        std::fs::write(
            &old_fork_file,
            format!(
                "{}\n{}\n",
                serialize_entry(&json!({
                    "type": "session",
                    "version": 3,
                    "id": "old-fork",
                    "timestamp": "2026-09-24T01:49:15.521Z",
                    "cwd": target_dir.to_str().expect("target path"),
                    "parentSession": source_file.to_str().expect("source path"),
                })),
                serialize_entry(
                    &json!({ "type": "message", "id": "entry-1", "message": { "role": "user" } })
                ),
            ),
        )
        .expect("write old fork");
        let mut old_mgr = SessionManager::open(
            old_fork_file.to_str().expect("old fork file"),
            Some(target_dir.to_str().expect("target dir")),
            Some(target_dir.to_str().expect("target path")),
            None,
        )
        .expect("open old");
        let old_prov = old_mgr.fork_provenance().expect("old fork provenance");
        assert_eq!(
            old_prov.inherited_through_entry_id.as_deref(),
            Some("entry-1")
        );
        old_mgr.dispose();

        // Old fork with unreadable parent:
        let broken_parent_fork_file = target_dir.join("broken-parent-fork.jsonl");
        std::fs::write(
            &broken_parent_fork_file,
            format!(
                "{}\n{}\n",
                serialize_entry(&json!({
                    "type": "session",
                    "version": 3,
                    "id": "broken-fork",
                    "timestamp": "2026-09-24T01:49:15.521Z",
                    "cwd": target_dir.to_str().expect("target path"),
                    "parentSession": "/nonexistent/parent/session.jsonl",
                })),
                serialize_entry(
                    &json!({ "type": "message", "id": "entry-1", "message": { "role": "user" } })
                ),
            ),
        )
        .expect("write broken fork");
        let mut broken_mgr = SessionManager::open(
            broken_parent_fork_file.to_str().expect("broken fork file"),
            Some(target_dir.to_str().expect("target dir")),
            Some(target_dir.to_str().expect("target path")),
            None,
        )
        .expect("open broken");
        assert!(broken_mgr.fork_provenance().is_none());
        broken_mgr.dispose();
    }

    #[test]
    fn dispose_keeps_blobs_while_another_writer_is_live_and_last_writer_cleans_them() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let options = Some(NewSessionOptions {
            id: Some("shared-session".to_owned()),
            ..Default::default()
        });
        let mut first = SessionManager::create(&dir, Some(&dir), options.clone());
        first.append_message(json!({"role":"assistant","content":[]}));
        let session_file = first.session_file().expect("session file").to_owned();
        let mut second =
            SessionManager::open(&session_file, Some(&dir), Some(&dir), None).expect("open");
        let blobs = Path::new(&dir)
            .join("resident-blobs")
            .join("shared-session");
        std::fs::create_dir_all(&blobs).expect("blob directory");
        std::fs::write(blobs.join("blob"), b"resident").expect("blob");
        first.dispose();
        assert!(blobs.join("blob").exists());
        second.dispose();
        assert!(!blobs.exists());
    }

    #[test]
    fn buffers_entries_until_the_first_assistant_message() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(json!({ "role": "user", "content": "hi", "timestamp": 1 }));
        let session_file = manager.session_file().expect("session file").to_owned();
        assert!(!Path::new(&session_file).exists());
        manager.append_message(
            json!({ "role": "assistant", "content": [], "stopReason": "stop", "timestamp": 2 }),
        );
        let content = std::fs::read_to_string(&session_file).expect("read");
        assert_eq!(content.lines().count(), 3);
        assert!(manager.is_flushed());
    }

    #[test]
    fn migrates_v1_to_v2_with_tree_ids_and_first_kept_entry_id() {
        let mut entries = vec![
            header("sess", None, "/w"),
            json!({ "type": "message", "timestamp": "2026-09-24T01:00:00.000Z", "message": { "role": "user", "content": "a" } }),
            json!({ "type": "message", "timestamp": "2026-09-24T01:00:01.000Z", "message": { "role": "assistant", "content": [] } }),
            json!({ "type": "compaction", "timestamp": "2026-09-24T01:00:02.000Z", "summary": "s", "firstKeptEntryIndex": 2, "tokensBefore": 10 }),
        ];
        assert!(migrate_to_current_version(&mut entries));
        assert_eq!(entries[0]["version"], 3);
        assert!(entries[1]["id"].is_string());
        assert_eq!(entries[1]["parentId"], Value::Null);
        assert_eq!(entries[2]["parentId"], entries[1]["id"]);
        assert_eq!(entries[3]["parentId"], entries[2]["id"]);
        assert_eq!(entries[3]["firstKeptEntryId"], entries[2]["id"]);
        assert!(entries[3].get("firstKeptEntryIndex").is_none());
        assert_eq!(entries[3]["version"], Value::Null);
    }

    #[test]
    fn migrates_v2_to_v3_and_renames_hook_message() {
        let mut entries = vec![
            header("sess", Some(2), "/w"),
            json!({ "type": "message", "id": "a", "parentId": null, "timestamp": "t", "message": { "role": "hookMessage", "content": "x" } }),
        ];
        assert!(migrate_to_current_version(&mut entries));
        assert_eq!(entries[0]["version"], 3);
        assert_eq!(entries[1]["message"]["role"], "custom");
    }

    #[test]
    fn a_v3_file_is_not_migrated_again() {
        let mut entries = vec![header("sess", Some(3), "/w")];
        assert!(!migrate_to_current_version(&mut entries));
        assert_eq!(entries[0]["version"], 3);
    }

    #[test]
    fn opening_a_v2_file_rewrites_it_at_version_3() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("2026-09-24T01-00-00-000Z_sess.jsonl");
        let lines = [
            r#"{"type":"session","version":2,"id":"sess","timestamp":"2026-09-24T01:00:00.000Z","cwd":"/w"}"#,
            r#"{"type":"message","id":"a","parentId":null,"timestamp":"2026-09-24T01:00:01.000Z","message":{"role":"hookMessage","content":"x"}}"#,
        ];
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).expect("write");
        let manager = SessionManager::open(
            &path.to_string_lossy(),
            Some(&tmp.path().to_string_lossy()),
            None,
            None,
        )
        .expect("open");
        assert_eq!(manager.header().expect("header")["version"], 3);
        let rewritten = std::fs::read_to_string(&path).expect("read");
        assert!(rewritten.contains("\"version\":3"));
        assert!(rewritten.contains("\"role\":\"custom\""));
        assert_eq!(manager.session_id(), "sess");
        let expected_cwd = if cfg!(windows) { "W:\\" } else { "/w" };
        assert_eq!(manager.cwd(), expected_cwd);
    }

    // senpi#8483: a directory that takes no temp file defers the migration; the ids it generated are not on disk,
    // so an append would leave a file whose parents do not exist.
    #[cfg(unix)]
    #[test]
    fn a_migration_the_directory_refuses_is_deferred_and_blocks_appends() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("2026-09-24T01-00-00-000Z_sess.jsonl");
        let original = concat!(
            r#"{"type":"session","version":2,"id":"sess","timestamp":"2026-09-24T01:00:00.000Z","cwd":"/w"}"#,
            "\n",
            r#"{"type":"message","id":"a","parentId":null,"timestamp":"2026-09-24T01:00:01.000Z","message":{"role":"hookMessage","content":"x"}}"#,
            "\n",
            r#"{"type":"message","id":"b","parentId":"a","timestamp":"2026-09-24T01:00:02.000Z","message":{"role":"user","content":"kept"}}"#,
            "\n",
            r#"{"type":"compaction","id":"c","parentId":"b","timestamp":"2026-09-24T01:00:03.000Z","summary":"sum","firstKeptEntryId":"b","tokensBefore":7}"#,
            "\n",
        );
        std::fs::write(&path, original).expect("write");
        // Opened before the directory lost write access: without its holder directory the open itself is refused.
        std::fs::create_dir_all(tmp.path().join("session-holders").join("sess")).expect("holders");
        let mode = |mode| {
            std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(mode))
                .expect("chmod");
        };
        mode(0o555);
        let opened = SessionManager::open(
            &path.to_string_lossy(),
            Some(&tmp.path().to_string_lossy()),
            None,
            None,
        )
        .map(|mut manager| {
            let version = manager.header().expect("header")["version"].clone();
            // The history before the compaction is read from the migrated mirror, not from the old file.
            assert_eq!(manager.entries()[0]["message"]["role"], "custom");
            manager.append_message(json!({"role": "user", "content": "next", "timestamp": 1}));
            let refused = manager.last_persistence_error().map(str::to_owned);
            (version, refused)
        });
        mode(0o755);
        let (version, refused) = opened.expect("readers get the migrated view");
        assert_eq!(version, 3);
        assert!(
            refused
                .as_deref()
                .is_some_and(|error| error.starts_with("Session migration deferred.")),
            "{refused:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).expect("read"), original);
    }

    #[test]
    fn build_session_context_follows_the_leaf_path_and_the_latest_compaction() {
        let entries = vec![
            json!({ "type": "message", "id": "a", "parentId": null, "timestamp": "t1", "message": { "role": "user", "content": "one" } }),
            json!({ "type": "message", "id": "b", "parentId": "a", "timestamp": "t2", "message": { "role": "assistant", "content": [], "provider": "anthropic", "model": "claude", "stopReason": "stop" } }),
            json!({ "type": "message", "id": "c", "parentId": "b", "timestamp": "t3", "message": { "role": "user", "content": "two" } }),
            json!({ "type": "compaction", "id": "d", "parentId": "c", "timestamp": "t4", "summary": "sum", "firstKeptEntryId": "c", "tokensBefore": 7 }),
            json!({ "type": "message", "id": "e", "parentId": "d", "timestamp": "t5", "message": { "role": "user", "content": "three" } }),
        ];
        let context = build_session_context(&entries, None);
        assert_eq!(context.messages.len(), 3);
        assert_eq!(context.messages[0]["role"], "compactionSummary");
        assert_eq!(context.messages[0]["summary"], "sum");
        assert_eq!(context.messages[1]["content"], "two");
        assert_eq!(context.messages[2]["content"], "three");
        assert_eq!(
            context.model,
            Some(("anthropic".to_owned(), "claude".to_owned()))
        );
        let branch = build_context_entries(&entries, Some("b"));
        assert_eq!(branch.len(), 2);
        assert_eq!(branch[0]["id"], "a");
        assert!(build_context_entries(&entries, Some("")).is_empty());
    }

    #[test]
    fn build_session_context_stamps_each_message_with_its_entry_id() {
        let entries = vec![
            json!({ "type": "message", "id": "a", "parentId": null, "timestamp": "t1", "message": { "role": "user", "content": "one" } }),
            json!({ "type": "model_change", "id": "b", "parentId": "a", "timestamp": "t2", "provider": "anthropic", "modelId": "opus" }),
            json!({ "type": "compaction", "id": "c", "parentId": "b", "timestamp": "t3", "summary": "sum", "firstKeptEntryId": "a", "tokensBefore": 7 }),
            json!({ "type": "message", "id": "d", "parentId": "c", "timestamp": "t4", "message": { "role": "user", "content": "two" } }),
        ];
        let context = build_session_context(&entries, None);
        assert_eq!(
            context.entry_ids,
            vec!["c".to_owned(), "a".to_owned(), "d".to_owned()]
        );
        assert!(
            context
                .messages
                .iter()
                .all(|message| message.get("id").is_none())
        );
    }

    #[test]
    fn omit_unsafe_checkpoint_repairs_only_its_retained_messages() {
        let unsafe_result = json!({ "role": "toolResult", "toolCallId": "t", "toolName": "read", "content": [{ "type": "image", "mimeType": "image/png" }], "isError": false, "timestamp": 2 });
        let call = json!({ "role": "assistant", "content": [{ "type": "toolCall", "id": "t", "name": "read", "arguments": {} }], "timestamp": 1 });
        let build = |policy: Option<&str>| {
            let details = policy.map_or(
                Value::Null,
                |policy| json!({ "retainedMessagePolicy": policy }),
            );
            let entries = vec![
                json!({ "type": "message", "id": "a", "parentId": null, "timestamp": "t1", "message": { "role": "user", "content": "task", "timestamp": 0 } }),
                json!({ "type": "message", "id": "b", "parentId": "a", "timestamp": "t2", "message": call }),
                json!({ "type": "message", "id": "c", "parentId": "b", "timestamp": "t3", "message": unsafe_result }),
                json!({ "type": "compaction", "id": "d", "parentId": "c", "timestamp": "t4", "summary": "s", "firstKeptEntryId": "a", "tokensBefore": 1, "details": details }),
                json!({ "type": "message", "id": "e", "parentId": "d", "timestamp": "t5", "message": { "role": "toolResult", "toolCallId": "later", "toolName": "read", "content": [{ "type": "image", "mimeType": "image/png" }], "isError": false, "timestamp": 9 } }),
            ];
            build_session_context(&entries, None)
        };
        let plain = build(None);
        assert_eq!(plain.messages[3], unsafe_result);
        let repaired = build(Some("omit-unsafe-v1"));
        assert_eq!(repaired.entry_ids, plain.entry_ids);
        // The retained assistant is unsafe (bare envelope), so it and its result are omitted together.
        assert_eq!(repaired.messages[2]["role"], "user");
        assert_eq!(repaired.messages[3]["role"], "user");
        // Messages after the checkpoint keep their normal semantics.
        assert_eq!(repaired.messages[4], plain.messages[4]);
    }

    #[test]
    fn a_fallback_window_restores_the_primary_model_and_thinking_level() {
        let entries = vec![
            json!({ "type": "thinking_level_change", "id": "a", "parentId": null, "timestamp": "t", "thinkingLevel": "high" }),
            json!({ "type": "model_change", "id": "b", "parentId": "a", "timestamp": "t", "provider": "anthropic", "modelId": "opus" }),
            json!({ "type": "model_change", "id": "c", "parentId": "b", "timestamp": "t", "provider": "google", "modelId": "flash", "reason": "fallback", "originalProvider": "anthropic", "originalModelId": "opus" }),
            json!({ "type": "thinking_level_change", "id": "d", "parentId": "c", "timestamp": "t", "thinkingLevel": "low" }),
        ];
        let context = build_session_context(&entries, None);
        assert_eq!(
            context.model,
            Some(("anthropic".to_owned(), "opus".to_owned()))
        );
        assert_eq!(context.thinking_level, "high");
        let mut reverted = entries.clone();
        reverted.push(json!({ "type": "model_change", "id": "e", "parentId": "d", "timestamp": "t", "provider": "anthropic", "modelId": "opus", "reason": "fallback-revert" }));
        assert_eq!(
            build_session_context(&reverted, None).thinking_level,
            "high"
        );
    }

    #[test]
    fn an_assistant_message_from_another_provider_restores_the_model() {
        let entries = vec![
            json!({ "type": "model_change", "id": "a", "parentId": null, "timestamp": "t", "provider": "anthropic", "modelId": "opus" }),
            json!({ "type": "message", "id": "b", "parentId": "a", "timestamp": "t", "message": { "role": "assistant", "content": [], "provider": "google", "model": "flash", "stopReason": "stop" } }),
            json!({ "type": "message", "id": "c", "parentId": "b", "timestamp": "t", "message": { "role": "assistant", "content": [], "provider": "anthropic", "model": "opus-wire", "stopReason": "stop" } }),
        ];
        assert_eq!(
            build_session_context(&entries, None).model,
            Some(("anthropic".to_owned(), "opus-wire".to_owned()))
        );
    }

    #[test]
    fn entries_missing_their_content_project_an_empty_array() {
        let entry = json!({ "type": "message", "id": "a", "parentId": null, "timestamp": "t", "message": { "role": "user", "content": null } });
        let messages = session_entry_to_context_messages(&entry);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["content"], Value::Array(Vec::new()));
        let custom = json!({ "type": "custom", "id": "b", "parentId": null, "timestamp": "t", "customType": "x" });
        assert!(session_entry_to_context_messages(&custom).is_empty());
    }

    #[test]
    fn labels_and_session_names_track_the_latest_entry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let first =
            manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager
            .append_label(first["id"].as_str().unwrap_or_default(), Some("start"))
            .expect("label");
        assert_eq!(
            manager.label(first["id"].as_str().unwrap_or_default()),
            Some("start")
        );
        manager
            .append_label(first["id"].as_str().unwrap_or_default(), None)
            .expect("label");
        assert_eq!(
            manager.label(first["id"].as_str().unwrap_or_default()),
            None
        );
        manager.append_session_info(Some("  named  "));
        assert_eq!(manager.session_name(), Some("named"));
        manager.append_session_info(Some("   "));
        assert_eq!(manager.session_name(), None);
    }

    #[test]
    fn an_empty_label_clears_like_no_label_and_stays_cleared_after_reload() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let first =
            manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        let id = first["id"].as_str().unwrap_or_default().to_owned();
        manager.append_label(&id, Some("start")).expect("label");
        manager.append_label(&id, Some("")).expect("clear");
        assert_eq!(manager.label(&id), None);
        let session_file = manager.session_file().expect("session file").to_owned();
        let reopened = SessionManager::open(&session_file, Some(&dir), None, None).expect("open");
        assert_eq!(reopened.label(&id), None);
    }

    #[test]
    fn open_derives_the_session_dir_from_the_file_and_terminates_the_last_line() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let custom = tmp.path().join("custom");
        std::fs::create_dir_all(&custom).expect("dir");
        let path = custom.join("s.jsonl");
        let header = serialize_entry(
            &json!({ "type": "session", "version": CURRENT_SESSION_VERSION, "id": "s", "timestamp": "2026-01-01T00:00:00.000Z", "cwd": "/tmp" }),
        );
        std::fs::write(&path, &header).expect("unterminated header");
        let mut manager =
            SessionManager::open(&path.to_string_lossy(), None, None, None).expect("open");
        assert_eq!(manager.session_dir(), custom.to_string_lossy());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            format!("{header}\n")
        );
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        assert_eq!(load_entries_from_file(&path.to_string_lossy()).len(), 3);
    }

    #[test]
    fn session_names_collapse_line_breaks_and_labels_require_an_existing_target() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let entry = manager.append_session_info(Some(" first\r\n\nsecond "));
        assert_eq!(entry["name"], "first second");
        assert_eq!(manager.session_name(), Some("first second"));
        assert_eq!(
            manager.append_label("missing", Some("x")),
            Err("Entry missing not found".to_owned())
        );
    }

    #[test]
    fn tree_children_follow_parent_ids() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let root =
            manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        let root_id = root["id"].as_str().unwrap_or_default().to_owned();
        manager.set_leaf(Some(&root_id)).expect("leaf");
        let left =
            manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        manager.set_leaf(Some(&root_id)).expect("leaf");
        let right =
            manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 3 }));
        let trees = manager.get_tree();
        assert_eq!(trees.len(), 1);
        let tree = &trees[0];
        assert_eq!(tree.entry["id"], root_id);
        assert_eq!(tree.children.len(), 2);
        assert_eq!(tree.children[0].entry["id"], left["id"]);
        assert_eq!(tree.children[1].entry["id"], right["id"]);
        assert_eq!(
            manager.leaf_id(),
            Some(right["id"].as_str().unwrap_or_default())
        );
    }

    #[test]
    fn branching_rejects_unknown_ids_and_summaries_record_the_abandoned_leaf() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let root =
            manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        let root_id = root["id"].as_str().unwrap_or_default().to_owned();
        let leaf =
            manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 2 }));
        assert_eq!(
            manager.set_leaf(Some("missing")),
            Err("Entry missing not found".to_owned())
        );
        assert_eq!(manager.leaf_id(), leaf["id"].as_str());
        assert!(
            manager
                .branch_with_summary(Some("missing"), "s", None, None, None)
                .is_err()
        );
        let summary = manager
            .branch_with_summary(Some(&root_id), "s", None, None, None)
            .expect("summary");
        assert_eq!(summary["fromId"], leaf["id"]);
        assert_eq!(summary["parentId"], json!(root_id));
        manager.reset_leaf();
        let at_root = manager
            .branch_with_summary(None, "t", None, None, None)
            .expect("root summary");
        assert_eq!(at_root["fromId"], "root");
        assert_eq!(at_root["parentId"], Value::Null);
    }

    #[test]
    fn branched_sessions_keep_only_the_leaf_path_and_rechain_labels() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let previous = manager.session_file().unwrap_or_default().to_owned();
        let root =
            manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        let root_id = root["id"].as_str().unwrap_or_default().to_owned();
        let label = manager
            .append_label(&root_id, Some("start"))
            .expect("label");
        let answer =
            manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        let answer_id = answer["id"].as_str().unwrap_or_default().to_owned();
        manager.set_leaf(Some(&root_id)).expect("leaf");
        let abandoned =
            manager.append_message(json!({ "role": "user", "content": "x", "timestamp": 3 }));
        assert!(manager.create_branched_session("missing").is_err());
        let file = manager
            .create_branched_session(&answer_id)
            .expect("branch")
            .expect("file");
        assert_eq!(
            manager.header().expect("header")["parentSession"],
            json!(previous)
        );
        assert!(
            manager
                .entry(abandoned["id"].as_str().unwrap_or_default())
                .is_none()
        );
        assert!(
            manager
                .entry(label["id"].as_str().unwrap_or_default())
                .is_none()
        );
        assert_eq!(
            manager.entry(&answer_id).expect("answer")["parentId"],
            json!(root_id)
        );
        assert_eq!(manager.label(&root_id), Some("start"));
        assert_eq!(load_entries_from_file(&file).len(), 4);

        let mut memory = SessionManager::in_memory("/tmp", None, None);
        let kept = memory.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        memory.append_message(json!({ "role": "user", "content": "b", "timestamp": 2 }));
        assert_eq!(
            memory.create_branched_session(kept["id"].as_str().unwrap_or_default()),
            Ok(None)
        );
        assert_eq!(memory.entries().len(), 1);
        assert_eq!(memory.header().expect("header").get("parentSession"), None);
    }

    #[test]
    fn branched_sessions_of_a_trimmed_mirror_match_an_untrimmed_copy() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let copies = tempfile::tempdir().expect("copies");
        let copies_dir = copies.path().to_string_lossy().into_owned();
        let id = |entry: &Value| entry["id"].as_str().expect("id").to_owned();
        let without_header = |entries: Vec<Value>| -> Vec<Value> {
            entries
                .into_iter()
                .filter(|entry| entry_type(entry) != "session")
                .collect()
        };
        // 0: a message the trim drops, 1: `firstKeptEntryId`, 2: an entry after the compaction.
        for case in 0..3 {
            let mut manager = SessionManager::create(&dir, Some(&dir), None);
            let old =
                manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
            manager.append_message(
                json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
            );
            let kept = manager
                .append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
            manager.append_compaction("digest", &id(&kept), 10, None, None, None);
            let after = manager
                .append_message(json!({ "role": "user", "content": "after", "timestamp": 3 }));
            assert!(manager.mirror_trimmed, "case {case}: the compaction trims");
            assert!(
                !manager.contains_entry(&id(&old)),
                "case {case}: old is trimmed"
            );
            let leaf = id(&[old, kept, after][case]);

            let copy = copies.path().join(format!("copy-{case}.jsonl"));
            std::fs::copy(manager.session_file().expect("session file"), &copy).expect("copy");
            let mut untrimmed =
                SessionManager::open(&copy.to_string_lossy(), Some(&copies_dir), None, None)
                    .expect("open copy");
            // `open` folds the mirror at the file's own last compaction (senpi#7762), so reload once
            // without that trim: the reference is the whole history, as a fork must read it.
            untrimmed.reload_from_disk().expect("reload copy untrimmed");
            assert!(!untrimmed.mirror_trimmed);

            let file = manager.create_branched_session(&leaf).expect("fork");
            let expected_file = untrimmed.create_branched_session(&leaf).expect("fork copy");
            assert!(
                !manager.mirror_trimmed,
                "case {case}: the fork is untrimmed"
            );
            assert_eq!(manager.trimmed_entry_count, 0);
            assert_eq!(manager.full_entry_count, untrimmed.full_entry_count);
            assert_eq!(manager.verbatim_from_count, untrimmed.verbatim_from_count);
            assert_eq!(manager.is_flushed(), untrimmed.is_flushed());
            // Whole-history readers, before any flush in the case that defers it.
            assert_eq!(manager.entries(), untrimmed.entries(), "case {case}");
            assert_eq!(manager.entries().len(), 2 * case + 1, "case {case}");
            assert_eq!(manager.current_context(), untrimmed.current_context());
            assert_eq!(
                manager.entries_of_types(&["message"]),
                untrimmed.entries_of_types(&["message"])
            );
            if manager.is_flushed() {
                assert_eq!(
                    without_header(load_entries_from_file(&file.expect("file"))),
                    without_header(load_entries_from_file(&expected_file.expect("file"))),
                    "case {case}"
                );
            } else {
                assert_eq!(
                    case, 0,
                    "only the fork before any assistant defers its write"
                );
            }
        }
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        let kept =
            manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 2 }));
        manager.append_compaction("digest", &id(&kept), 10, None, None, None);
        assert!(manager.mirror_trimmed);
        assert_eq!(
            manager.create_branched_session("missing"),
            Err("Entry missing not found".to_owned())
        );
    }

    #[test]
    fn branch_queries_follow_the_current_leaf() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let info = manager.append_session_info(Some("n"));
        assert!(!manager.has_context_messages());
        let thinking = manager.append_thinking_level_change("high", None);
        assert!(manager.has_thinking_level_changes());
        let message =
            manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        assert!(manager.has_context_messages());
        manager.append_compaction(
            "s",
            message["id"].as_str().unwrap_or_default(),
            1,
            None,
            None,
            None,
        );
        assert_eq!(manager.count_compactions(), 1);
        assert_eq!(
            manager.children(info["id"].as_str().unwrap_or_default()),
            vec![thinking.clone()]
        );
        assert!(
            manager.entry_order(message["id"].as_str().unwrap_or_default())
                > manager.entry_order(thinking["id"].as_str().unwrap_or_default())
        );
        manager.set_leaf(info["id"].as_str()).expect("leaf");
        assert!(!manager.has_context_messages());
        assert!(!manager.has_thinking_level_changes());
    }

    #[test]
    fn a_reset_leaf_yields_an_empty_current_context() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 2 }));
        assert_eq!(manager.current_context().messages.len(), 2);
        manager.reset_leaf();
        assert!(manager.current_context().messages.is_empty());
        assert!(manager.current_branch().is_empty());
        assert!(manager.current_context_entries().is_empty());
    }

    #[test]
    fn configuration_updates_carry_the_reasoning_effort_into_context() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let entry = manager.append_configuration_update("high");
        assert_eq!(entry["reasoning"], json!({ "effort": "high" }));
        let context = manager.current_context();
        assert_eq!(
            context.configuration_update,
            Some(json!({ "effort": "high" }))
        );
        assert_eq!(context.messages[0]["role"], "configurationUpdate");
    }

    #[test]
    fn rejected_model_changes_are_recorded_but_stay_out_of_context() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let mut budget = Map::new();
        budget.insert("contextWindow".to_owned(), Value::from(1000));
        let entry = manager.append_model_change_rejected(
            "p",
            "m",
            "context-budget",
            "too big",
            Some(budget),
        );
        assert_eq!(entry["type"], "model_change_rejected");
        assert_eq!(entry["modelId"], "m");
        assert_eq!(entry["contextWindow"], 1000);
        let context = manager.current_context();
        assert!(context.messages.is_empty());
        assert_eq!(context.model, None);
    }

    #[test]
    fn tree_returns_orphans_as_roots_and_sorts_children_by_timestamp() {
        let entries = vec![
            header("s", Some(3), "/tmp"),
            json!({ "type": "custom", "id": "root", "parentId": null, "timestamp": "2024-01-01T00:00:00.000Z", "customType": "x" }),
            json!({ "type": "custom", "id": "late", "parentId": "root", "timestamp": "2024-01-01T00:00:09.000Z", "customType": "x" }),
            json!({ "type": "custom", "id": "early", "parentId": "root", "timestamp": "2024-01-01T00:00:01.000Z", "customType": "x" }),
            json!({ "type": "custom", "id": "orphan", "parentId": "gone", "timestamp": "2024-01-01T00:00:02.000Z", "customType": "x" }),
        ];
        let manager = SessionManager::in_memory("/tmp", None, Some(entries));
        let trees = manager.get_tree();
        assert_eq!(
            trees
                .iter()
                .map(|node| node.entry["id"].clone())
                .collect::<Vec<_>>(),
            vec![json!("root"), json!("orphan")]
        );
        assert_eq!(
            trees[0]
                .children
                .iter()
                .map(|node| node.entry["id"].clone())
                .collect::<Vec<_>>(),
            vec![json!("early"), json!("late")]
        );
    }

    #[test]
    fn session_ids_are_validated() {
        assert_valid_session_id("abc-123_x.y");
        assert_valid_session_id("a");
        let result = std::panic::catch_unwind(|| assert_valid_session_id("-bad"));
        assert!(result.is_err());
        let result = std::panic::catch_unwind(|| assert_valid_session_id("bad-"));
        assert!(result.is_err());
        let result = std::panic::catch_unwind(|| assert_valid_session_id("bad/id"));
        assert!(result.is_err());
        let result = std::panic::catch_unwind(|| assert_valid_session_id(""));
        assert!(result.is_err());
    }

    #[test]
    fn default_session_dir_encodes_the_cwd() {
        let agent_dir = resolve_path(
            "/home/indo/.omo/agent",
            "/home/indo/.omo/agent",
            &PathInputOptions::default(),
        );
        let expected = Path::new(&agent_dir)
            .join("sessions")
            .join("--home-indo-piratetalk--")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            get_default_session_dir_path("/home/indo/piratetalk", "/home/indo/.omo/agent"),
            expected
        );
    }

    #[test]
    fn find_most_recent_session_filters_by_cwd_and_picks_the_newest() {
        use std::time::{Duration, SystemTime};
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let older = tmp.path().join("a.jsonl");
        let newer = tmp.path().join("b.jsonl");
        let other = tmp.path().join("c.jsonl");
        // Stamp explicit, ordered mtimes from ONE fixed base: "newest" must be decided by the
        // fixture, not by how finely the filesystem distinguishes two back-to-back writes (a
        // sub-millisecond tie made the overall-newest pick depend on readdir order), and never
        // by the wall clock (a clock jump between writes would reorder them).
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let write_at = |path: &std::path::Path, id: &str, cwd: &str, offset: Duration| {
            std::fs::write(
                path,
                format!("{}\n", serialize_entry(&header(id, Some(3), cwd))),
            )
            .expect("write");
            std::fs::File::options()
                .write(true)
                .open(path)
                .expect("open")
                .set_modified(base + offset)
                .expect("mtime");
        };
        write_at(&older, "old", &dir, Duration::from_secs(10));
        write_at(&newer, "new", &dir, Duration::from_secs(20));
        write_at(&other, "other", "/somewhere/else", Duration::from_secs(30));
        assert_eq!(
            find_most_recent_session(&dir, Some(&dir)).as_deref(),
            Some(newer.to_string_lossy().as_ref())
        );
        assert_eq!(
            find_most_recent_session(&dir, None).as_deref(),
            Some(other.to_string_lossy().as_ref())
        );
        assert_eq!(
            find_most_recent_session(&dir, Some("/somewhere/else")).as_deref(),
            Some(other.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn recent_session_finds_header_after_an_oversized_malformed_line() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let path = tmp.path().join("large-prefix.jsonl");
        let session_header = header("large-prefix", Some(3), &dir);
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n",
                "x".repeat(MAX_SESSION_HEADER_SCAN_BYTES + 1),
                serialize_entry(&session_header)
            ),
        )
        .expect("write");
        assert_eq!(
            find_most_recent_session(&dir, Some(&dir)).as_deref(),
            Some(path.to_string_lossy().as_ref())
        );
        let manager = SessionManager::open(&path.to_string_lossy(), Some(&dir), None, None)
            .expect("open session");
        assert_eq!(manager.session_id(), "large-prefix");
    }

    #[test]
    fn oversized_prefix_does_not_hide_an_invalid_first_record() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("invalid.jsonl");
        let session_header = header("later", Some(3), "/tmp");
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n{}\n",
                "x".repeat(MAX_SESSION_HEADER_SCAN_BYTES + 1),
                json!({"type":"message","id":"first"}),
                serialize_entry(&session_header)
            ),
        )
        .expect("write");
        assert_eq!(read_session_header(&path.to_string_lossy()), None);
    }

    #[test]
    fn cyclic_parent_ids_terminate_in_both_branch_readers() {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let entries = vec![
                json!({"type":"message","id":"a","parentId":"b","message":{"role":"user","content":"a","timestamp":1}}),
                json!({"type":"message","id":"b","parentId":"a","message":{"role":"user","content":"b","timestamp":2}}),
            ];
            let direct = build_session_path(&entries, Some("b"));
            let mut session_entries = vec![header("cycle", Some(3), "/tmp")];
            session_entries.extend(entries);
            let manager = SessionManager::in_memory("/tmp", None, Some(session_entries));
            let resident = manager.current_branch_of_types(&["message"]);
            send.send((direct, resident)).expect("receiver");
        });
        let (direct, resident) = receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("cyclic parent traversal must terminate");
        for branch in [direct, resident] {
            assert_eq!(branch.len(), 2);
            assert_eq!(branch[0]["id"], "a");
            assert_eq!(branch[1]["id"], "b");
        }
    }

    #[test]
    fn an_empty_existing_file_is_initialized_and_a_corrupt_one_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let empty = tmp.path().join("empty.jsonl");
        std::fs::write(&empty, "").expect("write");
        let manager = SessionManager::open(
            &empty.to_string_lossy(),
            Some(&dir),
            None,
            Some(NewSessionOptions {
                id: Some("kept-id".to_owned()),
                ..Default::default()
            }),
        )
        .expect("open");
        assert_eq!(manager.session_id(), "kept-id");
        assert_eq!(load_entries_from_file(&empty.to_string_lossy()).len(), 1);
        let corrupt = tmp.path().join("corrupt.jsonl");
        std::fs::write(&corrupt, "not json\n").expect("write");
        let error = SessionManager::open(&corrupt.to_string_lossy(), Some(&dir), None, None)
            .expect_err("corrupt session refused");
        assert_eq!(
            error,
            format!(
                "Session file is not a valid {} session: {}. Missing or invalid header; restore a backup or fork the remaining entries.",
                app_name(),
                corrupt.to_string_lossy()
            )
        );
        assert_eq!(
            std::fs::read_to_string(&corrupt).expect("unchanged"),
            "not json\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_file_whose_header_cannot_be_written_takes_no_append() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let empty = tmp.path().join("empty.jsonl");
        std::fs::write(&empty, "").expect("write");
        // The holder directory is made while the root is writable, as in the migration test above.
        std::fs::create_dir_all(tmp.path().join("session-holders").join("kept-id"))
            .expect("holders");
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o500))
            .expect("read-only dir");
        let mut manager = SessionManager::open(
            &empty.to_string_lossy(),
            Some(&dir),
            None,
            Some(NewSessionOptions {
                id: Some("kept-id".to_owned()),
                ..Default::default()
            }),
        )
        .expect("open");
        manager.append_message(json!({"role": "user", "content": "hi"}));
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700))
            .expect("restore");
        assert!(!manager.is_flushed());
        assert_eq!(std::fs::read_to_string(&empty).expect("unchanged"), "");
    }

    #[test]
    fn load_entries_from_file_rejects_a_file_without_a_header() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("x.jsonl");
        std::fs::write(
            &path,
            format!(
                "{}\n",
                serialize_entry(&json!({ "type": "message", "id": "a" }))
            ),
        )
        .expect("write");
        assert!(load_entries_from_file(&path.to_string_lossy()).is_empty());
        assert!(load_entries_from_file("/definitely/not/here.jsonl").is_empty());
    }

    #[test]
    fn usage_totals_track_the_latest_cache_hit_rate() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        assert_eq!(manager.usage_totals().latest_cache_hit_rate, None);
        manager.append_message(json!({ "role": "assistant", "content": [], "usage": { "input": 10, "output": 1, "cacheRead": 30, "cacheWrite": 0 } }));
        assert_eq!(manager.usage_totals().latest_cache_hit_rate, Some(75.0));
        let projected = manager.extension_usage_totals();
        let totals = manager.usage_totals();
        assert_eq!(projected["latestCacheHitRate"], json!(75.0));
        assert_eq!(projected["input"], json!(totals.input));
        assert_eq!(projected["output"], json!(totals.output));
        assert_eq!(projected["cacheRead"], json!(totals.cache_read));
        assert_eq!(projected["cacheWrite"], json!(totals.cache_write));
        assert_eq!(projected["cost"], json!(totals.cost));
        manager.append_message(json!({ "role": "assistant", "content": [], "usage": { "input": 0, "output": 1, "cacheRead": 0, "cacheWrite": 0 } }));
        assert_eq!(manager.usage_totals().latest_cache_hit_rate, None);
        assert_eq!(
            manager.extension_usage_totals()["latestCacheHitRate"],
            Value::Null
        );
    }

    #[test]
    fn every_persisted_write_path_reserves_the_session_file() {
        static RESERVED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let _ = crate::session_write_reservation::install_session_write_reservation(|path| {
            RESERVED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(path.to_owned());
        });
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let session_file = manager.session_file().expect("session file").to_owned();
        let count = |path: &str| {
            RESERVED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|reserved| reserved.as_str() == path)
                .count()
        };
        assert_eq!(count(&session_file), 1);
        manager.append_message(json!({ "role": "assistant", "content": [] }));
        let after_flush = count(&session_file);
        assert!(after_flush >= 3);
        manager.append_message(json!({ "role": "user", "content": "next", "timestamp": 2 }));
        assert_eq!(count(&session_file), after_flush + 1);
        let before_open = count(&session_file);
        drop(SessionManager::open(&session_file, Some(&dir), None, None).expect("open"));
        assert!(count(&session_file) >= before_open + 2);
    }

    #[test]
    fn large_strings_stay_resident_out_of_line_but_persist_and_read_in_full() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let large = "L".repeat(40 * 1024);
        let entry = manager.append_message(
            json!({ "role": "assistant", "content": [{ "type": "text", "text": large }] }),
        );
        let id = entry["id"].as_str().expect("id").to_owned();
        let resident = manager.file_entries.last().expect("resident entry");
        assert!(
            resident["message"]["content"][0]["text"]
                .as_str()
                .expect("text")
                .starts_with(crate::session_resident_store::RESIDENT_STRING_PREFIX)
        );
        assert_eq!(
            manager.entry(&id).expect("entry")["message"]["content"][0]["text"],
            Value::from(large.clone())
        );
        let persisted = load_entries_from_file(manager.session_file().expect("file"));
        assert_eq!(
            persisted.last().expect("persisted")["message"]["content"][0]["text"],
            Value::from(large)
        );
        assert_eq!(manager.resident_store_stats().blob_count, 1);
    }

    #[test]
    fn write_materialization_borrows_plain_entries() {
        let manager = SessionManager::in_memory("/tmp", None, None);
        let entry = json!({"message": {"content": ["plain"]}});
        assert!(matches!(
            manager.materialize_for_write(&entry),
            Cow::Borrowed(value) if std::ptr::eq(value, &entry)
        ));
    }

    #[test]
    fn memory_only_write_retains_unresolvable_tokens_alongside_recovered_text() {
        use crate::session_resident_store::RESIDENT_STRING_PREFIX;

        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let literal = format!("{RESIDENT_STRING_PREFIX}not-a-hash");
        let text = "x".repeat(32 * 1024);
        let entry = manager.append_message(json!({"role":"user","content":[literal, text]}));
        let materialized = manager.materialize_for_write(manager.file_entries.last().expect("row"));
        assert_eq!(materialized.as_ref(), &entry);
    }

    #[test]
    fn missing_memory_only_blob_cannot_be_repaired_from_disk() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(json!({"role":"user","content":"q".repeat(32768)}));
        let row = manager.file_entries.last().expect("row");
        let text = row["message"]["content"].as_str().expect("token");
        assert!(text.starts_with(crate::session_resident_store::RESIDENT_STRING_PREFIX));
        manager.resident_store.clear_in_memory();
        assert_eq!(manager.materialize_for_write(row).as_ref(), row);
    }

    #[test]
    fn write_materialization_preserves_append_and_load_byte_boundaries() {
        use crate::session_resident_store::RESIDENT_STRING_PREFIX;
        for size in [1023, 1024, 32767, 32768, 4 * 1024 * 1024] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dir = tmp.path().to_str().expect("dir");
            let mut manager = SessionManager::create(dir, Some(dir), None);
            manager.persist_header_now().expect("flush");
            let entry = manager.append_message(json!({"role":"user","content":"x".repeat(size)}));
            let tokenized = |m: &SessionManager| {
                m.file_entries.last().expect("row")["message"]["content"]
                    .as_str()
                    .expect("text")
                    .starts_with(RESIDENT_STRING_PREFIX)
            };
            assert_eq!(tokenized(&manager), size >= 32768);
            let file = manager.session_file().expect("file").to_owned();
            drop(manager);
            let reopened = SessionManager::open(&file, Some(dir), None, None).expect("reopen");
            assert_eq!(tokenized(&reopened), size >= 1024);
            let row = reopened.file_entries.last().expect("row");
            assert_eq!(reopened.materialize_for_write(row).as_ref(), &entry);
        }
    }

    #[test]
    fn spilled_entry_rewrites_and_journals_the_authoritative_bytes() {
        use crate::session_recovery_identity::RecoveryCarrier;
        use crate::session_resident_store::RESIDENT_STRING_PREFIX;
        use crate::session_transcript_journal::TranscriptTransition;

        enum Backing {
            Intact,
            Deleted,
            Corrupt,
        }
        for backing in [Backing::Intact, Backing::Deleted, Backing::Corrupt] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dir = tmp.path().to_str().expect("dir");
            let mut manager = SessionManager::create(dir, Some(dir), None);
            // A normal non-compact manager has no captured base: its snapshot owns row bytes.
            manager.captures_transcript_base = false;
            manager.persist_header_now().expect("flush");
            drop(manager.begin_transcript_journal());
            let owner = RecoveryCarrier {
                message_id: "owner".into(),
                epoch: "epoch".into(),
                durable_entry_id: None,
            };
            let entry = manager.append_owned_message_with_recovery(
                json!({"role":"user","content":[{"type":"text","text":"a".repeat(32768)},
                    {"type":"text","text":"b".repeat(32768)}],"timestamp":1}),
                None,
                Some(&owner),
            );
            let id = entry["id"].as_str().expect("id");
            let file = manager.session_file().expect("file").to_owned();
            let original = std::fs::read_to_string(&file).expect("original JSONL");
            let line = original.lines().next_back().expect("disk row");
            assert_eq!(line, serialize_entry(&entry));
            let live = manager.drain_transcript();
            assert!(matches!(live.as_slice(), [TranscriptTransition::Append {
                id: row, entry: Some(bytes), owning_message_id: Some(message),
                recovery_epoch: Some(epoch), ..
            }] if row == id && bytes == line && message == "owner" && epoch == "epoch"));
            manager.resident_store.spill_resident();
            let row = manager.file_entries.last().expect("mirror");
            let hash = row["message"]["content"][1]["text"]
                .as_str()
                .expect("token")
                .strip_prefix(RESIDENT_STRING_PREFIX)
                .expect("externalized");
            let dir_path = manager.blobs_dir().expect("blob dir");
            let blob = Path::new(&dir_path).join(format!("{hash}.blob"));
            assert!(blob.is_file());
            assert_eq!(manager.resident_store_stats().blob_count, 0);
            match backing {
                Backing::Intact => {}
                Backing::Deleted => std::fs::remove_file(&blob).expect("delete fixture blob"),
                Backing::Corrupt => std::fs::write(&blob, b"{}").expect("damage blob"),
            }

            // A no-op rewrite would also leave matching bytes. Whitespace on disk is valid
            // JSONL but can only disappear if the real rewrite replaced its contents.
            std::fs::write(&file, original.replacen('{', "{ ", 1)).expect("mark disk input");
            use sha2::{Digest, Sha256};
            let hash_bytes = |data: &[u8]| hex::encode(Sha256::digest(data));
            let spilled_hash = hash.to_owned();
            let marked = std::fs::read(&file).expect("marked file");
            let spill_bytes = match std::fs::read(&blob) {
                Ok(data) => Some(data.len()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => panic!("read spill: {e}"),
            };
            manager.rewrite_file();
            assert_eq!(manager.last_persistence_error(), None);
            assert_eq!(std::fs::read(&file).expect("rewrite"), original.as_bytes());
            let snapshot = manager.begin_transcript_journal();
            let mut rows = snapshot.iter().filter_map(|transition| match transition {
                TranscriptTransition::Append { id: row, entry, .. } if row == id => {
                    Some(entry.as_deref())
                }
                _ => None,
            });
            let journal_row = rows.next().flatten().expect("snapshot append");
            let [
                TranscriptTransition::Append {
                    entry: Some(append),
                    ..
                },
            ] = live.as_slice()
            else {
                panic!("missing live append")
            };
            eprintln!(
                "RP2_OWNER {}",
                serde_json::json!({"tag": "spill", "argv": maho_support::args_lossy().collect::<Vec<_>>(), "exe": std::env::current_exe().expect("current test executable"), "data": {"id":id,"resident":manager.resident_store_stats().blob_count,"blob":spilled_hash,"backingBytes":spill_bytes,"original":hash_bytes(original.as_bytes()),"marked":hash_bytes(&marked),"rewritten":hash_bytes(&std::fs::read(&file).expect("rewrite")),"diskRow":hash_bytes(line.as_bytes()),"append":hash_bytes(append.as_bytes()),"snapshot":hash_bytes(journal_row.as_bytes()),"rowBytes":line.len()}})
            );
            assert_eq!(journal_row, line);
            assert_eq!(rows.next(), None);
            drop(manager);
            let reopened = SessionManager::open(&file, Some(dir), None, None).expect("reopen");
            assert_eq!(reopened.entry(id).as_ref(), Some(&entry));
        }
    }

    #[test]
    fn reopened_context_and_typed_branch_match_the_full_view_without_materializing_the_history() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        let root = writer.append_message(
            json!({ "role": "user", "content": "x".repeat(64 * 1024), "timestamp": 1 }),
        );
        writer.append_message(json!({ "role": "assistant", "content": [{ "type": "text", "text": "y".repeat(40 * 1024) }], "provider": "p", "model": "m", "timestamp": 2 }));
        writer.append_thinking_level_change("high", None);
        writer.append_compaction(
            "digest",
            root["id"].as_str().expect("root"),
            1000,
            None,
            None,
            None,
        );
        writer.append_message(json!({ "role": "user", "content": "after", "timestamp": 3 }));
        let path = writer.session_file().expect("session file").to_owned();
        let expected_context = writer.current_context();
        let expected_entries = writer.current_context_entries();
        let expected_thinking: Vec<Value> = writer
            .current_branch()
            .into_iter()
            .filter(|entry| entry["type"] == "thinking_level_change")
            .collect();
        drop(writer);

        let manager = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");
        assert_eq!(
            manager.resident_store_stats().blob_count,
            0,
            "loaded strings are spilled"
        );
        let context = manager.current_context();
        assert_eq!(context.messages, expected_context.messages);
        assert_eq!(context.entry_ids, expected_context.entry_ids);
        assert_eq!(context.thinking_level, "high");
        assert_eq!(context.model, expected_context.model);
        assert_eq!(manager.current_context_entries(), expected_entries);
        assert_eq!(
            manager.current_branch_of_types(&["thinking_level_change"]),
            expected_thinking
        );
        assert!(!manager.has_materialized_view());
        assert_eq!(manager.entries().len(), 5);
    }

    #[test]
    fn latest_branch_after_of_types_matches_the_filtered_branch_suffix() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_custom(
            "goal-continuation-stopped",
            Some(json!({ "reason": "old", "at": 1 })),
        );
        let start =
            manager.append_message(json!({ "role": "user", "content": "go", "timestamp": 1 }));
        let start = start["id"].as_str().expect("start id").to_owned();
        manager.append_message(json!({ "role": "user", "content": "more", "timestamp": 2 }));
        manager.append_custom(
            "goal-continuation-stopped",
            Some(json!({ "reason": "new", "at": 2 })),
        );
        let branch = manager.branch(None);
        let customs = |entries: &[Value]| -> Vec<Value> {
            entries
                .iter()
                .filter(|entry| entry["type"] == "custom")
                .cloned()
                .collect()
        };
        let position = branch
            .iter()
            .position(|entry| entry["id"] == start.as_str())
            .expect("start on branch");
        assert_eq!(
            manager.latest_branch_after_of_types(Some(&start), &["custom"]),
            Some(customs(&branch[position + 1..]))
        );
        assert_eq!(
            manager.latest_branch_after_of_types(None, &["custom"]),
            Some(customs(&branch[..]))
        );
        assert_eq!(
            manager.latest_branch_after_of_types(Some("missing"), &["custom"]),
            None
        );
    }

    #[test]
    fn typed_scans_on_a_large_session_match_entries_without_materializing_the_history() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        writer.append_message(
            json!({ "role": "user", "content": "x".repeat(64 * 1024), "timestamp": 1 }),
        );
        writer.append_custom("work-custody", Some(json!({ "id": "w" })));
        writer.append_message(json!({ "role": "user", "content": "small", "timestamp": 2 }));
        let path = writer.session_file().expect("session file").to_owned();
        drop(writer);
        let manager = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");

        let custom = manager.entries_of_types(&["custom"]);
        let mut visited = Vec::new();
        manager.for_each_entry(&|_| true, &mut |entry| visited.push(entry));

        let all = manager.entries();
        assert_eq!(
            custom,
            all.iter()
                .filter(|entry| entry["type"] == "custom")
                .cloned()
                .collect::<Vec<_>>()
        );
        assert_eq!(visited, all);
        manager.drop_materialized_cache();
        manager.entries_of_types(&["custom"]);
        manager.for_each_entry(&|_| true, &mut |_| {});
        assert!(!manager.has_materialized_view());
    }

    #[test]
    fn current_context_model_matches_the_built_context_model() {
        let check = |manager: &SessionManager| {
            let model = manager.current_context_model();
            assert_eq!(model, manager.current_context().model);
            model
        };
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        assert_eq!(check(&manager), None);
        let first =
            manager.append_message(json!({ "role": "user", "content": "go", "timestamp": 1 }));
        check(&manager);
        manager.append_model_change("anthropic", "claude-a", None, None);
        assert_eq!(
            check(&manager),
            Some(("anthropic".to_owned(), "claude-a".to_owned()))
        );
        manager.append_message(json!({
            "role": "assistant", "content": [], "provider": "openai", "model": "gpt-x", "timestamp": 2
        }));
        check(&manager);
        manager.append_model_change(
            "openai",
            "gpt-y",
            Some("fallback"),
            Some(("anthropic", "claude-a")),
        );
        check(&manager);
        manager.append_model_change("anthropic", "claude-a", Some("fallback-revert"), None);
        check(&manager);
        manager
            .set_leaf(first["id"].as_str())
            .expect("leaf on the path");
        check(&manager);
        manager.reset_leaf();
        assert_eq!(check(&manager), None);
    }

    #[test]
    fn has_custom_entry_matches_the_entries_scan_on_a_spilled_trimmed_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_custom("pending-input-transition", Some(json!({ "id": "p" })));
        manager.append_message(
            json!({ "role": "user", "content": "x".repeat(64 * 1024), "timestamp": 1 }),
        );
        manager.append_custom_message("wake", json!("payload"), false, None);
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        let scan = |manager: &SessionManager, custom_type: &str| {
            manager.entries().iter().any(|entry| {
                entry.get("type").and_then(Value::as_str) == Some("custom")
                    && entry.get("customType").and_then(Value::as_str) == Some(custom_type)
            })
        };
        let path = manager.session_file().expect("session file").to_owned();
        let reopened = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");
        for manager in [&manager, &reopened] {
            for custom_type in ["pending-input-transition", "wake", "missing"] {
                assert_eq!(
                    manager.has_custom_entry(custom_type),
                    scan(manager, custom_type),
                    "{custom_type}"
                );
            }
            assert!(manager.has_custom_entry("pending-input-transition"));
        }
    }

    #[test]
    fn loaded_entries_keep_their_values_after_capacity_is_trimmed() {
        let mut value = json!({ "b": [1, { "c": "d" }], "a": { "z": null, "y": 2.5 } });
        let original = value.clone();
        shrink_json_to_fit(&mut value);
        assert_eq!(value, original);
        assert_eq!(
            serde_json::to_string(&value).expect("json"),
            serde_json::to_string(&original).expect("json")
        );
    }

    // Review MEDIUM 3: on a trimmed mirror the flushed scan reads the persisted file AND the resident tail
    // appended after the trim, which the file does not hold yet.
    #[test]
    fn any_entry_finds_an_assistant_message_in_the_resident_tail_of_a_trimmed_mirror() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        // A mirror is only trimmed once flushed; the header is persisted before any assistant message exists.
        manager.persist_header_now().expect("persist header");
        manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        assert!(manager.mirror_trimmed);
        assert!(!crate::session_holders::was_flushed(&manager));
        manager.append_message(
            json!({ "role": "assistant", "content": "tail", "provider": "p", "model": "m" }),
        );
        // Drop the persisted copy so only the resident tail can answer: a wrong tail offset must fail here.
        let session_file = manager.session_file().expect("file backed").to_owned();
        std::fs::remove_file(&session_file).ok();
        assert!(!std::path::Path::new(&session_file).exists());
        assert!(crate::session_holders::was_flushed(&manager));
    }

    #[test]
    fn last_entry_timestamp_uses_resident_tail_after_history_is_trimmed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.persist_header_now().expect("persist header");
        assert_eq!(manager.last_entry_timestamp(), None);
        manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        assert!(manager.mirror_trimmed);
        let leaf = manager.leaf_id().expect("leaf").to_owned();
        manager.append_entry_raw(json!({
            "type": "custom",
            "customType": "marker",
            "id": "aaaaaaaa",
            "parentId": leaf,
            "timestamp": "2025-12-31T23:59:00.000Z"
        }));
        let session_file = manager.session_file().expect("file backed").to_owned();
        std::fs::remove_file(session_file).expect("remove persisted history");
        assert_eq!(
            manager.last_entry_timestamp(),
            Some(&json!("2025-12-31T23:59:00.000Z"))
        );
    }

    #[test]
    fn last_entry_timestamp_follows_reload_branch_and_new_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.persist_header_now().expect("persist header");
        let original = manager.append_message(json!({ "role": "user", "content": "original" }));
        let original_id = original["id"].as_str().expect("original id").to_owned();
        let original_time = original["timestamp"].clone();
        manager.append_entry_raw(json!({
            "type": "custom",
            "customType": "marker",
            "id": "aaaaaaaa",
            "parentId": original_id,
            "timestamp": "2025-12-31T23:59:00.000Z"
        }));
        let session_file = manager.session_file().expect("file backed").to_owned();
        manager
            .set_session_file(&session_file, None)
            .expect("reload");
        assert_eq!(
            manager.last_entry_timestamp(),
            Some(&json!("2025-12-31T23:59:00.000Z"))
        );
        manager
            .create_branched_session(&original_id)
            .expect("create branch");
        assert_eq!(manager.last_entry_timestamp(), Some(&original_time));
        assert!(manager.new_session(None).is_some());
        assert_eq!(manager.last_entry_timestamp(), None);
    }

    #[test]
    fn compaction_trims_the_resident_mirror_while_full_history_stays_readable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        manager.append_thinking_level_change("high", None);
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        let after =
            manager.append_message(json!({ "role": "user", "content": "after", "timestamp": 3 }));
        // Pre-compaction messages leave the mirror; the newest thinking-level marker stays
        // (senpi#8168: only the newest marker of each kind before the window is resident).
        assert_eq!(manager.file_entries.len(), 5);
        assert_eq!(manager.entries().len(), 6);
        let first_id = manager.entries()[0]["id"]
            .as_str()
            .expect("first id")
            .to_owned();
        assert_eq!(
            manager.entry(&first_id).expect("full-history entry")["message"]["content"],
            "old"
        );
        let context = manager.build_context(after["id"].as_str());
        assert_eq!(context.messages.len(), 4);
        assert_eq!(context.thinking_level, "high");
        manager
            .set_leaf(Some(&first_id))
            .expect("reload trimmed history");
        assert_eq!(manager.leaf_id(), Some(first_id.as_str()));
        assert_eq!(manager.file_entries.len(), 7);
    }

    // senpi#7762: opening a long session folds the history before its latest compaction into the same
    // trimmed mirror a live compaction produces, instead of keeping every pre-compaction entry resident.
    // The whole history must stay readable exactly as before — that is the property the trim may not buy.
    #[test]
    fn a_reopen_trims_the_history_before_the_latest_compaction() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        writer.persist_header_now().expect("persist");
        for turn in 0..20 {
            writer.append_message(
                json!({ "role": "user", "content": format!("turn {turn}"), "timestamp": turn }),
            );
        }
        let kept =
            writer.append_message(json!({ "role": "user", "content": "kept", "timestamp": 99 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        writer.append_compaction("digest", &kept_id, 10, None, None, None);
        let after =
            writer.append_message(json!({ "role": "user", "content": "after", "timestamp": 100 }));
        let after_id = after["id"].as_str().expect("after id").to_owned();
        let path = writer.session_file().expect("session file").to_owned();
        let live_entries = writer.entries();
        let live_context = writer.build_context(Some(&after_id)).messages.len();
        let live_mirror = writer.file_entries.clone();
        drop(writer);

        let reopened = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");

        // Given a session whose file holds a compaction, reopening keeps only the post-compaction window.
        assert!(
            reopened.mirror_trimmed,
            "a load honours the compaction already in the file"
        );
        assert_eq!(reopened.file_entries, live_mirror);
        assert_eq!(reopened.trimmed_entry_count, live_entries.len());
        // Then the whole history is still readable, entry by entry and as a context.
        assert_eq!(reopened.entries(), live_entries);
        assert_eq!(
            reopened.build_context(Some(&after_id)).messages.len(),
            live_context
        );
        let first_id = live_entries[0]["id"].as_str().expect("first id").to_owned();
        assert_eq!(
            reopened.entry(&first_id).expect("trimmed entry")["message"]["content"],
            "turn 0"
        );
    }

    // The trim is the compaction's own window, so a session that never compacted keeps its whole mirror:
    // a load must not invent a trim where the file declares none.
    #[test]
    fn a_reopen_without_a_compaction_keeps_the_whole_mirror() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        writer.persist_header_now().expect("persist");
        for turn in 0..5 {
            writer.append_message(
                json!({ "role": "user", "content": format!("turn {turn}"), "timestamp": turn }),
            );
        }
        let path = writer.session_file().expect("session file").to_owned();
        let whole = writer.entries();
        drop(writer);

        let reopened = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");

        assert!(!reopened.mirror_trimmed);
        assert_eq!(reopened.file_entries.len(), whole.len() + 1);
        assert_eq!(reopened.entries(), whole);
    }

    #[test]
    fn a_reopen_honours_the_active_branchs_compaction_over_a_later_abandoned_branch_compaction() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        writer.persist_header_now().expect("persist");
        for turn in 0..8 {
            writer.append_message(
                json!({ "role": "user", "content": format!("turn {turn}"), "timestamp": turn }),
            );
        }
        let kept = writer
            .append_message(json!({ "role": "user", "content": "kept-active", "timestamp": 10 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        let active_compaction =
            writer.append_compaction("active digest", &kept_id, 10, None, None, None);
        let active_compaction_id = active_compaction["id"]
            .as_str()
            .expect("compaction id")
            .to_owned();
        let after_active = writer
            .append_message(json!({ "role": "user", "content": "after-active", "timestamp": 11 }));
        let after_active_id = after_active["id"]
            .as_str()
            .expect("after active id")
            .to_owned();

        // Branch off `kept` (inside the active window) and record a later compaction on that
        // abandoned branch, then switch back to the active branch and append the active leaf.
        writer.set_leaf(Some(&kept_id)).expect("branch off kept");
        let abandoned = writer.append_message(
            json!({ "role": "user", "content": "abandoned-branch", "timestamp": 12 }),
        );
        let abandoned_id = abandoned["id"].as_str().expect("abandoned id").to_owned();
        writer.append_compaction("abandoned digest", &abandoned_id, 5, None, None, None);
        writer
            .set_leaf(Some(&after_active_id))
            .expect("return to active branch");
        let active_leaf = writer
            .append_message(json!({ "role": "user", "content": "active-leaf", "timestamp": 13 }));
        let active_leaf_id = active_leaf["id"]
            .as_str()
            .expect("active leaf id")
            .to_owned();
        let path = writer.session_file().expect("session file").to_owned();
        let full_entries = writer.entries();
        drop(writer);

        let reopened = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");

        assert!(reopened.mirror_trimmed);
        assert_eq!(reopened.leaf_id(), Some(active_leaf_id.as_str()));
        let resident_ids: Vec<&str> = reopened
            .file_entries
            .iter()
            .filter(|entry| entry_type(entry) != "session")
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(resident_ids.first().copied(), Some(kept_id.as_str()));
        assert!(resident_ids.contains(&active_compaction_id.as_str()));
        assert_eq!(
            reopened
                .file_entries
                .iter()
                .find(|entry| entry["id"] == abandoned_id)
                .and_then(|entry| entry["parentId"].as_str()),
            Some(kept_id.as_str()),
            "tree parent link inside the window stays intact"
        );
        assert_eq!(
            reopened
                .file_entries
                .iter()
                .find(|entry| entry["id"] == active_leaf_id)
                .and_then(|entry| entry["parentId"].as_str()),
            Some(after_active_id.as_str()),
            "active leaf keeps its parent on the active branch"
        );
        assert_eq!(reopened.entries(), full_entries);
    }

    #[test]
    fn branching_inside_window_keeps_tree_and_external_parent_falls_back_conservatively() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        writer.persist_header_now().expect("persist");
        let root =
            writer.append_message(json!({ "role": "user", "content": "root", "timestamp": 1 }));
        let root_id = root["id"].as_str().expect("root id").to_owned();
        writer.append_message(json!({ "role": "user", "content": "pre-window", "timestamp": 2 }));
        let kept =
            writer.append_message(json!({ "role": "user", "content": "kept", "timestamp": 3 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        // Side branch inside the window pointing back to `root`, which sits before `kept` and is
        // not `kept`'s own boundary parent: neither live compaction nor load may silently reparent it.
        writer.set_leaf(Some(&root_id)).expect("branch to root");
        let side =
            writer.append_message(json!({ "role": "user", "content": "side", "timestamp": 4 }));
        let side_id = side["id"].as_str().expect("side id").to_owned();
        writer.set_leaf(Some(&kept_id)).expect("return to kept");
        writer.append_compaction("digest", &kept_id, 10, None, None, None);
        assert!(
            !writer.mirror_trimmed,
            "live compaction leaves the mirror whole when a window entry points to a dropped parent"
        );
        assert_eq!(
            writer.entry(&side_id).expect("side")["parentId"].as_str(),
            Some(root_id.as_str())
        );
        let path = writer.session_file().expect("session file").to_owned();
        let whole = writer.entries();
        drop(writer);

        let reopened = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");
        assert!(!reopened.mirror_trimmed);
        assert_eq!(reopened.entries(), whole);
        assert_eq!(
            reopened.entry(&side_id).expect("side")["parentId"].as_str(),
            Some(root_id.as_str())
        );
    }

    #[test]
    fn a_trimmed_reopen_preserves_history_and_parent_links_across_append_and_second_reopen() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        writer.persist_header_now().expect("persist");
        for turn in 0..10 {
            writer.append_message(
                json!({ "role": "user", "content": format!("turn {turn}"), "timestamp": turn }),
            );
        }
        let kept =
            writer.append_message(json!({ "role": "user", "content": "kept", "timestamp": 20 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        let compaction = writer.append_compaction("digest", &kept_id, 10, None, None, None);
        let compaction_id = compaction["id"].as_str().expect("compaction id").to_owned();
        let path = writer.session_file().expect("session file").to_owned();
        let initial_count = writer.entries().len();
        drop(writer);

        let mut reopened = SessionManager::open(&path, Some(&dir), None, None).expect("reopen 1");
        assert!(reopened.mirror_trimmed);
        let _journal_snapshot = reopened.begin_transcript_journal();
        let appended = reopened
            .append_message(json!({ "role": "user", "content": "after-reopen", "timestamp": 30 }));
        let appended_id = appended["id"].as_str().expect("appended id").to_owned();
        assert_eq!(appended["parentId"].as_str(), Some(compaction_id.as_str()));
        let expected_entries = reopened.entries();
        assert_eq!(expected_entries.len(), initial_count + 1);
        let expected_context_len = reopened.build_context(Some(&appended_id)).messages.len();
        drop(reopened);

        let second = SessionManager::open(&path, Some(&dir), None, None).expect("reopen 2");
        assert!(second.mirror_trimmed);
        assert_eq!(second.entries(), expected_entries);
        assert_eq!(
            second.entry(&appended_id).expect("appended")["parentId"].as_str(),
            Some(compaction_id.as_str())
        );
        assert_eq!(
            second.build_context(Some(&appended_id)).messages.len(),
            expected_context_len
        );
    }

    #[test]
    fn a_reopen_with_malformed_compaction_window_leaves_the_mirror_whole() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        writer.persist_header_now().expect("persist");
        for turn in 0..5 {
            writer.append_message(
                json!({ "role": "user", "content": format!("turn {turn}"), "timestamp": turn }),
            );
        }
        writer.append_compaction("broken", "missing-entry-id", 10, None, None, None);
        assert!(!writer.mirror_trimmed);
        let path = writer.session_file().expect("session file").to_owned();
        let whole = writer.entries();
        drop(writer);

        let reopened = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");
        assert!(!reopened.mirror_trimmed);
        assert_eq!(reopened.file_entries.len(), whole.len() + 1);
        assert_eq!(reopened.entries(), whole);
    }

    #[test]
    fn a_reopen_with_multiple_compactions_honours_only_the_newest_and_tracks_verbatim_count() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        writer.persist_header_now().expect("persist");
        for turn in 0..6 {
            writer.append_message(
                json!({ "role": "user", "content": format!("turn {turn}"), "timestamp": turn }),
            );
        }
        let first_kept =
            writer.append_message(json!({ "role": "user", "content": "k1", "timestamp": 10 }));
        let first_kept_id = first_kept["id"].as_str().expect("k1 id").to_owned();
        writer.append_compaction("digest 1", &first_kept_id, 10, None, None, None);
        let mid =
            writer.append_message(json!({ "role": "user", "content": "mid", "timestamp": 11 }));
        let mid_id = mid["id"].as_str().expect("mid id").to_owned();
        let before_second_window = writer.get_entry_count();
        let second_kept =
            writer.append_message(json!({ "role": "user", "content": "k2", "timestamp": 12 }));
        let second_kept_id = second_kept["id"].as_str().expect("k2 id").to_owned();
        writer.append_compaction("digest 2", &second_kept_id, 20, None, None, None);
        let after_second_compaction = writer.get_entry_count();
        for tail in 0..4 {
            writer.append_message(
                json!({ "role": "user", "content": format!("tail {tail}"), "timestamp": 20 + tail }),
            );
        }
        let path = writer.session_file().expect("session file").to_owned();
        let whole = writer.entries();
        drop(writer);

        let reopened = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");
        assert!(reopened.mirror_trimmed);
        assert_eq!(reopened.verbatim_from_count, before_second_window);
        assert!(reopened.appended_since(before_second_window - 1).is_none());
        let window_tail = reopened
            .appended_since(before_second_window)
            .expect("resident from second_kept");
        assert_eq!(
            window_tail.len(),
            6,
            "second_kept + compaction 2 + 4 tail entries"
        );
        assert_eq!(window_tail[0]["id"].as_str(), Some(second_kept_id.as_str()));
        let post_compaction = reopened
            .appended_since(after_second_compaction)
            .expect("resident after second compaction");
        assert_eq!(post_compaction.len(), 4);
        assert!(
            reopened
                .file_entries
                .iter()
                .all(|entry| entry.get("id").and_then(Value::as_str) != Some(mid_id.as_str())),
            "entries before the second compaction are trimmed from the resident mirror"
        );
        assert_eq!(reopened.entries(), whole);
    }

    #[test]
    fn whole_history_reads_leave_no_second_copy_resident() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        assert_eq!(manager.entries(), manager.branch(None));
        assert_eq!(manager.current_branch().len(), 1);
        assert_eq!(manager.entries_tail(5).len(), 1);
        assert!(!manager.has_materialized_view());
    }

    struct PackedFixture {
        _tmp: tempfile::TempDir,
        dir: String,
        path: String,
        call_id: String,
        /// The persisted entries, header excluded.
        history: Vec<Value>,
    }

    /// A closed session file whose compaction window holds a side branch off an older entry, so a
    /// load cannot trim the mirror and keeps every entry.
    fn untrimmable_compacted_session() -> PackedFixture {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let id_of = |entry: &Value| entry["id"].as_str().expect("id").to_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
        let call_id = id_of(&manager.append_message(json!({
            "role": "assistant",
            "content": [
                { "type": "text", "text": "t".repeat(4 * 1024) },
                { "type": "toolCall", "id": "c1", "name": "todo", "arguments": { "z": 1, "a": 0.1 } }
            ],
            "provider": "p",
            "model": "m",
            "usage": { "input": 3, "output": 2, "cost": { "total": 0.3 } },
            "unknownField": { "later": [null, "\u{1f600}\n"], "earlier": {} }
        })));
        manager.append_message(json!({
            "role": "toolResult", "toolCallId": "c1", "toolName": "todo",
            "content": [{ "type": "text", "text": "ok" }], "details": { "phases": [] }
        }));
        manager.append_custom("note", Some(json!({ "n": 1 })));
        manager.set_leaf(Some(&call_id)).expect("leaf");
        manager.append_message(json!({ "role": "user", "content": "retry", "timestamp": 2 }));
        let kept_id = id_of(
            &manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 3 })),
        );
        manager.set_leaf(Some(&call_id)).expect("side leaf");
        manager.append_message(json!({ "role": "user", "content": "side", "timestamp": 4 }));
        manager.set_leaf(Some(&kept_id)).expect("kept leaf");
        manager.append_message(json!({
            "role": "assistant", "content": [{ "type": "text", "text": "reply" }],
            "provider": "p", "model": "m"
        }));
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        let path = manager.session_file().expect("session file").to_owned();
        drop(manager);
        let history = persisted_entries(&path);
        assert_eq!(history.len(), 9);
        PackedFixture {
            _tmp: tmp,
            dir,
            path,
            call_id,
            history,
        }
    }

    fn persisted_entries(path: &str) -> Vec<Value> {
        load_entries_from_file(path)
            .into_iter()
            .filter(|entry| entry_type(entry) != "session")
            .collect()
    }

    fn packed_roles(manager: &SessionManager) -> Vec<&str> {
        manager
            .file_entries
            .iter()
            .filter(|entry| {
                matches!(
                    crate::session_resident_store::unpacked_entry(entry),
                    std::borrow::Cow::Owned(_)
                )
            })
            .map(|entry| entry["message"]["role"].as_str().unwrap_or("custom"))
            .collect()
    }

    #[test]
    fn a_whole_mirror_packs_the_entries_before_the_compaction_and_reads_them_unchanged() {
        let fixture = untrimmable_compacted_session();
        let history = &fixture.history;
        let bytes = std::fs::read(&fixture.path).expect("session bytes");
        let mut reopened =
            SessionManager::open(&fixture.path, Some(&fixture.dir), None, None).expect("open");
        assert!(!reopened.mirror_trimmed);
        assert_eq!(
            packed_roles(&reopened),
            ["assistant", "toolResult", "custom"]
        );

        // Ids, parent ids, unknown fields and key order are the file's own.
        let lines = |entries: &[Value]| entries.iter().map(serialize_entry).collect::<Vec<_>>();
        assert_eq!(lines(&reopened.entries()), lines(history));
        assert_eq!(
            lines(&reopened.current_branch()),
            lines(&build_session_path(history, reopened.leaf_id()))
        );
        for entry in history {
            let id = entry["id"].as_str().expect("id");
            assert_eq!(reopened.entry(id).as_ref(), Some(entry));
        }
        assert_eq!(reopened.usage_totals().input, 3);
        assert_eq!(
            reopened.find_latest_custom_data("note", &mut |data: &Value| Some(data.clone())),
            Some(json!({ "n": 1 }))
        );
        // Readers of the resident form see the blocks, not the packed text.
        let has_call = |entry: &Value| entry["message"]["content"][1]["name"] == "todo";
        let (mut in_history, mut in_branch) = (0, 0);
        reopened
            .visit_history_unmaterialized(&mut |entry| in_history += usize::from(has_call(entry)));
        reopened
            .visit_branch_unmaterialized(&mut |entry| in_branch += usize::from(has_call(entry)));
        assert_eq!((in_history, in_branch), (1, 1));
        // A visitor that names its fields gets those, and leaves the rest packed.
        let mut calls = Vec::new();
        reopened.visit_history_fields(Some(&["usage"]), &mut |entry| {
            if entry["id"] == history[1]["id"] {
                calls.push(entry["message"].clone());
            }
        });
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["usage"], history[1]["message"]["usage"]);
        assert_eq!(calls[0]["model"], "m");
        assert!(calls[0]["content"].is_string());
        assert!(reopened.has_custom_entry("note"));
        assert_eq!(
            reopened.current_branch_tail_where(&has_call, &mut |_| true),
            vec![history[1].clone()]
        );

        reopened.rewrite_file();
        assert_eq!(reopened.last_persistence_error(), None);
        assert_eq!(
            std::fs::read(&fixture.path).expect("rewritten bytes"),
            bytes
        );

        // An index rebuilt over the packed mirror still counts the older usage.
        reopened.build_index();
        assert_eq!(reopened.usage_totals().input, 3);
        assert_eq!(reopened.entries(), *history);
    }

    #[test]
    fn a_compaction_that_keeps_no_entry_packs_every_entry_before_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
        manager.append_message(json!({
            "role": "assistant", "content": [{ "type": "text", "text": "reply" }],
            "provider": "p", "model": "m"
        }));
        manager.append_custom("note", Some(json!({ "n": 1 })));
        manager.append_compaction("digest", "gone", 10, None, None, None);
        let path = manager.session_file().expect("session file").to_owned();
        drop(manager);

        let reopened = SessionManager::open(&path, Some(&dir), None, None).expect("open");
        assert!(!reopened.mirror_trimmed);
        assert_eq!(reopened.current_context_entries().len(), 1);
        assert_eq!(packed_roles(&reopened), ["assistant", "custom"]);
        assert_eq!(reopened.entries(), persisted_entries(&path));
    }

    #[test]
    fn a_reversed_branch_visit_reads_the_kept_entries_until_it_breaks() {
        let fixture = untrimmable_compacted_session();
        let reopened =
            SessionManager::open(&fixture.path, Some(&fixture.dir), None, None).expect("open");
        assert!(!packed_roles(&reopened).is_empty());
        let is_message = |entry: &Value| entry_type(entry) == "message";
        let mut expected: Vec<Value> = reopened
            .current_branch()
            .into_iter()
            .filter(is_message)
            .collect();
        expected.reverse();
        let mut visited = Vec::new();
        reopened.for_each_current_branch_entry_rev(&is_message, &mut |entry| {
            visited.push(entry);
            ControlFlow::Continue(())
        });
        assert_eq!(visited, expected);

        let looked_at = std::cell::Cell::new(0);
        let mut first = None;
        reopened.for_each_current_branch_entry_rev(
            &|entry| {
                looked_at.set(looked_at.get() + 1);
                is_message(entry)
            },
            &mut |entry| {
                first = Some(entry);
                ControlFlow::Break(())
            },
        );
        assert_eq!(first.as_ref(), Some(&expected[0]));
        assert_eq!(looked_at.get(), 2, "the compaction, then the newest reply");
        assert!(!reopened.has_materialized_view());
    }

    #[test]
    fn navigating_to_a_packed_entry_restores_its_context_and_continues_from_it() {
        let fixture = untrimmable_compacted_session();
        let history = &fixture.history;
        let mut reopened =
            SessionManager::open(&fixture.path, Some(&fixture.dir), None, None).expect("open");
        reopened.set_leaf(Some(&fixture.call_id)).expect("old leaf");
        assert!(packed_roles(&reopened).is_empty());
        let expected = [history[0]["message"].clone(), history[1]["message"].clone()];
        assert_eq!(reopened.current_context().messages, expected);
        let resident = reopened
            .current_context_messages_unmaterialized()
            .expect("no retained checkpoint");
        assert!(resident[1]["content"].is_array());
        let next =
            reopened.append_message(json!({ "role": "user", "content": "again", "timestamp": 9 }));
        assert_eq!(next["parentId"], history[1]["id"]);
        let mut whole = history.clone();
        whole.push(next);
        assert_eq!(persisted_entries(&fixture.path), whole);

        let fixture = untrimmable_compacted_session();
        let expected = [
            fixture.history[0]["message"].clone(),
            fixture.history[1]["message"].clone(),
        ];
        let mut summarized =
            SessionManager::open(&fixture.path, Some(&fixture.dir), None, None).expect("open");
        assert!(!packed_roles(&summarized).is_empty());
        summarized
            .branch_with_summary(Some(&fixture.call_id), "left", None, None, None)
            .expect("branch");
        assert!(packed_roles(&summarized).is_empty());
        assert_eq!(
            summarized.current_context().messages[..2],
            expected,
            "the summary follows the restored path"
        );
    }

    #[test]
    fn a_session_branched_from_a_packed_entry_holds_the_original_entries() {
        let fixture = untrimmable_compacted_session();
        let mut reopened =
            SessionManager::open(&fixture.path, Some(&fixture.dir), None, None).expect("open");
        assert!(!packed_roles(&reopened).is_empty());
        let branched = reopened
            .create_branched_session(&fixture.call_id)
            .expect("branch")
            .expect("branched file");
        assert_eq!(persisted_entries(&branched), fixture.history[..2]);
        assert_eq!(reopened.entries(), fixture.history[..2]);
        assert_eq!(persisted_entries(&fixture.path), fixture.history);
    }

    #[test]
    fn a_packed_mirror_rewrites_its_whole_history_when_the_file_is_gone() {
        let fixture = untrimmable_compacted_session();
        let mut reopened =
            SessionManager::open(&fixture.path, Some(&fixture.dir), None, None).expect("open");
        std::fs::remove_file(&fixture.path).expect("remove session file");
        assert_eq!(reopened.entries(), fixture.history);
        let next =
            reopened.append_message(json!({ "role": "user", "content": "later", "timestamp": 9 }));
        assert_eq!(reopened.last_persistence_error(), None);
        let mut whole = fixture.history.clone();
        whole.push(next);
        assert_eq!(persisted_entries(&fixture.path), whole);
    }

    #[test]
    fn text_that_reads_like_a_packed_value_stays_text_through_a_load_and_a_rewrite() {
        use crate::session_resident_store::RESIDENT_STRING_PREFIX;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.persist_header_now().expect("flush");
        let mut history = Vec::new();
        // Entries before the compaction are packed on load, the ones after it are not.
        for before_compaction in [true, false] {
            for value in ["123", "null", "\"a\"", "{}", "[1]", "{\"a\":1}"] {
                let text = format!("{RESIDENT_STRING_PREFIX}json:{value}");
                history.push(manager.append_message(json!({
                    "role": "user", "content": [{ "type": "text", "text": text }], "timestamp": 1
                })));
                history.push(manager.append_message(json!({
                    "role": "toolResult", "toolCallId": "c1", "toolName": "read",
                    "content": [{ "type": "text", "text": text }], "details": { "raw": text }
                })));
                history.push(manager.append_custom("note", Some(json!(text))));
                history.push(manager.append_custom("note", Some(json!({ "raw": text }))));
            }
            if before_compaction {
                history.push(manager.append_compaction("digest", "gone", 10, None, None, None));
            }
        }
        let path = manager.session_file().expect("session file").to_owned();
        drop(manager);
        assert_eq!(persisted_entries(&path), history);
        let bytes = std::fs::read(&path).expect("session bytes");

        let mut reopened = SessionManager::open(&path, Some(&dir), None, None).expect("open");
        assert!(!packed_roles(&reopened).is_empty());
        assert_eq!(reopened.entries(), history);
        assert_eq!(reopened.current_branch(), history);
        reopened.rewrite_file();
        assert_eq!(reopened.last_persistence_error(), None);
        assert_eq!(std::fs::read(&path).expect("rewritten bytes"), bytes);
    }

    // senpi#8168: after each compaction the resident mirror kept every delivered custom_message and every
    // per-turn custom state entry from before the kept window, so it grew with the session's age.
    #[test]
    fn the_resident_mirror_holds_the_same_entries_after_many_compactions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let mut resident = Vec::new();
        for round in 0..30 {
            let mut last_user = Value::Null;
            for turn in 0..3 {
                last_user = manager.append_message(
                    json!({ "role": "user", "content": format!("round {round} turn {turn}"), "timestamp": 0 }),
                );
                for delivery in 0..4 {
                    manager.append_custom_message(
                        "session_control_delivery",
                        json!(format!("delivery {round}.{turn}.{delivery}")),
                        true,
                        None,
                    );
                }
                manager.append_custom(
                    "my-ext.state",
                    Some(json!({ "round": round, "turn": turn })),
                );
                manager.append_message(
                    json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
                );
            }
            manager.append_compaction(
                &format!("summary {round}"),
                last_user["id"].as_str().expect("last user id"),
                1000,
                None,
                None,
                None,
            );
            resident.push(manager.file_entries.len());
        }
        assert!(manager.mirror_trimmed);
        assert_eq!(
            resident[29], resident[2],
            "the resident mirror stops growing with the number of compactions: {resident:?}"
        );
        let state: Vec<&Value> = manager
            .file_entries
            .iter()
            .filter(|entry| entry["customType"] == "my-ext.state")
            .collect();
        assert!(
            state.iter().all(|entry| entry["data"]["round"] == 29),
            "only the newest state marker of the last rounds stays resident"
        );
        assert_eq!(
            manager
                .file_entries
                .iter()
                .filter(|entry| entry["type"] == "custom_message")
                .count(),
            4,
            "delivered messages before the window stay in the file, not in the mirror"
        );
    }

    #[test]
    fn a_trimmed_mirror_reads_its_whole_history_from_the_file_in_pages() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        for turn in 0..20 {
            manager.append_message(
                json!({ "role": "user", "content": format!("turn {turn}"), "timestamp": turn }),
            );
            manager.append_message(
                json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
            );
        }
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 99 }));
        manager.append_compaction(
            "digest",
            kept["id"].as_str().expect("kept id"),
            10,
            None,
            None,
            None,
        );
        assert!(manager.mirror_trimmed);
        fn history_ids(entries: &[Value]) -> Vec<String> {
            entries
                .iter()
                .map(|entry| entry["id"].as_str().expect("id").to_owned())
                .collect()
        }
        let whole = manager.entries();
        assert_eq!(whole.len(), 42);
        let mut visited = Vec::new();
        manager.for_each_entry(&|_| true, &mut |entry| visited.push(entry));
        assert_eq!(visited, whole);
        let mut unmaterialized = Vec::new();
        manager.visit_history_unmaterialized(&mut |entry| unmaterialized.push(entry.clone()));
        assert_eq!(history_ids(&unmaterialized), history_ids(&whole));
        assert_eq!(
            manager
                .entry(&history_ids(&whole)[2])
                .expect("trimmed entry")["message"]["content"],
            "turn 1"
        );
        assert!(manager.entry("not-an-entry").is_none());
    }

    #[test]
    fn find_latest_custom_data_matches_the_full_history_scan() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let kind = "compaction.agent-checkpoint";
        // A type long enough to be spilled to a resident token.
        let long_kind = "t".repeat(64 * 1024);
        // The reference is the scan of `entries_of_types(&["custom"])`, which re-reads the session
        // file once the mirror is trimmed; `pick` takes the newest data or the newest `n`.
        let check = |manager: &SessionManager| {
            for custom_type in [kind, long_kind.as_str(), "missing"] {
                for wanted in [None, Some(1), Some(2), Some(4), Some(5), Some(9)] {
                    let mut pick =
                        |data: &Value| wanted.is_none_or(|n| data["n"] == n).then(|| data.clone());
                    let expected = manager
                        .entries_of_types(&["custom"])
                        .into_iter()
                        .rev()
                        .filter(|entry| entry["customType"] == custom_type)
                        .find_map(|entry| pick(entry.get("data")?));
                    assert_eq!(
                        manager.find_latest_custom_data(custom_type, &mut pick),
                        expected,
                        "type {} wanted {wanted:?}",
                        custom_type.len()
                    );
                }
            }
        };
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        check(&manager);
        manager.append_custom(kind, Some(json!({ "n": 1 })));
        let user =
            manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
        let user_id = user["id"].as_str().expect("user id").to_owned();
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        manager.append_custom(kind, Some(json!({ "n": 2, "big": "x".repeat(64 * 1024) })));
        manager.append_custom("other", Some(json!({ "n": 4 })));
        manager.append_custom(&long_kind, Some(json!({ "n": 5 })));
        manager.append_custom(kind, Some(json!("scalar")));
        manager.append_custom(kind, None);
        check(&manager);
        // A branch off an older entry: the lookup spans the whole history, not the current branch.
        manager.set_leaf(Some(&user_id)).expect("leaf");
        manager.append_custom(kind, Some(json!({ "n": 4 })));
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        assert!(
            manager.mirror_trimmed,
            "compaction trims the resident mirror"
        );
        check(&manager);
        manager.append_custom(kind, Some(json!({ "n": 9 })));
        check(&manager);
        // Spilled strings are read back from their blobs.
        manager.resident_store.spill_resident();
        check(&manager);
        let path = manager.session_file().expect("session file").to_owned();
        drop(manager);
        let mut reopened = SessionManager::open(&path, Some(&dir), None, None).expect("open");
        assert!(
            reopened.mirror_trimmed,
            "a load trims to the leaf's latest compaction (senpi#7762)"
        );
        check(&reopened);
        let kept =
            reopened.append_message(json!({ "role": "user", "content": "again", "timestamp": 3 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        reopened.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        reopened.append_compaction("digest", &kept_id, 10, None, None, None);
        assert!(
            reopened.mirror_trimmed,
            "compaction trims the reopened mirror"
        );
        check(&reopened);
        reopened.append_custom(kind, Some(json!({ "n": 1 })));
        check(&reopened);
    }

    /// The fast path is the mirror's verbatim tail only: an entry the trim dropped from the mirror is
    /// found by the file fallback, not in `file_entries`.
    #[test]
    fn a_trimmed_mirror_drops_an_off_branch_custom_that_the_lookup_still_finds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let kind = "compaction.agent-checkpoint";
        manager.append_custom(kind, Some(json!({ "n": 2 })));
        // A branch off the root: the custom above is not on its path.
        manager.reset_leaf();
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        assert!(manager.mirror_trimmed);
        assert!(
            manager
                .file_entries
                .iter()
                .all(|entry| entry.get("data") != Some(&json!({ "n": 2 }))),
            "the trim drops the newest custom of a path the leaf does not take"
        );
        assert_eq!(
            manager.find_latest_custom_data(kind, &mut |data: &Value| {
                (data["n"] == 2).then(|| data.clone())
            }),
            Some(json!({ "n": 2 }))
        );
    }

    #[test]
    fn latest_branch_after_of_types_matches_the_branch_on_a_trimmed_mirror() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let old =
            manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
        let old_id = old["id"].as_str().expect("old id").to_owned();
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        manager.append_custom(
            "goal-continuation-stopped",
            Some(json!({ "reason": "stopped", "at": 3 })),
        );
        assert!(
            manager.mirror_trimmed,
            "compaction trims the resident mirror"
        );
        // The reference: filter `branch(None)` after the start id, `None` when it is not on it.
        let expected = |after: &str| -> Option<Vec<Value>> {
            let branch = manager.branch(None);
            let start = branch.iter().position(|entry| entry["id"] == after)? + 1;
            Some(
                branch[start..]
                    .iter()
                    .filter(|entry| entry["type"] == "custom")
                    .cloned()
                    .collect(),
            )
        };
        for after in [old_id.as_str(), kept_id.as_str()] {
            assert_eq!(
                manager.latest_branch_after_of_types(Some(after), &["custom"]),
                expected(after),
                "start {after}"
            );
        }
        assert_eq!(
            manager
                .latest_branch_after_of_types(Some(&kept_id), &["custom"])
                .map(|entries| entries.len()),
            Some(1)
        );
    }

    #[test]
    fn current_branch_has_entry_matches_the_default_over_get_branch() {
        // The ext-api `has_entry` default over `get_branch()` (`SessionEntry.id` is `""` when
        // the entry has no string id).
        let default = |manager: &SessionManager, id: &str| {
            manager
                .current_branch()
                .iter()
                .any(|entry| entry["id"].as_str().unwrap_or_default() == id)
        };
        let id = |entry: &Value| entry["id"].as_str().expect("id").to_owned();
        let check = |manager: &SessionManager, ids: &[&str], label: &str| {
            for &candidate in ids {
                assert_eq!(
                    manager.current_branch_has_entry(candidate),
                    default(manager, candidate),
                    "{label}: {candidate}"
                );
            }
        };

        let mut plain = SessionManager::in_memory("/tmp", None, None);
        assert!(!plain.current_branch_has_entry(""));
        let root =
            id(&plain.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 })));
        let off =
            id(&plain.append_message(json!({ "role": "user", "content": "b", "timestamp": 2 })));
        plain
            .set_leaf(Some(root.as_str()))
            .expect("branch from root");
        let leaf =
            id(&plain.append_message(json!({ "role": "user", "content": "c", "timestamp": 3 })));
        assert!(
            plain.contains_entry(&off),
            "off is present but off the branch"
        );
        assert!(plain.current_branch_has_entry(&root));
        assert!(plain.current_branch_has_entry(&leaf));
        assert!(!plain.current_branch_has_entry(&off));
        check(
            &plain,
            &[root.as_str(), off.as_str(), leaf.as_str(), "missing", ""],
            "plain",
        );
        plain.reset_leaf();
        assert!(!plain.current_branch_has_entry(&root));
        check(&plain, &[root.as_str(), leaf.as_str(), ""], "null leaf");

        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut trimmed = SessionManager::create(&dir, Some(&dir), None);
        let old =
            id(&trimmed
                .append_message(json!({ "role": "user", "content": "old", "timestamp": 1 })));
        let assistant = id(&trimmed.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        ));
        let kept =
            id(&trimmed
                .append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 })));
        trimmed.append_compaction("digest", &kept, 10, None, None, None);
        let off =
            id(&trimmed
                .append_message(json!({ "role": "user", "content": "off", "timestamp": 3 })));
        trimmed
            .set_leaf(Some(kept.as_str()))
            .expect("branch from kept");
        let after =
            id(&trimmed
                .append_message(json!({ "role": "user", "content": "after", "timestamp": 4 })));
        assert!(
            trimmed.mirror_trimmed,
            "the compaction trims the resident mirror"
        );
        assert!(!trimmed.contains_entry(&old), "old is trimmed");
        assert!(
            trimmed.contains_entry(&off),
            "off is present but off the branch"
        );
        let ids = [
            old.as_str(),
            assistant.as_str(),
            kept.as_str(),
            off.as_str(),
            after.as_str(),
            "missing",
            "",
        ];
        // An indexed leaf: the trimmed, re-linked branch, which no longer reaches `old`.
        assert!(!trimmed.current_branch_has_entry(&old));
        assert!(!trimmed.current_branch_has_entry(&off));
        assert!(trimmed.current_branch_has_entry(&kept));
        check(&trimmed, &ids, "trimmed, indexed leaf");
        // A leaf the mirror does not index: the branch comes from the full on-disk history.
        trimmed.leaf_id = Some(old.clone());
        assert!(trimmed.current_branch_has_entry(&old));
        assert!(!trimmed.current_branch_has_entry(&kept));
        check(&trimmed, &ids, "trimmed, unindexed leaf");
    }

    #[test]
    fn entries_after_refuses_a_skip_that_predates_a_mirror_trim() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        for _ in 0..4 {
            manager.append_thinking_level_change("high", None);
        }
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        let skip = manager.get_entry_count();
        manager.append_message(json!({ "role": "user", "content": "dropped", "timestamp": 2 }));
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 3 }));
        manager.append_compaction(
            "digest",
            kept["id"].as_str().expect("kept id"),
            10,
            None,
            None,
            None,
        );
        assert!(manager.entries_after(skip).is_none());
        let after_trim = manager.get_entry_count();
        manager.append_message(json!({ "role": "user", "content": "after", "timestamp": 4 }));
        assert_eq!(
            manager
                .entries_after(after_trim)
                .expect("resident tail")
                .len(),
            1
        );
    }

    fn entries_view_is_built(manager: &SessionManager) -> bool {
        manager
            .entries_cache
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    #[test]
    fn entries_tail_materializes_only_the_suffix_of_a_resident_history() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        for turn in 0..10 {
            manager.append_message(
                json!({ "role": "user", "content": format!("turn {turn}"), "timestamp": turn }),
            );
        }
        manager.invalidate_entries_cache();
        let tail = manager.entries_tail(3);
        assert!(!entries_view_is_built(&manager));
        let whole = manager.entries();
        assert_eq!(tail, whole[7..].to_vec());
        assert_eq!(manager.entries_tail(50), whole);
    }

    #[test]
    fn entries_tail_matches_entries_across_a_mirror_trim() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        for turn in 0..6 {
            manager.append_message(
                json!({ "role": "user", "content": format!("turn {turn}"), "timestamp": turn }),
            );
            manager.append_message(
                json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
            );
        }
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 99 }));
        manager.append_compaction(
            "digest",
            kept["id"].as_str().expect("kept id"),
            10,
            None,
            None,
            None,
        );
        assert!(manager.mirror_trimmed);
        for turn in 0..3 {
            manager.append_message(
                json!({ "role": "user", "content": format!("after {turn}"), "timestamp": 100 + turn }),
            );
        }
        let count = manager.get_entry_count();
        assert!(manager.entries_after(count - 2).is_some());
        assert!(manager.entries_after(count - 5).is_none());
        manager.invalidate_entries_cache();
        let resident = manager.entries_tail(2);
        let across_trim = manager.entries_tail(5);
        let beyond_history = manager.entries_tail(count + 3);
        assert!(!entries_view_is_built(&manager));
        let whole = manager.entries();
        assert_eq!(whole.len(), count);
        assert_eq!(resident, whole[whole.len() - 2..].to_vec());
        assert_eq!(across_trim, whole[whole.len() - 5..].to_vec());
        assert_eq!(beyond_history, whole);
    }

    #[test]
    fn a_rewrite_writes_every_mirrored_entry_back_to_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_str().expect("dir");
        let mut manager = SessionManager::create(dir, Some(dir), None);
        manager.persist_header_now().expect("flush");
        manager.append_message(json!({"role":"user","content":"first","timestamp":1}));
        manager.append_custom("note", Some(json!({"text":"kept"})));
        manager.append_message(json!({"role":"user","content":"second","timestamp":2}));
        let file = manager.session_file().expect("file").to_owned();
        let expected: String = manager
            .file_entries
            .iter()
            .map(|entry| format!("{}\n", serialize_entry(entry)))
            .collect();
        std::fs::write(&file, "stale bytes another writer left\n").expect("mark disk input");
        manager.rewrite_file();
        assert_eq!(manager.last_persistence_error(), None);
        assert_eq!(std::fs::read_to_string(&file).expect("rewritten"), expected);
        let reread = SessionManager::open(&file, Some(dir), None, None).expect("reopen");
        assert_eq!(reread.entries(), manager.entries());
        assert_eq!(reread.entries().len(), 3);
    }

    /// senpi#8483: a rewrite may only write the whole history. A trimmed mirror holds the tail only, and an
    /// entry set without its header would write a file that reads as a session and is not.
    #[test]
    fn a_rewrite_refuses_a_trimmed_mirror_or_a_headerless_transcript() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::in_memory(&dir, None, None);
        assert_eq!(manager.assert_complete_transcript(), Ok(()));
        manager.file_entries = vec![json!({"type":"message","id":"m1"})];
        assert_eq!(
            manager.assert_complete_transcript(),
            Err("Cannot rewrite a session from an incomplete transcript".to_owned())
        );
        manager.file_entries = vec![json!({"type":"session","id":"s1"})];
        assert_eq!(manager.assert_complete_transcript(), Ok(()));
        manager.mirror_trimmed = true;
        assert_eq!(
            manager.assert_complete_transcript(),
            Err("Cannot rewrite a session from an incomplete transcript".to_owned())
        );
    }

    #[test]
    fn in_memory_managers_never_touch_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::in_memory(&dir, None, None);
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        assert!(manager.session_file().is_none());
        assert_eq!(manager.entries().len(), 1);
        assert_eq!(std::fs::read_dir(tmp.path()).expect("read_dir").count(), 0);
    }

    #[test]
    fn has_context_messages_tracks_context_entries_on_the_current_branch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::in_memory(&dir, None, None);
        assert!(!manager.has_context_messages());
        manager.append_thinking_level_change("high", None);
        assert!(!manager.has_context_messages());
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        assert!(manager.has_context_messages());
    }

    #[test]
    fn the_switch_context_check_agrees_with_the_hydrated_context_for_every_entry_shape() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::in_memory(&dir, None, None);
        let hydrated = |manager: &SessionManager| !manager.current_context().messages.is_empty();
        assert!(!manager.has_context_messages_for_switch());
        assert!(!hydrated(&manager));
        // A thinking-level change projects no context message: both checks stay false.
        manager.append_thinking_level_change("high", None);
        assert!(!manager.has_context_messages_for_switch());
        assert!(!hydrated(&manager));
        // A configuration update does project one, which plain `has_context_messages` misses.
        manager.append_configuration_update("high");
        assert!(!manager.has_context_messages());
        assert!(manager.has_context_messages_for_switch());
        assert!(hydrated(&manager));
    }

    #[test]
    fn session_file_name_id_reads_the_id_a_file_name_carries() {
        assert_eq!(
            session_file_name_id("/s/2026-01-02T03-04-05-678Z_abc-1.jsonl").as_deref(),
            Some("abc-1")
        );
        assert_eq!(
            session_file_name_id("/s/2026-01-02T03-04-05-678Z_-bad.jsonl"),
            None
        );
        assert_eq!(session_file_name_id("/s/notes.jsonl"), None);
        assert_eq!(
            session_file_name_id("/s/2026-01-02T03-04-05-678Z_abc.json"),
            None
        );
    }

    #[test]
    fn creating_a_session_at_a_named_path_adopts_the_file_name_id() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("2026-01-02T03-04-05-678Z_named-id.jsonl");
        let cwd = tmp.path().to_string_lossy().into_owned();
        let manager =
            SessionManager::open(&path.to_string_lossy(), None, Some(&cwd), None).expect("open");
        assert_eq!(manager.session_id(), "named-id");
        assert!(
            path.exists(),
            "a file-name id is caller-chosen, so the file is written eagerly"
        );
    }

    #[test]
    fn append_owned_message_stores_the_input_source_on_the_entry_only() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let entry = manager.append_owned_message(
            json!({ "role": "user", "content": "hi" }),
            Some(maho_ext_api::InputSource::Extension),
        );
        assert_eq!(entry["inputSource"], "extension");
        assert!(entry["message"].get("inputSource").is_none());
        let plain = manager.append_owned_message(json!({ "role": "user", "content": "hi" }), None);
        assert!(plain.get("inputSource").is_none());
    }

    static COUNT_MESSAGES: crate::session_history_reduce::HistoryReducer<usize> =
        crate::session_history_reduce::HistoryReducer {
            initial: || 0,
            add: |state, entry| {
                *state += usize::from(entry.get("type").and_then(Value::as_str) == Some("message"))
            },
        };

    /// A keep predicate is tested on the resident form before materializing, so a predicate that
    /// reads only short identifying fields selects the same entries as filtering the materialized
    /// history, on a fresh manager and on a reopened one whose mirror was trimmed by compaction.
    #[test]
    fn resident_keep_predicates_select_the_same_entries_as_filtering_the_materialized_history() {
        const MARKER: &str = "[tool_search:activated";
        let marker_or_token = |entry: &Value| {
            entry.to_string().contains(MARKER)
                || crate::session_resident_store::contains_resident_token(entry)
        };
        let user = |entry: &Value| entry["type"] == "message" && entry["message"]["role"] == "user";
        let restored = |entry: &Value| {
            entry["type"] == "custom"
                || (entry["type"] == "message" && entry["message"]["role"] == "assistant")
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(
            json!({ "role": "user", "content": "x".repeat(64 * 1024), "timestamp": 1 }),
        );
        manager.append_message(json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "a".repeat(64 * 1024) }],
            "provider": "p",
            "model": "m"
        }));
        // Markers inside strings the store tokenizes: 64 KiB always, 2 KiB once reloaded.
        manager.append_message(json!({
            "role": "user",
            "content": format!("{MARKER}]{}", "m".repeat(64 * 1024)),
            "timestamp": 2
        }));
        manager.append_custom("rule-activation", Some(json!({ "note": "r".repeat(2048) })));
        manager.append_custom(
            "tool-search-note",
            Some(json!({ "note": format!("{MARKER}]{}", "k".repeat(2048)) })),
        );
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 3 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        manager.append_message(json!({ "role": "user", "content": "after", "timestamp": 4 }));
        let path = manager.session_file().expect("session file").to_owned();
        let reopened = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");
        let predicates: [&dyn Fn(&Value) -> bool; 3] = [&marker_or_token, &user, &restored];
        for manager in [&manager, &reopened] {
            let all = manager.entries();
            for (index, &keep) in predicates.iter().enumerate() {
                let mut visited = Vec::new();
                manager.for_each_entry(keep, &mut |entry| visited.push(entry));
                // The marker predicate also accepts a token, whose hidden text may hold the marker,
                // so the scan filters the materialized entries again as its callers do.
                let marker_kept = |entries: Vec<Value>| -> Vec<Value> {
                    if index == 0 {
                        entries
                            .into_iter()
                            .filter(|entry| entry.to_string().contains(MARKER))
                            .collect()
                    } else {
                        entries
                    }
                };
                let expected = all.iter().filter(|&entry| keep(entry)).cloned().collect();
                assert_eq!(
                    marker_kept(visited),
                    marker_kept(expected),
                    "predicate {index}"
                );
            }
            let markers = all
                .iter()
                .filter(|entry| entry.to_string().contains(MARKER))
                .count();
            assert_eq!(markers, 2);
        }
        assert!(
            manager.mirror_trimmed,
            "compaction trims the resident mirror"
        );
    }

    #[test]
    fn reduce_history_folds_appended_entries_and_restarts_on_a_new_session() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(json!({ "role": "user", "content": "a" }));
        assert_eq!(manager.reduce_history(&COUNT_MESSAGES), 1);
        manager.append_message(json!({ "role": "user", "content": "b" }));
        assert_eq!(manager.reduce_history(&COUNT_MESSAGES), 2);
        manager.new_session(None);
        assert_eq!(manager.reduce_history(&COUNT_MESSAGES), 0);
    }

    static BRANCH_IDS_FOLD: crate::session_history_reduce::HistoryReducer<Vec<String>> =
        crate::session_history_reduce::HistoryReducer {
            initial: Vec::new,
            add: |ids, entry| {
                if let Some(id) = entry.get("id").and_then(Value::as_str) {
                    ids.push(id.to_owned());
                }
            },
        };

    #[test]
    fn reduce_history_branch_keeps_a_selected_path_apart_from_all_entries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        writer.persist_header_now().expect("persist");
        let id_of = |entry: Value| entry["id"].as_str().expect("id").to_owned();
        let root = id_of(
            writer.append_message(json!({ "role": "user", "content": "root", "timestamp": 1 })),
        );
        let abandoned = id_of(writer.append_custom("note", Some(json!("abandoned"))));
        writer.set_leaf(Some(&root)).expect("leaf");
        let selected = id_of(writer.append_custom("note", Some(json!("selected"))));
        let kept = id_of(
            writer.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 })),
        );
        let tip = id_of(writer.append_compaction("summary", &kept, 100, None, None, None));
        let file = writer.session_file().expect("session file").to_owned();
        drop(writer);

        let mut session = SessionManager::open(&file, Some(&dir), None, None).expect("open");
        assert!(session.mirror_trimmed);
        assert_eq!(
            session.reduce_history(&BRANCH_IDS_FOLD),
            vec![
                root.clone(),
                abandoned.clone(),
                selected.clone(),
                kept.clone(),
                tip.clone(),
            ]
        );
        assert_eq!(
            session.reduce_history_branch(&BRANCH_IDS_FOLD, &tip),
            vec![root.clone(), selected.clone(), kept.clone(), tip.clone()]
        );
        assert!(!session.has_materialized_view());
        assert_eq!(
            session.reduce_history_branch(&BRANCH_IDS_FOLD, &abandoned),
            vec![root.clone(), abandoned.clone()]
        );
        assert!(!session.has_materialized_view());
        let next = id_of(session.append_custom("note", Some(json!("next"))));
        assert_eq!(
            session.reduce_history_branch(&BRANCH_IDS_FOLD, &next),
            vec![
                root.clone(),
                selected.clone(),
                kept.clone(),
                tip.clone(),
                next.clone(),
            ]
        );
        assert!(
            session
                .reduce_history_branch(&BRANCH_IDS_FOLD, "absent")
                .is_empty()
        );
        assert_eq!(
            session.reduce_history(&BRANCH_IDS_FOLD),
            vec![root, abandoned, selected, kept, tip, next]
        );
        assert!(!session.has_materialized_view());
    }

    #[test]
    fn a_branch_fold_of_a_resident_mirror_leaves_no_cached_mirror() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(json!({ "role": "user", "content": "root", "timestamp": 1 }));
        let second = manager.append_custom("note", Some(json!("child")));
        let tip = second["id"].as_str().expect("id").to_owned();
        assert!(!manager.mirror_trimmed);
        let folded = manager.reduce_history_branch(&BRANCH_IDS_FOLD, &tip);
        assert_eq!(folded.len(), 2);
        assert!(!manager.has_materialized_view());
    }

    static KEYED_FOLD_ADDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn keyed_fold_initial() -> Value {
        json!({ "entries": [] })
    }

    fn keyed_fold_add(state: &mut Value, entry: &Value) {
        KEYED_FOLD_ADDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(entries) = state["entries"].as_array_mut() {
            entries.push(entry.clone());
        }
    }

    fn walked_entries(manager: &SessionManager) -> Vec<Value> {
        let mut walked = Vec::new();
        manager.for_each_entry(&|_| true, &mut |entry| walked.push(entry));
        walked
    }

    fn joined_probe_initial() -> Value {
        json!("")
    }

    fn joined_probe_add(_: &mut Value, _: &Value) {
        panic!("the load seeded this branch, so nothing reads the history again");
    }

    fn joined_probe_project(entry: &Value) -> Option<Value> {
        (entry["customType"] == "fold-probe").then(|| entry["data"].clone())
    }

    fn joined_probe_apply(state: &mut Value, fact: Value) {
        *state = json!(format!(
            "{}{}",
            state.as_str().unwrap_or_default(),
            fact.as_str().unwrap_or_default()
        ));
    }

    /// Opens a session file made of `lines` and returns what the load folded for its leaf.
    fn folded_at_load(lines: &[Value]) -> Value {
        let key = 0x5eed_0001usize;
        crate::session_history_reduce::fold_branch_at_load_json(
            key,
            joined_probe_initial,
            joined_probe_add,
            joined_probe_project,
            joined_probe_apply,
        );
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("2026-09-24T01-00-00-000Z_sess.jsonl");
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, text).expect("write");
        let opened = SessionManager::open(
            &path.to_string_lossy(),
            Some(&tmp.path().to_string_lossy()),
            None,
            None,
        )
        .expect("open");
        let leaf = opened.leaf_id().expect("leaf").to_owned();
        opened.reduce_branch_history_keyed(key, &leaf, joined_probe_initial, joined_probe_add)
    }

    #[test]
    fn a_load_fold_sees_the_long_strings_of_the_active_branch() {
        let long = "x".repeat(4096);
        let probe = |id: &str, parent: Option<&str>, data: &str| json!({ "type": "custom", "id": id, "parentId": parent, "timestamp": "2026-09-24T01:00:01.000Z", "customType": "fold-probe", "data": data });
        let folded = folded_at_load(&[
            header("sess", Some(CURRENT_SESSION_VERSION), "/w"),
            probe("a", None, &long),
            probe("sibling", Some("a"), "sibling"),
            probe("b", Some("a"), "end"),
        ]);
        assert_eq!(folded, json!(format!("{long}end")));
    }

    #[test]
    fn a_load_fold_runs_over_the_migrated_entries_of_an_old_file() {
        let long = "x".repeat(4096);
        let probe = |data: &str| json!({ "type": "custom", "timestamp": "2026-09-24T01:00:01.000Z", "customType": "fold-probe", "data": data });
        let folded = folded_at_load(&[header("sess", None, "/w"), probe(&long), probe("end")]);
        assert_eq!(folded, json!(format!("{long}end")));
    }

    /// senpi#7600: a fold the caller keys itself keeps its state in the session, so a later call folds only the entries
    /// appended since and still ends where a walk of the whole history does.
    #[test]
    fn reduce_history_keyed_folds_only_the_entries_appended_since_the_last_call() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(json!({ "role": "user", "content": "first" }));
        manager.append_message(json!({ "role": "user", "content": "second" }));
        let key = 0x7600;
        let adds = || KEYED_FOLD_ADDS.load(std::sync::atomic::Ordering::SeqCst);

        let first = manager.reduce_history_keyed(key, keyed_fold_initial, keyed_fold_add);
        let held = walked_entries(&manager);
        assert_eq!(
            first["entries"],
            json!(held),
            "the first fold sees every entry for_each_entry visits, in the same form"
        );
        assert_eq!(adds(), held.len());

        manager.append_message(json!({ "role": "user", "content": "third" }));
        let second = manager.reduce_history_keyed(key, keyed_fold_initial, keyed_fold_add);
        let all = walked_entries(&manager);
        assert!(all.len() > held.len(), "the append added an entry");
        assert_eq!(
            second["entries"],
            json!(all),
            "the memoized state ends where a walk of the whole history does"
        );
        assert_eq!(
            adds(),
            all.len(),
            "each entry is folded once across both calls, so the second call folded only the appended ones"
        );

        let unchanged = manager.reduce_history_keyed(key, keyed_fold_initial, keyed_fold_add);
        assert_eq!(unchanged, second);
        assert_eq!(adds(), all.len(), "an unchanged history folds nothing");

        let other = manager.reduce_history_keyed(key + 1, keyed_fold_initial, keyed_fold_add);
        assert_eq!(
            other, second,
            "a fold under a key of its own starts from the whole history"
        );
        assert_eq!(adds(), 2 * all.len());

        manager.new_session(None);
        let restarted = manager.reduce_history_keyed(key, keyed_fold_initial, keyed_fold_add);
        assert_eq!(
            restarted["entries"],
            json!(walked_entries(&manager)),
            "a new session never inherits the old history's state"
        );
    }
}

#[cfg(test)]
mod compaction_reply_language_tests {
    use super::*;

    fn long_output() -> String {
        let sentence = "The build finished and every check reported green on this head. ";
        sentence.repeat(4000usize.div_ceil(sentence.len()) + 1)
    }

    fn tool_call(manager: &mut SessionManager, id: &str) -> String {
        let entry = manager.append_message(json!({
            "role": "assistant",
            "content": [{"type": "toolCall", "id": id, "name": "read", "arguments": {}}],
            "provider": "p", "model": "m", "stopReason": "toolUse", "timestamp": 2,
        }));
        entry["id"].as_str().expect("tool call id").to_owned()
    }

    /// The caller's half of the append: the reply language read from the context the compaction replaces.
    fn replacing_context_extras(manager: &SessionManager) -> CompactionEntryExtras {
        CompactionEntryExtras {
            reply_language: Some(
                crate::compaction_reply_language::compaction_reply_language_fields(
                    &manager.current_context().messages,
                ),
            ),
            ..Default::default()
        }
    }

    fn tool_result(manager: &mut SessionManager, id: &str, text: &str) {
        manager.append_message(json!({
            "role": "toolResult", "toolCallId": id, "toolName": "read",
            "content": [{"type": "text", "text": text}], "isError": false, "timestamp": 3,
        }));
    }

    fn summary_note(messages: &[Value]) -> Option<Value> {
        messages
            .iter()
            .find(|message| {
                message.get("role").and_then(Value::as_str) == Some("compactionSummary")
            })
            .map(|message| {
                json!({
                    "userLanguage": message.get("userLanguage"),
                    "userLanguageRequested": message.get("userLanguageRequested"),
                })
            })
    }

    #[test]
    fn append_compaction_records_the_reply_language_and_the_summary_keeps_it() {
        // Given a Korean user turn followed by a long English tool result.
        let mut manager = SessionManager::in_memory("", None, None);
        manager.append_message(json!({"role": "user", "content": "빌드 로그 확인하고 실패한 테스트 고쳐줘", "timestamp": 1}));
        tool_call(&mut manager, "call-1");
        tool_result(&mut manager, "call-1", &long_output());
        let first_kept = tool_call(&mut manager, "call-2");
        tool_result(&mut manager, "call-2", "ok");

        // When the compaction is appended with the language read from the context it replaces.
        let extras = replacing_context_extras(&manager);
        let entry = manager.append_compaction_with(
            "## 1. User Requests (Verbatim)\n- Fix the failing test.",
            &first_kept,
            1000,
            extras,
        );

        // Then the entry records the language the turn established, and the projected summary
        // carries the same record into convert_to_llm.
        assert_eq!(entry["userLanguage"], json!("Korean"));
        assert_eq!(entry["userLanguageRequested"], json!(false));
        let context = manager.current_context();
        assert_eq!(
            summary_note(&context.messages),
            Some(json!({"userLanguage": "Korean", "userLanguageRequested": false}))
        );
        let converted = crate::messages::convert_to_llm(context.messages.clone());
        let note = crate::user_language::reply_language_note("Korean", false);
        let noted = converted.iter().filter(|message| {
            message["content"].as_array().is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    block["text"]
                        .as_str()
                        .is_some_and(|text| text.contains(note.as_str()))
                })
            })
        });
        assert_eq!(noted.count(), 1);
    }

    #[test]
    fn chained_compactions_keep_the_recorded_reply_language() {
        // Given a first compaction that recorded a requested language.
        let mut manager = SessionManager::in_memory("", None, None);
        manager.append_message(json!({"role": "user", "content": "영어로 답해줘", "timestamp": 1}));
        tool_call(&mut manager, "call-1");
        tool_result(&mut manager, "call-1", &long_output());
        let first_kept = tool_call(&mut manager, "call-2");
        tool_result(&mut manager, "call-2", "ok");

        let extras = replacing_context_extras(&manager);
        let first = manager.append_compaction_with("first summary", &first_kept, 1000, extras);
        assert_eq!(first["userLanguage"], json!("English"));
        assert_eq!(first["userLanguageRequested"], json!(true));

        // And a second, chained compaction over the already-compacted context.
        tool_call(&mut manager, "call-3");
        tool_result(&mut manager, "call-3", &long_output());
        let second_kept = tool_call(&mut manager, "call-4");
        tool_result(&mut manager, "call-4", "ok");
        let extras = replacing_context_extras(&manager);
        let second = manager.append_compaction_with("second summary", &second_kept, 1000, extras);

        // Then the second entry still records the requested language from the first summary.
        assert_eq!(second["userLanguage"], json!("English"));
        assert_eq!(second["userLanguageRequested"], json!(true));
    }

    #[test]
    fn a_pre_record_compaction_falls_back_to_the_user_messages_on_the_path() {
        // Given a compaction entry written before the record existed.
        let mut manager = SessionManager::in_memory("", None, None);
        manager.append_message(
            json!({"role": "user", "content": "빌드 로그 확인해줘", "timestamp": 1}),
        );
        let first_kept = tool_call(&mut manager, "call-1");
        tool_result(&mut manager, "call-1", "ok");
        let extras = replacing_context_extras(&manager);
        let entry = manager.append_compaction_with("legacy summary", &first_kept, 10, extras);
        assert_eq!(entry["userLanguage"], json!("Korean"));

        let mut entries = manager.entries();
        for entry in entries
            .iter_mut()
            .filter(|entry| entry_type(entry) == "compaction")
        {
            entry
                .as_object_mut()
                .expect("compaction entry")
                .remove("userLanguage");
            entry
                .as_object_mut()
                .expect("compaction entry")
                .remove("userLanguageRequested");
        }
        let context = build_session_context(&entries, None);

        // Then the projection reads the language from the user messages still on the path.
        assert_eq!(
            summary_note(&context.messages),
            Some(json!({"userLanguage": "Korean", "userLanguageRequested": false}))
        );
    }

    #[test]
    fn the_append_itself_reads_no_history_for_the_reply_language() {
        // Given a Korean user turn in the context the compaction replaces.
        let mut manager = SessionManager::in_memory("", None, None);
        manager.append_message(json!({"role": "user", "content": "빌드 로그 확인하고 실패한 테스트 고쳐줘", "timestamp": 1}));
        let first_kept = tool_call(&mut manager, "call-1");
        tool_result(&mut manager, "call-1", "ok");

        // When the compaction is appended without a language the caller read.
        let entry = manager.append_compaction("summary", &first_kept, 10, None, None, None);

        // Then the entry records none: the append read no history for it (senpi#8472).
        assert!(entry.get("userLanguage").is_none());
        assert!(entry.get("userLanguageRequested").is_none());
    }

    #[test]
    fn the_reply_language_is_read_from_the_text_of_a_spilled_user_turn() {
        // Given a Korean user turn long enough to live in the resident store as a token (omo#11527).
        let mut manager = SessionManager::in_memory("", None, None);
        let korean = "빌드 로그 확인하고 실패한 테스트 고쳐줘. ".repeat(2_000);
        manager.append_message(json!({"role": "user", "content": korean, "timestamp": 1}));
        let spilled = manager.file_entries.last().expect("user row")["message"]["content"]
            .as_str()
            .is_some_and(|text| {
                text.starts_with(crate::session_resident_store::RESIDENT_STRING_PREFIX)
            });
        assert!(spilled, "the turn is resident out of line");
        let first_kept = tool_call(&mut manager, "call-1");
        tool_result(&mut manager, "call-1", "ok");

        // When the caller reads the language from the context the compaction replaces.
        let extras = replacing_context_extras(&manager);
        let entry = manager.append_compaction_with("summary", &first_kept, 10, extras);

        // Then it is read from the user's own words, not from the token that stands for them.
        assert_eq!(entry["userLanguage"], json!("Korean"));
        assert_eq!(entry["userLanguageRequested"], json!(false));
    }
}

#[cfg(test)]
mod prune_sessions_tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn aged(path: &Path, days: u64) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open");
        file.set_modified(SystemTime::now() - Duration::from_secs(days * 86_400))
            .expect("mtime");
    }

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().expect("root");
        let project = root.path().join("--proj--");
        std::fs::create_dir(&project).expect("project");
        (root, project)
    }

    #[test]
    fn prune_sessions_removes_old_and_keeps_recent_and_current() {
        let (root, project) = fixture();
        let (old, recent, current) = (
            project.join("old.jsonl"),
            project.join("recent.jsonl"),
            project.join("cur.jsonl"),
        );
        for path in [&old, &recent, &current] {
            std::fs::write(path, "{}\n").expect("write");
        }
        aged(&old, 40);
        aged(&current, 40);
        aged(&recent, 1);
        let removed = prune_sessions(root.path(), 30, &current, SystemTime::now()).expect("prune");
        assert_eq!(removed, 1);
        assert!(!old.exists() && recent.exists() && current.exists());
    }

    #[test]
    fn new_session_sidecar_is_locked_from_creation_and_survives_first_persist() {
        let dir = tempfile::tempdir().expect("session dir");
        let dir = dir.path().to_string_lossy();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let file = manager.session_file().expect("session file").to_owned();
        assert!(!Path::new(&file).exists());
        assert!(manager.retention_lock_error().is_none());
        manager.append_message(json!({ "role": "user", "content": "a" }));
        manager.append_message(json!({ "role": "assistant", "content": [] }));
        assert!(Path::new(&file).exists());
        // A separate handle on the sidecar cannot take the lock while the manager lives.
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(retention_lock_path(Path::new(&file)))
            .expect("sidecar");
        assert!(probe.try_lock().is_err());
        // The session file itself is never locked, so writers on any platform are unaffected.
        let session = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)
            .expect("open");
        assert!(session.try_lock().is_ok());
        drop(session);
        drop(manager);
        assert!(probe.try_lock().is_ok());
    }

    #[test]
    fn prune_sessions_keeps_locked_and_non_jsonl_files() {
        let (root, project) = fixture();
        let (locked, text) = (project.join("locked.jsonl"), project.join("notes.txt"));
        std::fs::write(&locked, "{}\n").expect("write");
        std::fs::write(&text, "x").expect("write");
        aged(&locked, 40);
        aged(&text, 40);
        let holder = open_retention_lock(&locked).expect("sidecar lock");
        #[cfg(unix)]
        let sidecar = retention_lock_path(&locked);
        let removed = prune_sessions(
            root.path(),
            30,
            Path::new("/nonexistent"),
            SystemTime::now(),
        )
        .expect("prune");
        assert_eq!(removed, 0);
        assert!(locked.exists() && text.exists());
        drop(holder);
        let removed = prune_sessions(
            root.path(),
            30,
            Path::new("/nonexistent"),
            SystemTime::now(),
        )
        .expect("prune");
        assert_eq!(removed, 1);
        assert!(!locked.exists() && text.exists());
        #[cfg(unix)]
        assert!(!sidecar.exists(), "sidecar removed with its session");
    }

    #[cfg(unix)]
    #[test]
    fn prune_sessions_collects_only_orphan_sidecars() {
        let (root, project) = fixture();
        let (live, orphan_session) = (project.join("live.jsonl"), project.join("gone.jsonl"));
        std::fs::write(&live, "{}\n").expect("write");
        let live_lock = retention_lock_path(&live);
        std::fs::write(&live_lock, "").expect("sidecar");
        std::fs::write(retention_lock_path(&orphan_session), "").expect("orphan");
        let held = open_retention_lock(&project.join("held.jsonl")).expect("held");
        prune_sessions(
            root.path(),
            30,
            Path::new("/nonexistent"),
            SystemTime::now(),
        )
        .expect("prune");
        assert!(live_lock.exists(), "sidecar of an existing session is kept");
        assert!(!retention_lock_path(&orphan_session).exists());
        assert!(held.path.exists(), "locked sidecar is kept");
    }

    #[cfg(unix)]
    #[test]
    fn lock_on_unlinked_sidecar_is_never_trusted() {
        let (_root, project) = fixture();
        let session = project.join("s.jsonl");
        let path = retention_lock_path(&session);
        let orphan = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .expect("sidecar");
        std::fs::remove_file(&path).expect("unlink");
        let replacement = open_retention_lock(&session).expect("new sidecar");
        // The orphan inode locks fine but is reported as not the path's inode.
        assert!(!lock_verified(&orphan, &path).expect("lock orphan"));
        // Locking the replacement through a second handle is contended, not trusted.
        let again = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open");
        assert!(lock_verified(&again, &path).is_err());
        drop(replacement);
        // A path that vanished entirely is also a mismatch.
        std::fs::remove_file(&path).expect("unlink");
        assert!(!lock_verified(&again, &path).expect("lock"));
    }

    #[test]
    fn deletion_check_under_lock_skips_freshly_written_files() {
        let (_root, project) = fixture();
        let file = project.join("s.jsonl");
        std::fs::write(&file, "{}\n").expect("write");
        let cutoff = SystemTime::now() - Duration::from_secs(30 * 86_400);
        aged(&file, 40);
        assert!(is_idle_since(&file, cutoff));
        // The session wrote after the initial scan: the mtime is fresh again.
        aged(&file, 1);
        assert!(!is_idle_since(&file, cutoff));
        assert!(!is_idle_since(&project.join("missing.jsonl"), cutoff));
    }

    #[test]
    fn dropping_a_session_leaves_its_sidecar() {
        let dir = tempfile::tempdir().expect("session dir");
        let dir = dir.path().to_string_lossy();
        let manager = SessionManager::create(&dir, Some(&dir), None);
        let sidecar = retention_lock_path(Path::new(manager.session_file().expect("file")));
        assert!(sidecar.exists());
        drop(manager);
        assert!(sidecar.exists());
    }

    #[cfg(unix)]
    #[test]
    fn prune_sessions_does_not_follow_symlinks() {
        let (root, project) = fixture();
        let outside = tempfile::tempdir().expect("outside");
        let target = outside.path().join("victim.jsonl");
        std::fs::write(&target, "{}\n").expect("write");
        aged(&target, 40);
        std::os::unix::fs::symlink(&target, project.join("link.jsonl")).expect("file link");
        std::os::unix::fs::symlink(outside.path(), root.path().join("dirlink")).expect("dir link");
        let removed = prune_sessions(
            root.path(),
            30,
            Path::new("/nonexistent"),
            SystemTime::now(),
        )
        .expect("prune");
        assert_eq!(removed, 0);
        assert!(target.exists());
    }

    #[test]
    fn prune_sessions_invalid_retention_value_is_a_no_op() {
        assert_eq!(parse_retention_days(None), Ok(None));
        assert_eq!(parse_retention_days(Some(30.0)), Ok(Some(30)));
        for bad in [-1.0, 0.0, 1.5, f64::NAN, f64::INFINITY] {
            assert!(parse_retention_days(Some(bad)).is_err(), "{bad}");
        }
    }
}

/// senpi test/suite/regressions/3263-discard-conversation-free-session.test.ts and
/// 3864-lifecycle-only-file-discard.test.ts.
#[cfg(test)]
mod discard_header_only_file_tests {
    use super::*;

    fn started() -> (tempfile::TempDir, SessionManager, String) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().to_string_lossy().into_owned();
        let manager = SessionManager::create(&path, Some(&path), None);
        let file = manager.session_file().expect("session file").to_owned();
        (dir, manager, file)
    }

    fn exists(file: &str) -> bool {
        Path::new(file).exists()
    }

    #[test]
    fn discards_a_header_only_file_that_extensions_added_startup_bookkeeping_to() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom_marked("pi-rules.scan", Some(json!({"rules": []})), true);
        manager.append_custom_marked("repository-identity", Some(json!({"root": "/r"})), true);
        assert!(exists(&file));
        assert!(manager.discard_header_only_file());
        assert!(!exists(&file));
        assert!(!manager.is_flushed());
    }

    #[test]
    fn the_artifacts_go_with_a_discarded_session_and_stay_with_a_kept_one() {
        for kept in [false, true] {
            let (_dir, mut manager, file) = started();
            manager.persist_header_now().expect("header");
            let artifacts = crate::session_artifacts::session_artifacts_dir(&file);
            std::fs::create_dir(&artifacts).expect("artifacts");
            std::fs::write(artifacts.join("eval-1.log"), "kernel output\n").expect("eval log");
            if kept {
                converse(&mut manager);
            }
            assert_eq!(manager.discard_header_only_file(), !kept);
            assert_eq!(artifacts.exists(), kept);
        }
    }

    fn converse(manager: &mut SessionManager) {
        manager.append_message(json!({"role": "user", "content": "question", "timestamp": 1}));
        manager.append_message(json!({"role": "assistant", "content": [], "timestamp": 2}));
    }

    /// senpi#3904: another manager opened the minted path first and wrote just the header.
    #[test]
    fn the_first_flush_takes_over_a_file_that_holds_only_this_sessions_header() {
        let (_dir, mut manager, file) = started();
        let mut header = manager.header().expect("header");
        header["peer"] = json!(true);
        std::fs::write(&file, format!("{}\n", serialize_entry(&header))).expect("peer header");
        converse(&mut manager);
        assert_eq!(manager.last_persistence_error(), None);
        let lines: Vec<Value> = std::fs::read_to_string(&file)
            .expect("session file")
            .lines()
            .map(|line| serde_json::from_str(line).expect("entry"))
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], header);
        assert_eq!(lines[2]["message"]["role"], "assistant");
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn a_header_only_file_is_discarded_only_by_the_manager_that_created_it() {
        let (_dir, mut manager, file) = started();
        let header = serialize_entry(&manager.header().expect("header"));
        std::fs::write(&file, format!("{header}\n")).expect("peer header");
        manager.persist_header_now().expect("take over");
        assert!(manager.is_flushed());
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));

        // A session another process holds writes nothing, and is not marked as saved.
        let (_dir, mut manager, file) = started();
        manager
            .ownership
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hold_error = Some("held elsewhere".to_owned());
        assert!(manager.persist_header_now().is_err());
        assert!(!manager.is_flushed());
        assert!(!exists(&file));

        // An empty file holds nothing of anyone's.
        let (_dir, mut manager, file) = started();
        std::fs::write(&file, "").expect("empty file");
        manager.persist_header_now().expect("header");
        assert!(manager.discard_header_only_file());
        assert!(!exists(&file));
    }

    /// senpi#3904: the first flush replaced the whole file, and with it what the other manager had saved.
    #[test]
    fn the_first_flush_leaves_a_file_with_another_writers_entries_alone() {
        for (changed, entry) in [
            (None, "{\"type\":\"message\",\"id\":\"peer\"}\n"),
            (Some(("id", json!("another-session"))), ""),
            (Some(("version", json!(1))), ""),
        ] {
            let (_dir, mut manager, file) = started();
            let mut header = manager.header().expect("header");
            if let Some((key, value)) = changed {
                header[key] = value;
            }
            let saved = format!("{}\n{entry}", serialize_entry(&header));
            std::fs::write(&file, &saved).expect("peer session");
            converse(&mut manager);
            assert!(manager.last_persistence_error().is_some());
            assert!(!manager.is_flushed());
            assert!(manager.persist_header_now().is_err());
            assert_eq!(std::fs::read_to_string(&file).expect("file"), saved);
        }
    }

    // A string past the resident store's threshold is a token in the mirror and the text in the file.
    #[test]
    fn discards_a_header_only_file_whose_bookkeeping_holds_a_long_string() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom_marked(
            "pi-rules.scan",
            Some(json!({"rules": "r".repeat(64 * 1024)})),
            true,
        );
        assert!(manager.discard_header_only_file());
        assert!(!exists(&file));
    }

    // senpi#8483: the TUI that created the header can close with an older view than the writer.
    #[test]
    fn keeps_the_conversation_a_live_second_manager_wrote_on_cleanup() {
        let (dir, mut owner, file) = started();
        owner.persist_header_now().expect("header");
        let path = dir.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::open(&file, Some(&path), None, None).expect("writer");
        for i in 0..64 {
            writer.append_message(
                json!({"role": "user", "content": format!("turn {i}"), "timestamp": i}),
            );
            writer.append_custom("session-lifecycle", Some(json!({"seq": i})));
            writer.append_custom("work-custody", Some(json!({"id": format!("delivery-{i}")})));
        }
        let before = std::fs::read(&file).expect("read");
        assert!(!owner.discard_header_only_file());
        let after = std::fs::read(&file).expect("read");
        assert!(
            after.starts_with(&before),
            "the live writer's conversation stays"
        );
        let reopened = SessionManager::open(&file, Some(&path), None, None).expect("reopen");
        assert_eq!(reopened.header().expect("header")["id"], owner.session_id());
        assert_eq!(
            reopened
                .entries()
                .iter()
                .filter(|entry| entry_type(entry) == "message")
                .count(),
            64
        );
    }

    #[test]
    fn keeps_a_transcript_a_closed_manager_grew_before_cleanup() {
        let (dir, mut owner, file) = started();
        owner.persist_header_now().expect("header");
        let path = dir.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::open(&file, Some(&path), None, None).expect("writer");
        writer.append_message(json!({"role": "user", "content": "turn", "timestamp": 1}));
        writer.append_message(json!({"role": "assistant", "content": [], "timestamp": 2}));
        let before = std::fs::read(&file).expect("read");
        writer.dispose();
        assert!(!owner.discard_header_only_file());
        assert_eq!(std::fs::read(&file).expect("read"), before);
    }

    // senpi#8483: a rejected headerless file stays byte-identical; a newline alone would change it.
    #[test]
    fn opening_a_headerless_transcript_leaves_it_byte_identical() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("tail.jsonl");
        let tail = r#"{"type":"custom","id":"one","parentId":null,"customType":"work-custody"}"#;
        std::fs::write(&path, tail).expect("write");
        let error = SessionManager::open(
            &path.to_string_lossy(),
            Some(&dir.path().to_string_lossy()),
            None,
            None,
        )
        .expect_err("headerless refused");
        assert!(error.contains("Missing or invalid header"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).expect("unchanged"), tail);
    }

    #[test]
    fn keeps_the_file_once_the_session_has_a_user_message() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom("pi-rules.scan", Some(json!({"rules": []})));
        manager.append_message(json!({"role": "user", "content": "hi", "timestamp": 1}));
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn keeps_the_file_once_the_session_has_an_assistant_message() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_message(json!({"role": "assistant", "content": [], "timestamp": 1}));
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn keeps_the_file_once_a_delivered_message_reached_the_model_context() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom_message(
            "session_control_delivery",
            json!("from outside"),
            true,
            Some(json!({"delivery_id": "d1"})),
        );
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn keeps_a_shell_command_the_user_ran_before_the_first_prompt() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_message(json!({
            "role": "bashExecution", "command": "git status", "output": "clean", "exitCode": 0,
            "cancelled": false, "truncated": false, "timestamp": 1
        }));
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn keeps_a_file_whose_custom_entry_was_not_marked_as_startup_bookkeeping() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom(
            "senpi-memory.session-binding",
            Some(json!({"agent": "test"})),
        );
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn persists_the_startup_bookkeeping_mark_on_the_entry() {
        let (dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom_marked("pi-rules.scan", Some(json!({"rules": []})), true);
        manager.append_custom("plain-state", Some(json!({"n": 1})));
        let path = dir.path().to_string_lossy().into_owned();
        let reopened = SessionManager::open(&file, Some(&path), None, None).expect("reopen");
        let marks: Vec<Value> = reopened
            .entries()
            .iter()
            .map(|entry| {
                entry
                    .get("startupBookkeeping")
                    .cloned()
                    .unwrap_or(Value::Null)
            })
            .collect();
        assert_eq!(marks, [json!(true), Value::Null]);
    }

    #[test]
    fn keeps_a_session_the_user_named() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_session_info(Some("planning"));
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn never_deletes_a_file_it_reopened_from_disk() {
        let (dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom_marked("pi-rules.scan", Some(json!({"rules": []})), true);
        let path = dir.path().to_string_lossy().into_owned();
        let mut reopened = SessionManager::open(&file, Some(&path), None, None).expect("reopen");
        assert!(!reopened.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn writes_the_buffered_custom_entries_again_once_a_conversation_starts_after_the_discard() {
        let (dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom_marked("pi-rules.scan", Some(json!({"rules": []})), true);
        assert!(manager.discard_header_only_file());
        manager.append_message(json!({"role": "user", "content": "later", "timestamp": 1}));
        manager.append_message(json!({"role": "assistant", "content": [], "timestamp": 2}));
        assert!(exists(&file));
        let path = dir.path().to_string_lossy().into_owned();
        let reopened = SessionManager::open(&file, Some(&path), None, None).expect("reopen");
        assert_eq!(
            reopened
                .entries()
                .iter()
                .map(|entry| entry_type(entry).to_owned())
                .collect::<Vec<_>>(),
            ["custom", "message", "message"]
        );
    }

    #[test]
    fn discards_a_file_that_only_lifecycle_records_created() {
        for custom_type in ["session-lifecycle", "work-custody", "child-lifecycle"] {
            let (_dir, mut manager, file) = started();
            manager.append_custom(custom_type, Some(json!({"seq": 1})));
            assert!(exists(&file), "{custom_type}");
            assert!(manager.discard_header_only_file(), "{custom_type}");
            assert!(!exists(&file), "{custom_type}");
        }
    }

    #[test]
    fn keeps_a_lifecycle_created_file_once_the_session_has_a_user_message() {
        let (_dir, mut manager, file) = started();
        manager.append_custom("session-lifecycle", Some(json!({"seq": 1})));
        manager.append_message(json!({"role": "user", "content": "hi", "timestamp": 1}));
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }
}

#[cfg(test)]
mod policy_refusal_exchange_tests {
    use super::*;

    fn user(text: &str) -> Value {
        json!({"role": "user", "content": text, "timestamp": 0})
    }

    fn assistant(text: &str) -> Value {
        serde_json::to_value(maho_ai::providers::faux::faux_assistant_message(
            text,
            Default::default(),
        ))
        .expect("assistant")
    }

    fn refusal() -> Value {
        serde_json::to_value(maho_ai::providers::faux::faux_assistant_message(
            "",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(maho_ai::types::StopReason::Error),
                error_message: Some("The model refused to complete the request".to_owned()),
                stop_details: Some(maho_ai::types::AssistantStopDetails::Refusal {
                    explanation: None,
                }),
                ..Default::default()
            },
        ))
        .expect("refusal")
    }

    /// senpi#9702: every model request projects the whole branch, so ordinary messages are lent, not copied.
    #[test]
    fn the_unmaterialized_context_borrows_its_messages_and_equals_the_built_context() {
        let mut manager = SessionManager::in_memory("/workspace", None, None);
        for turn in 0..3 {
            manager.append_message(
                json!({"role": "user", "content": format!("question {turn}"), "timestamp": turn}),
            );
            manager.append_message(json!({"role": "assistant", "content": [{"type": "text", "text": "answer"}], "stopReason": "stop", "timestamp": turn}));
        }
        manager.append_message(json!({"role": "user", "content": null, "timestamp": 9}));
        let lent = manager
            .current_context_messages_unmaterialized()
            .expect("no retained-message checkpoint");
        assert!(
            lent[..6]
                .iter()
                .all(|message| matches!(message, Cow::Borrowed(_)))
        );
        assert_eq!(
            lent[6]["content"],
            json!([]),
            "a missing content is patched"
        );
        let lent: Vec<Value> = lent.into_iter().map(Cow::into_owned).collect();
        assert_eq!(lent, manager.current_context().messages);
    }

    /// senpi policy-refusal-exchange.ts: a refused turn is its input, everything after it up to the
    /// next input, and the refusal itself. The turn before it is untouched.
    #[test]
    fn marks_the_input_tools_and_results_of_a_refused_turn_only() {
        let messages = [
            user("earlier task"),
            assistant("earlier answer"),
            user("flagged task"),
            json!({"role": "assistant", "content": [{"type": "toolCall", "id": "t", "name": "read", "arguments": {}}], "timestamp": 2}),
            json!({"role": "toolResult", "toolCallId": "t", "content": [], "timestamp": 3}),
            refusal(),
            user("later task"),
            assistant("later answer"),
        ];
        let refused = refused_turn_indexes(&messages);
        let ordered = (0..messages.len())
            .filter(|index| refused.contains(index))
            .collect::<Vec<_>>();
        assert_eq!(ordered, [2, 3, 4, 5]);
    }

    /// A refused last turn has no following input to close it: it ends the message list.
    #[test]
    fn a_refused_turn_at_the_end_is_still_marked() {
        let messages = [
            user("earlier"),
            assistant("answer"),
            user("flagged"),
            refusal(),
        ];
        let refused = refused_turn_indexes(&messages);
        let ordered = (0..messages.len())
            .filter(|index| refused.contains(index))
            .collect::<Vec<_>>();
        assert_eq!(ordered, [2, 3]);
    }

    /// senpi#9847: a wake an extension sends after the turn before it has ended opens a turn of its own, so a refusal
    /// that ends that turn takes the wake out, not the task before it.
    #[test]
    fn a_refused_wake_leaves_the_turn_before_it_alone() {
        let messages = [
            user("task"),
            assistant("answer"),
            json!({"role": "custom", "customType": "job", "content": "job finished", "display": true, "timestamp": 3}),
            refusal(),
            user("next"),
        ];
        let refused = refused_turn_indexes(&messages);
        let ordered = (0..messages.len())
            .filter(|index| refused.contains(index))
            .collect::<Vec<_>>();
        assert_eq!(ordered, [2, 3]);
    }

    /// A wake delivered inside a turn only accompanies it: the turn's input is the person's message.
    #[test]
    fn a_wake_inside_a_turn_does_not_open_one() {
        let messages = [
            user("task"),
            json!({"role": "custom", "customType": "job", "content": "job finished", "display": true, "timestamp": 2}),
            refusal(),
        ];
        let refused = refused_turn_indexes(&messages);
        let ordered = (0..messages.len())
            .filter(|index| refused.contains(index))
            .collect::<Vec<_>>();
        assert_eq!(ordered, [0, 2]);
    }

    /// A wake delivered while a tool call is still running only accompanies the turn: the turn stays open across the
    /// tool result, so the wake neither opens a turn nor becomes its input.
    #[test]
    fn a_wake_while_a_tool_call_runs_does_not_open_a_turn() {
        let messages = [
            user("task"),
            json!({"role": "assistant", "content": [{"type": "toolCall", "id": "t", "name": "read", "arguments": {}}], "stopReason": "toolUse", "timestamp": 1}),
            json!({"role": "toolResult", "toolCallId": "t", "content": [], "timestamp": 2}),
            json!({"role": "custom", "customType": "job", "content": "job finished", "timestamp": 3}),
            refusal(),
        ];
        let refused = refused_turn_indexes(&messages);
        let ordered = (0..messages.len())
            .filter(|index| refused.contains(index))
            .collect::<Vec<_>>();
        assert_eq!(ordered, [0, 1, 2, 4]);
        assert_eq!(newest_turn_input(&messages), "task");
    }

    /// Several wakes delivered as one input are marked whole when the turn they opened is refused.
    #[test]
    fn the_wakes_that_opened_a_refused_turn_are_marked_whole() {
        let messages = [
            user("task"),
            assistant("answer"),
            json!({"role": "custom", "customType": "a", "content": "first", "timestamp": 2}),
            json!({"role": "custom", "customType": "b", "content": "second", "timestamp": 3}),
            refusal(),
        ];
        let refused = refused_turn_indexes(&messages);
        let ordered = (0..messages.len())
            .filter(|index| refused.contains(index))
            .collect::<Vec<_>>();
        assert_eq!(ordered, [2, 3, 4]);
    }

    /// What a compaction summary replaced has ended: a wake kept right behind it is the input of its own turn.
    #[test]
    fn a_wake_right_after_a_compaction_summary_opens_its_own_turn() {
        let messages = [
            user("task"),
            json!({"role": "compactionSummary", "summary": "s", "tokensBefore": 1, "timestamp": 2}),
            json!({"role": "custom", "customType": "job", "content": "job finished", "timestamp": 3}),
            refusal(),
        ];
        let refused = refused_turn_indexes(&messages);
        let ordered = (0..messages.len())
            .filter(|index| refused.contains(index))
            .collect::<Vec<_>>();
        assert_eq!(ordered, [2, 3]);
    }

    /// A summary message that opens the conversation has ended what it replaced: the wake behind it opens its own
    /// turn, and a refusal that ends that turn takes the wake out.
    #[test]
    fn a_wake_after_a_leading_branch_summary_opens_its_own_turn() {
        let messages = [
            json!({"role": "branchSummary", "summary": "s", "fromId": "x", "timestamp": 0}),
            json!({"role": "custom", "customType": "job", "content": "job finished", "timestamp": 1}),
            refusal(),
        ];
        let refused = refused_turn_indexes(&messages);
        let ordered = (0..messages.len())
            .filter(|index| refused.contains(index))
            .collect::<Vec<_>>();
        assert_eq!(ordered, [1, 2]);
        assert_eq!(newest_turn_input(&messages), "job finished");
    }

    /// A wake at the front of the conversation has no turn before it to join: it opens its own.
    #[test]
    fn a_leading_wake_opens_a_turn_and_is_marked_with_its_refusal() {
        let messages = [
            json!({"role": "custom", "customType": "job", "content": "job finished", "timestamp": 0}),
            refusal(),
        ];
        let refused = refused_turn_indexes(&messages);
        assert_eq!(refused, [0, 1].into_iter().collect());
        assert_eq!(newest_turn_input(&messages), "job finished");
    }

    /// Several wakes delivered together are one input, so the streak reads all of their texts.
    #[test]
    fn newest_turn_input_reads_the_wakes_delivered_as_one_input() {
        let messages = [
            user("earlier"),
            assistant("answer"),
            json!({"role": "custom", "customType": "a", "content": "first ", "timestamp": 2}),
            json!({"role": "custom", "customType": "b", "content": "second", "timestamp": 3}),
            refusal(),
        ];
        assert_eq!(newest_turn_input(&messages), "first second");
    }

    /// The streak tells two refused inputs apart by the input that opened the newest turn, wake included.
    #[test]
    fn newest_turn_input_names_the_input_that_opened_the_newest_turn() {
        let messages = [
            user("earlier"),
            assistant("answer"),
            user("flagged"),
            refusal(),
        ];
        assert_eq!(newest_turn_input(&messages), "flagged");
        let woke = [
            user("earlier"),
            assistant("answer"),
            json!({"role": "custom", "customType": "job", "content": [{"type": "text", "text": "job "}, {"type": "image", "data": "x", "mimeType": "image/png"}, {"type": "text", "text": "finished"}], "timestamp": 2}),
            refusal(),
        ];
        assert_eq!(newest_turn_input(&woke), "job finished");
        assert_eq!(newest_turn_input::<Value>(&[]), "");
    }

    /// A complete reply that merely mentions the classifier wording is ordinary content.
    #[test]
    fn a_reply_that_quotes_the_wording_marks_nothing() {
        let messages = [
            user("explain"),
            assistant("The log said: Cyber safeguards flagged this message."),
        ];
        assert!(refused_turn_indexes(&messages).is_empty());
    }

    /// senpi#7989: a policy block delivered as error text, with no typed stop details, still marks
    /// its turn - the recorded message alone is enough to recognize it on load.
    #[test]
    fn a_wording_only_refusal_without_typed_details_marks_its_turn() {
        let messages = [
            user("flagged task"),
            json!({"role": "assistant", "content": [], "stopReason": "error", "errorMessage": "Cyber safeguards flagged this message. (invalid_request)", "timestamp": 1}),
        ];
        let refused = refused_turn_indexes(&messages);
        assert_eq!(refused, [0, 1].into_iter().collect());
    }

    fn custom_wake(text: &str) -> Value {
        json!({"role": "custom", "customType": "wake", "content": text, "display": false, "timestamp": 2})
    }

    /// senpi#9847: an error without any content answered nothing, so a wake behind it joins the same
    /// turn and leaves the conversation with it.
    #[test]
    fn an_unanswered_error_leaves_the_wake_behind_it_in_the_same_refused_turn() {
        let messages = [
            user("flagged task"),
            json!({"role": "assistant", "content": [], "stopReason": "error", "errorMessage": "529 overloaded", "timestamp": 1}),
            custom_wake("first wake"),
            refusal(),
            user("a new question"),
        ];
        let refused = refused_turn_indexes(&messages);
        assert_eq!(refused, [0, 1, 2, 3].into_iter().collect());
    }

    /// senpi#9847: a wake that opened its own turn after an answered one is that turn's input, and a
    /// wake behind a compaction summary opens its own turn too.
    #[test]
    fn a_wake_that_opened_a_refused_turn_is_marked_and_a_summary_is_not() {
        let messages = [
            user("task"),
            assistant("an answer"),
            custom_wake("opened the turn"),
            refusal(),
            user("next"),
            refusal(),
        ];
        let refused = refused_turn_indexes(&messages);
        assert_eq!(refused, [2, 3, 4, 5].into_iter().collect());

        let messages = [
            user("task"),
            refusal(),
            json!({"role": "compactionSummary", "summary": "before", "tokensBefore": 9, "timestamp": 3}),
            custom_wake("kept right behind the summary"),
            refusal(),
            user("next"),
        ];
        let refused = refused_turn_indexes(&messages);
        assert_eq!(refused, [0, 1, 3, 4].into_iter().collect());
    }

    /// senpi#9847: a compaction summary ends the turn before it, so a wake kept right behind the summary
    /// opens its own turn even while that earlier turn is unanswered.
    #[test]
    fn a_summary_ends_an_unanswered_turn_and_the_wake_behind_it_opens_a_refused_one() {
        let messages = [
            user("task"),
            json!({"role": "assistant", "content": [], "stopReason": "error", "errorMessage": "529 overloaded", "timestamp": 1}),
            json!({"role": "compactionSummary", "summary": "before", "tokensBefore": 9, "timestamp": 2}),
            custom_wake("kept right behind the summary"),
            refusal(),
        ];
        let refused = refused_turn_indexes(&messages);
        assert_eq!(refused, [3, 4].into_iter().collect());

        let messages = [
            json!({"role": "compactionSummary", "summary": "before", "tokensBefore": 9, "timestamp": 0}),
            custom_wake("kept right behind the summary"),
            refusal(),
        ];
        let refused = refused_turn_indexes(&messages);
        assert_eq!(refused, [1, 2].into_iter().collect());
    }

    /// senpi#9847: a wake inside a turn only accompanies it, so a refused turn leaves it out.
    #[test]
    fn a_wake_inside_a_refused_turn_is_not_marked() {
        let messages = [
            user("flagged task"),
            custom_wake("accompanied the turn"),
            refusal(),
        ];
        let refused = refused_turn_indexes(&messages);
        assert_eq!(refused, [0, 2].into_iter().collect());
    }

    /// senpi#7989: an error or an abort that carries content answered, so the wake behind it opens its own
    /// turn instead of joining the failed one.
    #[test]
    fn an_error_or_abort_with_content_ends_its_turn() {
        let aborted = json!({"role": "assistant", "content": [{"type": "text", "text": "partial"}], "stopReason": "aborted", "timestamp": 1});
        let error = json!({"role": "assistant", "content": [{"type": "text", "text": "partial"}], "stopReason": "error", "errorMessage": "529 overloaded", "timestamp": 1});
        for failure in [aborted, error] {
            let messages = [
                user("flagged task"),
                failure,
                custom_wake("after the failure"),
                refusal(),
            ];
            let refused = refused_turn_indexes(&messages);
            assert_eq!(refused, [2, 3].into_iter().collect());
        }
    }

    /// senpi#9570: a session written before its route marked the refusal holds only the provider's stop reason.
    #[test]
    fn a_recorded_policy_stop_reason_marks_its_turn() {
        let turn = |raw: &str| {
            [
                user("flagged task"),
                json!({"role": "assistant", "content": [], "stopReason": "error", "rawStopReason": raw, "timestamp": 1}),
            ]
        };
        assert_eq!(
            refused_turn_indexes(&turn("content_filter")),
            [0, 1].into_iter().collect()
        );
        assert!(refused_turn_indexes(&turn("network_error")).is_empty());
    }

    /// The same wording on a locally-marked failure is local code reporting, not a classifier's
    /// verdict, so its turn stays.
    #[test]
    fn a_locally_marked_failure_with_the_wording_marks_nothing() {
        let messages = [
            user("task"),
            json!({"role": "assistant", "content": [], "stopReason": "error", "errorMessage": "Cyber safeguards flagged this message.", "failureSource": "local", "timestamp": 1}),
        ];
        assert!(refused_turn_indexes(&messages).is_empty());
    }

    /// senpi#1631: a string whose blob another process removed is read again from the session file, and only
    /// what the file does not hold stays missing.
    #[test]
    fn restore_resident_strings_from_file_reads_the_session_file() {
        use crate::session_resident_store::{
            RESIDENT_STRING_PREFIX, ResidentStringStore, ResidentStringStoreOptions,
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let text = "f".repeat(40 * 1024);
        let seed = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let mut value = serde_json::json!({"content": [{"type": "text", "text": text}]});
        seed.externalize_in_place_with_min(&mut value, 1024);
        let token = value["content"][0]["text"]
            .as_str()
            .expect("token")
            .to_owned();
        let id = token
            .strip_prefix(RESIDENT_STRING_PREFIX)
            .expect("id")
            .to_owned();
        let session_file = tmp.path().join("session.jsonl");
        let contents = [
            json!({"type": "session", "id": "s", "timestamp": "1970-01-01T00:00:00.000Z", "cwd": "/tmp", "version": 3}),
            json!({"type": "message", "id": "m1", "message": {"role": "user", "content": text}}),
        ];
        let lines: Vec<String> = contents
            .iter()
            .map(|entry| serde_json::to_string(entry).expect("json"))
            .collect();
        std::fs::write(&session_file, lines.join("\n")).expect("session file");
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let wanted = HashSet::from([id.clone(), "never-seen".to_owned()]);
        let left = restore_resident_strings_from_file(
            Some(session_file.to_str().expect("path")),
            &store,
            &wanted,
        )
        .expect("readable session file");
        assert_eq!(
            left,
            HashSet::from(["never-seen".to_owned()]),
            "the string the file held was restored; the unknown one stays missing"
        );
        let mut hydrated = json!({"text": token});
        assert!(store.hydrate_from_memory(&mut hydrated).is_empty());
        assert_eq!(hydrated["text"].as_str(), Some(text.as_str()));
        assert_eq!(
            restore_resident_strings_from_file(None, &store, &wanted)
                .expect("nothing to read without a file"),
            wanted,
            "no session file restores nothing"
        );
        assert!(
            restore_resident_strings_from_file(
                Some(tmp.path().to_str().expect("path")),
                &store,
                &wanted,
            )
            .is_err(),
            "a file that cannot be read does not answer that it lacks the string"
        );
    }
}
