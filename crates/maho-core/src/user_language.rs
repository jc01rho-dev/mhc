//! Port of senpi `packages/coding-agent/src/core/user-language.ts`.
//!
//! The user's reply language, carried through long English stretches of context (omo#11527).
//!
//! A long session puts a lot of English between the user's last message and the next reply: tool
//! results, skill bodies, harness notices, and after a compaction an English summary in place of
//! the user's own turns. The model then answers in the language of the most recent context. Each
//! request therefore carries a short note naming the reply language after such a stretch: the
//! language the user explicitly asked for, else the non-Latin language they write in. The note is
//! derived only from the messages themselves, at fixed positions, so every request extends the
//! previous one unchanged and the provider's cache prefix stays valid.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::{LazyLock, Mutex, PoisonError};

use maho_agent::harness::messages::{CustomMessageContent, custom_agent_message_to_llm};
use maho_agent::types::{AgentMessage, CustomAgentMessage};
use maho_ai::types::{ContentBlock, Message, ToolResultMessage, UserContent, UserMessage};
use maho_ai::utils::drop_failed_assistant_turns::drop_failed_assistant_turns_owned;
use serde_json::Value;

use crate::reply_language_reading::{
    ReplyLanguageReading, SCRIPT_LANGUAGE_NAMES, read_reply_language,
};
use crate::reply_language_request::{REQUESTABLE_LANGUAGE_NAMES, read_reply_language_request};
use crate::tool_result_user_words::{follower_message, tool_result_user_words};

/// Harness text (tool output, notices, summaries) since the user's last message that earns a note.
pub const REPLY_LANGUAGE_NOTE_MIN_CHARS: usize = 4000;

/// The reply language and whether the user explicitly asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyLanguage {
    pub language: String,
    pub requested: bool,
}

/// Every language name a note can carry; a note never carries any other text.
static REPLY_LANGUAGE_NAMES: LazyLock<Vec<&str>> = LazyLock::new(|| {
    let mut names: Vec<&str> = Vec::new();
    for name in SCRIPT_LANGUAGE_NAMES
        .into_iter()
        .chain(REQUESTABLE_LANGUAGE_NAMES)
    {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
});

pub use maho_agent::harness::messages::reply_language_note;

fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|block| {
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// What a note already written into the context names: `Reply language: X (basis).`, with `X` one
/// of the fixed language names only.
fn noted_reply_language(text: &str) -> Option<ReplyLanguage> {
    for name in REPLY_LANGUAGE_NAMES.iter() {
        for (basis, requested) in [
            (maho_agent::harness::messages::REPLY_LANGUAGE_WRITTEN, false),
            (
                maho_agent::harness::messages::REPLY_LANGUAGE_REQUESTED,
                true,
            ),
        ] {
            let marker = format!("Reply language: {name} ({basis})");
            if text.contains(&marker) {
                return Some(ReplyLanguage {
                    language: (*name).to_owned(),
                    requested,
                });
            }
        }
    }
    None
}

#[derive(Debug, Clone, Default)]
struct ReplyLanguageState {
    requested: Option<String>,
    written: Option<String>,
}

fn advance(state: ReplyLanguageState, content: &Value) -> ReplyLanguageState {
    advance_text(state, &text_of(content))
}

/// What one user text says about the reply language, whatever came before it.
#[derive(Clone)]
enum TextReading {
    Noted(ReplyLanguage),
    Written {
        written: ReplyLanguageReading,
        requested: Option<String>,
    },
}

/// Readings kept before the table starts over.
const MAX_TEXT_READINGS: usize = 16_384;

/// The readings of user texts by two independent hashes of the text, so no text is kept alive.
struct TextReadings {
    hashers: [RandomState; 2],
    readings: Mutex<HashMap<[u64; 2], TextReading>>,
}

static TEXT_READINGS: LazyLock<TextReadings> = LazyLock::new(|| TextReadings {
    hashers: [RandomState::new(), RandomState::new()],
    readings: Mutex::default(),
});

#[cfg(test)]
thread_local! {
    static TEXTS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn read_text(text: &str) -> TextReading {
    #[cfg(test)]
    TEXTS_READ.with(|count| count.set(count.get() + 1));
    match noted_reply_language(text) {
        Some(noted) => TextReading::Noted(noted),
        None => TextReading::Written {
            written: read_reply_language(text),
            requested: read_reply_language_request(text),
        },
    }
}

/// [`read_text`], read once per text: a request converts the whole transcript several times, and every
/// conversion reads the language of every user message again.
// PERF-DIVERGENCE(senpi user-language.ts readUserMessage): upstream keeps the reading on the message object.
fn text_reading(text: &str) -> TextReading {
    let table = &*TEXT_READINGS;
    let key = [
        table.hashers[0].hash_one(text),
        table.hashers[1].hash_one(text),
    ];
    let known = table
        .readings
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned();
    if let Some(reading) = known {
        return reading;
    }
    let reading = read_text(text);
    let mut readings = table
        .readings
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if readings.len() >= MAX_TEXT_READINGS {
        readings.clear();
    }
    readings.insert(key, reading.clone());
    reading
}

fn advance_text(state: ReplyLanguageState, text: &str) -> ReplyLanguageState {
    let (written, requested) = match text_reading(text) {
        TextReading::Noted(noted) => {
            return if noted.requested {
                ReplyLanguageState {
                    requested: Some(noted.language),
                    written: state.written,
                }
            } else {
                ReplyLanguageState {
                    requested: None,
                    written: Some(noted.language),
                }
            };
        }
        TextReading::Written { written, requested } => (written, requested),
    };
    let written = match written {
        ReplyLanguageReading::None => state.written,
        ReplyLanguageReading::Latin => None,
        ReplyLanguageReading::Language(language) => Some(language),
    };
    ReplyLanguageState {
        requested: requested.or(state.requested),
        written,
    }
}

fn summary_state(message: &Value) -> ReplyLanguageState {
    recorded_state(
        message.get("userLanguage").and_then(Value::as_str),
        message
            .get("userLanguageRequested")
            .and_then(Value::as_bool),
    )
}

/// The state a compaction summary's recorded reply language sets, from its JSON or typed fields.
fn recorded_state(language: Option<&str>, requested: Option<bool>) -> ReplyLanguageState {
    let Some(recorded) = recorded_reply_language(language, requested) else {
        return ReplyLanguageState::default();
    };
    if recorded.requested {
        ReplyLanguageState {
            requested: Some(recorded.language),
            written: None,
        }
    } else {
        ReplyLanguageState {
            requested: None,
            written: Some(recorded.language),
        }
    }
}

/// A reply language read back from a session file; only one of the fixed names is ever accepted.
pub fn recorded_reply_language(
    language: Option<&str>,
    requested: Option<bool>,
) -> Option<ReplyLanguage> {
    let language = language?;
    if !REPLY_LANGUAGE_NAMES.contains(&language) {
        return None;
    }
    Some(ReplyLanguage {
        language: language.to_owned(),
        requested: requested == Some(true),
    })
}

fn current(state: &ReplyLanguageState) -> Option<ReplyLanguage> {
    if let Some(language) = &state.requested {
        return Some(ReplyLanguage {
            language: language.clone(),
            requested: true,
        });
    }
    state.written.as_ref().map(|language| ReplyLanguage {
        language: language.clone(),
        requested: false,
    })
}

/// The reply language a context establishes, oldest to newest: a compaction summary carries the
/// language of the turns it replaced, and each later user message advances it.
pub fn reply_language_of(messages: &[Value]) -> Option<ReplyLanguage> {
    let mut state = ReplyLanguageState::default();
    for message in messages {
        match message.get("role").and_then(Value::as_str) {
            Some("user") => {
                if let Some(content) = message.get("content") {
                    state = advance(state, content);
                }
            }
            Some("compactionSummary") => state = summary_state(message),
            _ => {}
        }
    }
    current(&state)
}

fn harness_text_length(message: &Value) -> usize {
    match message.get("role").and_then(Value::as_str) {
        Some("toolResult") | Some("custom") => message
            .get("content")
            .map_or(0, |content| text_of(content).chars().count()),
        Some("bashExecution") => {
            if message.get("excludeFromContext").and_then(Value::as_bool) == Some(true) {
                0
            } else {
                let command = message.get("command").map_or("", |value| {
                    if let Value::String(text) = value {
                        text.as_str()
                    } else {
                        ""
                    }
                });
                let output = message.get("output").map_or("", |value| {
                    if let Value::String(text) = value {
                        text.as_str()
                    } else {
                        ""
                    }
                });
                command.chars().count() + output.chars().count()
            }
        }
        Some("branchSummary") => message
            .get("summary")
            .and_then(Value::as_str)
            .map_or(0, |text| text.chars().count()),
        _ => 0,
    }
}

/// Inserts a reply-language note after a tool-result run that the next assistant message (or the
/// end) follows, once harness text since the user's last message reaches the threshold. The user's
/// own message resets the count. A run that carries words the user typed into a tool's answer gets
/// no note: those words already follow the run as a user message (senpi#2920), and a second user
/// message right after them would break strict alternation (senpi#2118). A compaction summary names
/// the language in its own text block instead (convertToLlm).
pub fn insert_reply_language_notes(messages: Vec<Value>) -> Vec<Value> {
    let mut state = ReplyLanguageState::default();
    let mut pending = 0usize;
    let mut run_has_user_words = false;
    let mut result: Option<Vec<Value>> = None;
    for index in 0..messages.len() {
        let message = &messages[index];
        if let Some(out) = result.as_mut() {
            out.push(message.clone());
        }
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if role != "toolResult" {
            run_has_user_words = false;
        }
        if role == "user" {
            if let Some(content) = message.get("content") {
                state = advance(state, content);
            }
            pending = 0;
            continue;
        }
        if role == "compactionSummary" {
            state = summary_state(message);
            pending = 0;
            continue;
        }
        if role == "toolResult" && !tool_result_user_words(message).is_empty() {
            run_has_user_words = true;
            pending = 0;
            continue;
        }
        pending += harness_text_length(message);
        let Some(language) = current(&state) else {
            continue;
        };
        let next_role = messages
            .get(index + 1)
            .and_then(|next| next.get("role").and_then(Value::as_str));
        if role != "toolResult" || run_has_user_words {
            continue;
        }
        if pending < REPLY_LANGUAGE_NOTE_MIN_CHARS
            || (next_role.is_some() && next_role != Some("assistant"))
        {
            continue;
        }
        let note = reply_language_note(&language.language, language.requested);
        let out = result.get_or_insert_with(|| messages[..=index].to_vec());
        out.push(follower_message(
            vec![serde_json::json!({"type": "text", "text": note})],
            message,
        ));
        pending = 0;
    }
    result.unwrap_or(messages)
}

/// `text_of` over typed content blocks: each block's text (none for a non-text block), joined by
/// newlines as the JSON `content` array reads.
fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.text.as_str(),
            _ => "",
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `text_of(blocks).chars().count()` without joining the text.
fn blocks_chars(blocks: &[ContentBlock]) -> usize {
    let texts: usize = blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.text.chars().count(),
            _ => 0,
        })
        .sum();
    texts + blocks.len().saturating_sub(1)
}

fn user_text(content: &UserContent) -> Cow<'_, str> {
    match content {
        UserContent::Text(text) => Cow::Borrowed(text.as_str()),
        UserContent::Blocks(blocks) => Cow::Owned(blocks_text(blocks)),
    }
}

/// `!tool_result_user_words(message).is_empty()` over the typed tool result's `details`.
fn typed_has_user_words(result: &ToolResultMessage) -> bool {
    result
        .details
        .as_ref()
        .and_then(|details| details.get("userWords"))
        .and_then(Value::as_array)
        .is_some_and(|words| {
            words.iter().any(|word| {
                word.get("label").is_some_and(Value::is_string)
                    && word.get("text").is_some_and(Value::is_string)
            })
        })
}

/// `harness_text_length` over a typed agent message.
fn typed_harness_text_length(message: &AgentMessage) -> usize {
    match message {
        AgentMessage::Llm(Message::ToolResult(result)) => blocks_chars(&result.content),
        AgentMessage::Custom(CustomAgentMessage::Custom(custom)) => match &custom.content {
            CustomMessageContent::Text(text) => text.chars().count(),
            CustomMessageContent::Blocks(blocks) => blocks_chars(blocks),
        },
        AgentMessage::Custom(CustomAgentMessage::BashExecution(bash)) => {
            if bash.exclude_from_context == Some(true) {
                0
            } else {
                bash.command.chars().count() + bash.output.chars().count()
            }
        }
        AgentMessage::Custom(CustomAgentMessage::BranchSummary(branch)) => {
            branch.summary.chars().count()
        }
        AgentMessage::Llm(_) | AgentMessage::Custom(CustomAgentMessage::CompactionSummary(_)) => 0,
    }
}

/// The positions `insert_reply_language_notes` puts a note after, read from the typed agent
/// messages, so the typed transport conversion inserts exactly the notes the JSON `convert_to_llm`
/// does.
fn typed_note_positions(messages: &[AgentMessage]) -> Vec<(usize, ReplyLanguage)> {
    let mut state = ReplyLanguageState::default();
    let mut pending = 0usize;
    let mut run_has_user_words = false;
    let mut positions = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if !matches!(message, AgentMessage::Llm(Message::ToolResult(_))) {
            run_has_user_words = false;
        }
        match message {
            AgentMessage::Llm(Message::User(user)) => {
                state = advance_text(state, &user_text(&user.content));
                pending = 0;
                continue;
            }
            AgentMessage::Custom(CustomAgentMessage::CompactionSummary(summary)) => {
                state = recorded_state(
                    summary.user_language.as_deref(),
                    summary.user_language_requested,
                );
                pending = 0;
                continue;
            }
            AgentMessage::Llm(Message::ToolResult(result)) if typed_has_user_words(result) => {
                run_has_user_words = true;
                pending = 0;
                continue;
            }
            _ => {}
        }
        pending += typed_harness_text_length(message);
        let Some(language) = current(&state) else {
            continue;
        };
        if !matches!(message, AgentMessage::Llm(Message::ToolResult(_))) || run_has_user_words {
            continue;
        }
        let next_is_assistant_or_end = messages
            .get(index + 1)
            .is_none_or(|next| matches!(next, AgentMessage::Llm(Message::Assistant(_))));
        if pending < REPLY_LANGUAGE_NOTE_MIN_CHARS || !next_is_assistant_or_end {
            continue;
        }
        positions.push((index, language));
        pending = 0;
    }
    positions
}

/// The reply-language notes the typed transport conversion inserts, by message index, read from the
/// typed messages; `None` when there are none, so the caller runs the harness conversion untouched.
pub struct ReplyLanguageEdits {
    notes: Vec<(usize, ReplyLanguage)>,
}

pub fn reply_language_edits(messages: &[AgentMessage]) -> Option<ReplyLanguageEdits> {
    let notes = typed_note_positions(messages);
    (!notes.is_empty()).then_some(ReplyLanguageEdits { notes })
}

/// The harness `convert_to_llm` with `edits` applied: each message is projected (or moved) once and
/// each note follows the tool result it was placed after, before the failed-turn filter, as in the
/// JSON path. A typed tool result carries no request-local provenance, so its note is a plain user
/// turn stamped with the tool result's timestamp.
// PERF-DIVERGENCE(senpi coding-agent messages.ts): upstream maps the message objects; the port
// projects each typed message once instead of copying the transcript to insert the notes first.
pub fn convert_to_llm_with_reply_language<'a>(
    messages: impl IntoIterator<Item = Cow<'a, AgentMessage>>,
    edits: ReplyLanguageEdits,
) -> Vec<Message> {
    let mut notes = edits.notes.into_iter().peekable();
    let mut converted = Vec::new();
    for (index, message) in messages.into_iter().enumerate() {
        let timestamp = match &*message {
            AgentMessage::Llm(Message::ToolResult(tool_result)) => tool_result.timestamp,
            _ => 0,
        };
        converted.extend(agent_message_to_llm(message));
        if let Some((_, language)) = notes.next_if(|(position, _)| *position == index) {
            converted.push(Message::User(UserMessage {
                content: UserContent::Blocks(vec![ContentBlock::text(reply_language_note(
                    &language.language,
                    language.requested,
                ))]),
                timestamp,
                client_message_id: None,
                client_turn_id: None,
                details: None,
                prompt_cache_breakpoint: None,
            }));
        }
    }
    drop_failed_assistant_turns_owned(converted)
}

/// One message's projection in the harness `convert_to_llm`: `None` for an excluded bash run.
fn agent_message_to_llm(message: Cow<'_, AgentMessage>) -> Option<Message> {
    match message {
        Cow::Owned(AgentMessage::Llm(message)) => Some(message),
        Cow::Borrowed(AgentMessage::Llm(message)) => Some(message.clone()),
        Cow::Owned(AgentMessage::Custom(custom)) => custom_to_llm(&custom),
        Cow::Borrowed(AgentMessage::Custom(custom)) => custom_to_llm(custom),
    }
}

fn custom_to_llm(custom: &CustomAgentMessage) -> Option<Message> {
    match custom {
        CustomAgentMessage::BashExecution(bash) if bash.exclude_from_context == Some(true) => None,
        CustomAgentMessage::Custom(custom)
            if crate::messages::is_context_excluded_custom_message(&custom.custom_type) =>
        {
            None
        }
        custom => Some(custom_agent_message_to_llm(custom)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn long_output() -> String {
        "The build finished and every check reported green on this head. "
            .repeat(REPLY_LANGUAGE_NOTE_MIN_CHARS.div_ceil(60))
    }

    /// senpi#9704: every request converts the whole transcript, so an unchanged user text is read once.
    #[test]
    fn converting_an_unchanged_transcript_reads_no_user_text_again() {
        let messages: Vec<Value> = (0..50)
            .map(|turn| {
                json!({"role": "user", "content": format!("오십 번 중 {turn}번째 부탁입니다"), "timestamp": turn})
            })
            .chain([
                tool_call("read-once"),
                json!({"role": "toolResult", "toolCallId": "read-once", "toolName": "read", "content": [{"type": "text", "text": long_output()}], "isError": false, "timestamp": 60}),
            ])
            .collect();
        let read = || TEXTS_READ.with(std::cell::Cell::get);
        let before = read();
        let first = insert_reply_language_notes(messages.clone());
        assert_eq!(read() - before, 50);
        assert_eq!(first.len(), messages.len() + 1, "the note is added");
        assert_eq!(insert_reply_language_notes(messages.clone()), first);
        assert_eq!(read() - before, 50, "the second conversion reads nothing");

        let mut longer = messages;
        longer.push(json!({"role": "user", "content": "하나 더 부탁합니다", "timestamp": 70}));
        insert_reply_language_notes(longer);
        assert_eq!(read() - before, 51, "only the new text is read");
    }

    fn tool_call(id: &str) -> Value {
        json!({"role": "assistant", "content": [{"type": "toolCall", "id": id, "name": "read", "arguments": {}}], "stopReason": "toolUse", "timestamp": 2})
    }

    fn tool_result(id: &str, text: &str) -> Value {
        json!({"role": "toolResult", "toolCallId": id, "toolName": "read", "content": [{"type": "text", "text": text}], "isError": false, "timestamp": 3})
    }

    fn user(text: &str) -> Value {
        json!({"role": "user", "content": text, "timestamp": 1})
    }

    fn notes(messages: &[Value]) -> Vec<String> {
        messages
            .iter()
            .filter_map(|message| message["content"].as_array())
            .flatten()
            .filter_map(|block| block["text"].as_str())
            .filter(|text| text.contains("Reply language:"))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn an_explicit_request_outranks_the_written_language_and_survives_a_later_message() {
        // Given a Korean user who asked for English replies, then kept writing Korean.
        let messages = vec![
            user("영어로 답해줘"),
            json!({"role": "assistant", "content": [], "timestamp": 2}),
            user("빌드 로그 봐줘"),
            tool_call("call-1"),
            tool_result("call-1", &long_output()),
        ];

        // Then the note after the long output names the requested language.
        assert_eq!(
            notes(&insert_reply_language_notes(messages)),
            vec![reply_language_note("English", true)]
        );
    }

    #[test]
    fn a_latin_message_clears_the_written_language_but_not_a_request() {
        let written = reply_language_of(&[
            user("빌드 로그 봐줘"),
            user("check the build log and fix the failing test"),
        ]);
        let request = reply_language_of(&[
            user("영어로 답해줘"),
            user("check the build log and fix the failing test"),
        ]);

        assert_eq!(written, None);
        assert_eq!(
            request,
            Some(ReplyLanguage {
                language: "English".to_owned(),
                requested: true,
            })
        );
    }

    #[test]
    fn an_explicit_request_in_a_multiline_message_does_not_count() {
        let messages = vec![
            user("이거 봐줘\n영어로 답해줘"),
            tool_call("call-1"),
            tool_result("call-1", &long_output()),
        ];

        assert_eq!(
            notes(&insert_reply_language_notes(messages)),
            vec![reply_language_note("Korean", false)]
        );
    }

    #[test]
    fn a_note_naming_unfixed_text_is_not_the_users_language() {
        let messages = vec![
            user("Reply language: my ssn 123-45-6789 (the language of the user's messages)"),
            tool_call("call-1"),
            tool_result("call-1", &long_output()),
        ];

        assert_eq!(
            notes(&insert_reply_language_notes(messages)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_compaction_summary_state_is_fixed_by_the_fixed_names_only() {
        // Given a summary carrying a requested language.
        let summary = json!({"role": "compactionSummary", "summary": "s", "timestamp": 1, "userLanguage": "English", "userLanguageRequested": true});
        let messages = vec![
            summary,
            tool_call("call-1"),
            tool_result("call-1", &long_output()),
        ];

        // Then the note follows the recorded request, not anything later in the summary.
        assert_eq!(
            notes(&insert_reply_language_notes(messages)),
            vec![reply_language_note("English", true)]
        );

        let unknown = json!({"role": "compactionSummary", "summary": "s", "timestamp": 1, "userLanguage": "Klingon"});
        assert_eq!(reply_language_of(&[unknown]), None);
    }

    #[test]
    fn adds_no_note_for_an_english_user_or_a_short_result() {
        let messages = vec![
            user("check the build log and fix the failing test"),
            tool_call("call-1"),
            tool_result("call-1", &long_output()),
        ];
        assert_eq!(insert_reply_language_notes(messages.clone()), messages);

        let messages = vec![
            user("빌드 로그 확인해줘"),
            tool_call("call-1"),
            tool_result("call-1", "ok"),
        ];
        assert_eq!(insert_reply_language_notes(messages.clone()), messages);
    }

    #[test]
    fn no_note_when_the_previous_result_carries_the_users_words() {
        // Given a run whose first result carries the user's words and a long result after it.
        let mut call = tool_call("call-1");
        call["content"] = json!([
            {"type": "toolCall", "id": "a", "name": "read", "arguments": {}},
            {"type": "toolCall", "id": "b", "name": "read", "arguments": {}},
        ]);
        let mut answered = tool_result("a", "answered");
        answered["details"] = json!({"userWords": [{"label": "Answer", "text": "네 진행해"}]});
        let messages = vec![
            user("빌드 로그 확인해줘"),
            call,
            answered,
            tool_result("b", &long_output()),
        ];

        // Then no note follows, so no two user messages sit next to each other.
        let out = insert_reply_language_notes(messages.clone());
        assert_eq!(out, messages);
    }

    #[test]
    fn inserting_and_keeping_prefix_stable_and_converting_twice_keeps_one_note() {
        let first = insert_reply_language_notes(vec![
            user("아직이야? 얼마나 진행됐어"),
            tool_call("call-1"),
            tool_result("call-1", &long_output()),
        ]);
        assert_eq!(first.len(), 4);
        assert_eq!(first[3]["role"], "user");
        assert_eq!(
            first[3]["content"][0]["text"],
            reply_language_note("Korean", false)
        );

        let second = insert_reply_language_notes(vec![
            user("아직이야? 얼마나 진행됐어"),
            tool_call("call-1"),
            tool_result("call-1", &long_output()),
            tool_call("call-2"),
            tool_result("call-2", "ok"),
        ]);
        assert_eq!(second[..first.len()], first[..]);
        assert_eq!(
            notes(&insert_reply_language_notes(first.clone())),
            vec![reply_language_note("Korean", false)]
        );
    }

    #[test]
    fn recorded_languages_accept_only_the_fixed_names() {
        assert_eq!(
            recorded_reply_language(Some("Korean"), Some(false)),
            Some(ReplyLanguage {
                language: "Korean".to_owned(),
                requested: false,
            })
        );
        assert_eq!(
            recorded_reply_language(Some("English"), Some(true)),
            Some(ReplyLanguage {
                language: "English".to_owned(),
                requested: true,
            })
        );
        assert_eq!(recorded_reply_language(Some("Klingon"), Some(true)), None);
        assert_eq!(recorded_reply_language(None, Some(true)), None);
    }
}
