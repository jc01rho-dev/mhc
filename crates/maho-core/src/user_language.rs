//! Port of senpi `packages/coding-agent/src/core/user-language.ts`.
//!
//! The user's reply language, carried through long English stretches of context (omo#11527).
//! A long session puts a lot of English between the user's last message and the next reply:
//! tool results, skill bodies, harness notices, and after a compaction an English summary in
//! place of the user's own turns. Each request therefore carries a short note naming the
//! language of the user's own messages after such a stretch. The note is derived only from
//! the messages themselves, at fixed positions, so every request extends the previous one
//! unchanged and the provider's cache prefix stays valid.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::reply_language_request::read_reply_language_request;
use crate::tool_result_user_words::{follower_message, tool_result_user_words};

/// Harness text (tool output, notices, summaries) since the user's last message that earns a note.
pub const REPLY_LANGUAGE_NOTE_MIN_CHARS: usize = 4000;

pub use maho_agent::harness::messages::reply_language_note;

fn noted_language(text: &str) -> Option<String> {
    noted_language_reply(text).map(|reply| reply.language)
}

/// senpi `NOTED_LANGUAGE`: `Reply language: {Name} ({the language of the user's messages|the user
/// asked for it})`, where `{Name}` is one of the fixed language names.
fn noted_language_reply(text: &str) -> Option<ReplyLanguage> {
    let start = text.find("Reply language: ")?;
    let rest = &text[start + "Reply language: ".len()..];
    let (language, suffix) = REPLY_LANGUAGE_NAMES.iter().copied().find_map(|name| {
        let tail = rest.strip_prefix(name)?;
        if let Some(tail) = tail.strip_prefix(" (the user asked for it)") {
            let _ = tail;
            Some((name, true))
        } else if tail.starts_with(" (the language of the user's messages)") {
            Some((name, false))
        } else {
            None
        }
    })?;
    Some(ReplyLanguage {
        language: language.to_owned(),
        requested: suffix,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ScriptName {
    Hangul,
    Kana,
    Han,
    Thai,
    Greek,
    Hebrew,
    Cyrillic,
    Arabic,
    Devanagari,
}

fn script_of(ch: char) -> Option<ScriptName> {
    let cp = ch as u32;
    if (0x1100..=0x11FF).contains(&cp)
        || (0x302E..=0x302F).contains(&cp)
        || (0x3130..=0x318F).contains(&cp)
        || (0xA960..=0xA97F).contains(&cp)
        || (0xAC00..=0xD7A3).contains(&cp)
        || (0xD7B0..=0xD7FF).contains(&cp)
        || (0xFFA0..=0xFFDC).contains(&cp)
    {
        return Some(ScriptName::Hangul);
    }
    if (0x3040..=0x309F).contains(&cp)
        || (0x30A0..=0x30FF).contains(&cp)
        || (0x31F0..=0x31FF).contains(&cp)
        || (0xFF66..=0xFF9D).contains(&cp)
    {
        return Some(ScriptName::Kana);
    }
    if (0x3400..=0x4DBF).contains(&cp)
        || (0x4E00..=0x9FFF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0x20000..=0x2A6DF).contains(&cp)
        || (0x2A700..=0x2B73F).contains(&cp)
        || (0x2B740..=0x2B81F).contains(&cp)
        || (0x2B820..=0x2CEAF).contains(&cp)
        || (0x2CEB0..=0x2EBEF).contains(&cp)
        || (0x30000..=0x3134F).contains(&cp)
    {
        return Some(ScriptName::Han);
    }
    if (0x0E00..=0x0E7F).contains(&cp) {
        return Some(ScriptName::Thai);
    }
    if (0x0370..=0x03FF).contains(&cp) || (0x1F00..=0x1FFF).contains(&cp) {
        return Some(ScriptName::Greek);
    }
    if (0x0590..=0x05FF).contains(&cp) || (0xFB1D..=0xFB4F).contains(&cp) {
        return Some(ScriptName::Hebrew);
    }
    if (0x0400..=0x04FF).contains(&cp)
        || (0x0500..=0x052F).contains(&cp)
        || (0x2DE0..=0x2DFF).contains(&cp)
        || (0xA640..=0xA69F).contains(&cp)
        || (0x1C80..=0x1C8F).contains(&cp)
    {
        return Some(ScriptName::Cyrillic);
    }
    if (0x0600..=0x06FF).contains(&cp)
        || (0x0750..=0x077F).contains(&cp)
        || (0x08A0..=0x08FF).contains(&cp)
        || (0xFB50..=0xFDFF).contains(&cp)
        || (0xFE70..=0xFEFF).contains(&cp)
    {
        return Some(ScriptName::Arabic);
    }
    if (0x0900..=0x097F).contains(&cp) || (0xA8E0..=0xA8FF).contains(&cp) {
        return Some(ScriptName::Devanagari);
    }
    None
}

fn is_latin(ch: char) -> bool {
    if !ch.is_ascii_alphabetic() && !(0x00C0..=0x024F).contains(&(ch as u32)) {
        return false;
    }
    ch.is_alphabetic()
}

fn is_spaced(script: ScriptName) -> bool {
    matches!(
        script,
        ScriptName::Hangul
            | ScriptName::Greek
            | ScriptName::Hebrew
            | ScriptName::Cyrillic
            | ScriptName::Arabic
            | ScriptName::Devanagari
    )
}

const SCRIPT_SHARE: f64 = 0.3;
const UNSPACED_CHARS_PER_WORD: f64 = 2.0;

/// What one user message says about the reply language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyLanguageReading {
    None,
    Latin,
    Language(String),
}

/// The reply language and whether the user explicitly asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyLanguage {
    pub language: String,
    pub requested: bool,
}

/// senpi `recordedReplyLanguage`: a reply language read back from a session file; only one of the
/// fixed names is ever accepted.
pub fn recorded_reply_language(language: &str, requested: bool) -> Option<ReplyLanguage> {
    REPLY_LANGUAGE_NAMES
        .contains(&language)
        .then(|| ReplyLanguage {
            language: language.to_owned(),
            requested,
        })
}

/// The `userLanguage` / `userLanguageRequested` pair a compaction entry records.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompactionReplyLanguageFields {
    pub user_language: Option<String>,
    pub user_language_requested: Option<bool>,
}

/// senpi `compactionReplyLanguageFields`: the reply language a compaction entry records, read
/// from the whole context the compaction replaces, previous summary included, before the
/// resident mirror is trimmed to the new window (omo#11527). After that trim the turns that set
/// the language are gone, so a chained compaction could not read it.
pub fn compaction_reply_language_fields(messages: &[Value]) -> CompactionReplyLanguageFields {
    match reply_language_of(messages) {
        Some(reply_language) => CompactionReplyLanguageFields {
            user_language: Some(reply_language.language),
            user_language_requested: Some(reply_language.requested),
        },
        None => CompactionReplyLanguageFields::default(),
    }
}

const REPLY_LANGUAGE_NAMES: &[&str] = &[
    "Korean",
    "Japanese",
    "Chinese",
    "Thai",
    "Greek",
    "Hebrew",
    "Cyrillic script",
    "Arabic script",
    "Devanagari script",
    "English",
    "French",
    "German",
    "Spanish",
    "Russian",
    "Portuguese",
    "Italian",
    "Vietnamese",
];

/// senpi `advance`: a noted message replaces one side of the state; a plain message advances
/// both sides from its own request and reading.
fn advance_reply_language(
    requested: &mut Option<String>,
    written: &mut Option<String>,
    noted: Option<ReplyLanguage>,
    request: Option<String>,
    reading: ReplyLanguageReading,
) {
    if let Some(noted) = noted {
        if noted.requested {
            *requested = Some(noted.language);
        } else {
            *written = Some(noted.language);
            *requested = None;
        }
        return;
    }
    match reading {
        ReplyLanguageReading::None => {}
        ReplyLanguageReading::Language(language) => *written = Some(language),
        ReplyLanguageReading::Latin => *written = None,
    }
    if request.is_some() {
        *requested = request;
    }
}

/// senpi `replyLanguageOf`: the reply language a context establishes, oldest to newest. A
/// compaction summary carries the language of the turns it replaced; each later user message
/// advances it.
pub fn reply_language_of(messages: &[Value]) -> Option<ReplyLanguage> {
    let mut requested: Option<String> = None;
    let mut written: Option<String> = None;
    for message in messages {
        match message.get("role").and_then(Value::as_str) {
            Some("user") => {
                let Some(content) = message.get("content") else {
                    continue;
                };
                let text = text_of(content);
                let noted = noted_language_reply(&text);
                let request = if noted.is_none() {
                    read_reply_language_request(&text)
                } else {
                    None
                };
                let reading = if noted.is_some() {
                    ReplyLanguageReading::None
                } else {
                    read_reply_language(&text)
                };
                advance_reply_language(&mut requested, &mut written, noted, request, reading);
            }
            Some("compactionSummary") => {
                if let Some(language) = message.get("userLanguage").and_then(Value::as_str) {
                    let language = language.to_owned();
                    if message
                        .get("userLanguageRequested")
                        .and_then(Value::as_bool)
                        == Some(true)
                    {
                        requested = Some(language);
                    } else {
                        written = Some(language);
                        requested = None;
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(language) = requested {
        Some(ReplyLanguage {
            language,
            requested: true,
        })
    } else {
        written.map(|language| ReplyLanguage {
            language,
            requested: false,
        })
    }
}

/// senpi `SCRIPTS`: a word is read by the first script in this order it contains.
const SCRIPT_ORDER: [ScriptName; 9] = [
    ScriptName::Hangul,
    ScriptName::Kana,
    ScriptName::Han,
    ScriptName::Thai,
    ScriptName::Greek,
    ScriptName::Hebrew,
    ScriptName::Cyrillic,
    ScriptName::Arabic,
    ScriptName::Devanagari,
];

static FENCED_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)```.*?```").unwrap_or_else(|error| panic!("fenced code: {error}"))
});
static INLINE_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("`[^`\n]*`").unwrap_or_else(|error| panic!("inline code: {error}"))
});

/// Fenced or inline code, links and tagged blocks (`<environment_context>`, reminders) are not the
/// user's prose. Every step works on byte offsets of `str` matches, so multi-byte text around or
/// inside them is kept intact.
fn user_prose(text: &str) -> String {
    let text = FENCED_CODE.replace_all(text, " ");
    let text = INLINE_CODE.replace_all(&text, " ");
    strip_urls(&strip_tagged_blocks(&text))
}

/// senpi `[A-Za-z][\w-]*` (JS `\w` without the `u` flag is ASCII), shortened so the name ends on a
/// word character: the `\b` after it must sit on a word boundary.
fn tag_name_len(after_open: &str) -> usize {
    let bytes = after_open.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        return 0;
    }
    let mut len = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_' || **byte == b'-')
        .count();
    while len > 0 && bytes[len - 1] == b'-' {
        len -= 1;
    }
    len
}

/// senpi `/<([A-Za-z][\w-]*)\b[^>]*>[\s\S]*?<\/\1>/g`: a tag, its attributes, and everything up to
/// the nearest closing tag of the same name.
pub fn strip_tagged_blocks_public(text: &str) -> String {
    strip_tagged_blocks(text)
}

fn strip_tagged_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let after = &rest[open + 1..];
        let name_len = tag_name_len(after);
        let close = if name_len > 0 {
            after[name_len..].find('>')
        } else {
            None
        };
        let stripped = close.and_then(|close| {
            let body = name_len + close + 1;
            let closing = format!("</{}>", &after[..name_len]);
            after[body..]
                .find(&closing)
                .map(|end| body + end + closing.len())
        });
        match stripped {
            Some(consumed) => {
                out.push_str(&rest[..open]);
                out.push(' ');
                rest = &after[consumed..];
            }
            None => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// senpi `/\bhttps?:\/\/\S+/g`: every `http://` or `https://` that starts a word, up to the next
/// whitespace.
fn strip_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("http") {
        let at_url = rest[start..].starts_with("http://") || rest[start..].starts_with("https://");
        let at_word_start = rest[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        if !(at_url && at_word_start) {
            out.push_str(&rest[..start + 4]);
            rest = &rest[start + 4..];
            continue;
        }
        let url_len = rest[start..]
            .find(char::is_whitespace)
            .unwrap_or(rest.len() - start);
        out.push_str(&rest[..start]);
        out.push(' ');
        rest = &rest[start + url_len..];
    }
    out.push_str(rest);
    out
}

/// The weight one word adds, by the first script (in `SCRIPT_ORDER`) it contains.
fn word_weight(word: &str) -> Option<(ScriptName, f64)> {
    SCRIPT_ORDER.iter().find_map(|script| {
        let count = word
            .chars()
            .filter(|ch| script_of(*ch) == Some(*script))
            .count();
        (count > 0).then(|| {
            let weight = if is_spaced(*script) {
                1.0
            } else {
                count as f64 / UNSPACED_CHARS_PER_WORD
            };
            (*script, weight)
        })
    })
}

pub fn read_reply_language(text: &str) -> ReplyLanguageReading {
    let prose = user_prose(text);
    // In first-seen order, like the senpi `Map`, so a tie resolves the same way every time.
    let mut weights: Vec<(ScriptName, f64)> = Vec::new();
    let mut latin_words: f64 = 0.0;
    for word in prose.split_whitespace() {
        match word_weight(word) {
            Some((script, weight)) => match weights.iter().position(|(seen, _)| *seen == script) {
                Some(index) => weights[index].1 += weight,
                None => weights.push((script, weight)),
            },
            None if word.chars().any(is_latin) => latin_words += 1.0,
            None => {}
        }
    }
    // Japanese mixes kana with Han characters; Han without kana is Chinese.
    let han = weights
        .iter()
        .position(|(script, _)| *script == ScriptName::Han);
    let kana = weights
        .iter()
        .position(|(script, _)| *script == ScriptName::Kana);
    if let (Some(han), Some(kana)) = (han, kana) {
        weights[kana].1 += weights[han].1;
        weights.remove(han);
    }
    let total = latin_words + weights.iter().map(|(_, weight)| weight).sum::<f64>();
    if total == 0.0 {
        return ReplyLanguageReading::None;
    }
    let mut best: Option<(ScriptName, f64)> = None;
    for (script, weight) in &weights {
        if best.is_none_or(|(_, best_weight)| *weight > best_weight) {
            best = Some((*script, *weight));
        }
    }
    let Some((best_name, best_weight)) = best else {
        return ReplyLanguageReading::Latin;
    };
    if best_weight < total * SCRIPT_SHARE {
        return ReplyLanguageReading::Latin;
    }
    let language = match best_name {
        ScriptName::Han => "Chinese",
        ScriptName::Hangul => "Korean",
        ScriptName::Kana => "Japanese",
        ScriptName::Thai => "Thai",
        ScriptName::Greek => "Greek",
        ScriptName::Hebrew => "Hebrew",
        ScriptName::Cyrillic => "Cyrillic script",
        ScriptName::Arabic => "Arabic script",
        ScriptName::Devanagari => "Devanagari script",
    };
    ReplyLanguageReading::Language(language.to_owned())
}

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

fn read_user_message(content: &Value) -> ReplyLanguageReading {
    let text = text_of(content);
    match noted_language(&text) {
        Some(language) => ReplyLanguageReading::Language(language),
        None => read_reply_language(&text),
    }
}

/// Reads the user's own messages, newest first, until one has words.
pub fn latest_reply_language(messages: &[Value]) -> Option<String> {
    for message in messages.iter().rev() {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(content) = message.get("content") else {
            continue;
        };
        match read_user_message(content) {
            ReplyLanguageReading::None => continue,
            ReplyLanguageReading::Language(language) => return Some(language),
            ReplyLanguageReading::Latin => return None,
        }
    }
    None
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

/// Inserts a reply-language note after a tool-result run that the next assistant message (or
/// the end) follows, once harness text since the user's last message reaches the threshold and
/// the user writes a non-Latin language.
pub fn insert_reply_language_notes(messages: Vec<Value>) -> Vec<Value> {
    let mut language: Option<String> = None;
    let mut pending = 0usize;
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
        if role == "user" {
            if let Some(content) = message.get("content") {
                match read_user_message(content) {
                    ReplyLanguageReading::None => {}
                    ReplyLanguageReading::Latin => language = None,
                    ReplyLanguageReading::Language(next) => language = Some(next),
                }
            }
            pending = 0;
            continue;
        }
        if role == "compactionSummary" {
            language = message
                .get("userLanguage")
                .and_then(Value::as_str)
                .map(str::to_owned);
            pending = 0;
            continue;
        }
        if role == "toolResult" && !tool_result_user_words(message).is_empty() {
            pending = 0;
            continue;
        }
        let length = harness_text_length(message);
        if length == 0 {
            continue;
        }
        pending += length;
        let next_role = messages
            .get(index + 1)
            .and_then(|next| next.get("role").and_then(Value::as_str));
        if role != "toolResult" || language.is_none() || pending < REPLY_LANGUAGE_NOTE_MIN_CHARS {
            continue;
        }
        if next_role.is_some() && next_role != Some("assistant") {
            continue;
        }
        let note = reply_language_note(language.as_deref().unwrap_or_default());
        let out = result.get_or_insert_with(|| messages[..=index].to_vec());
        out.push(follower_message(
            vec![serde_json::json!({"type": "text", "text": note})],
            message,
        ));
        pending = 0;
    }
    result.unwrap_or(messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compaction_fields_carry_the_language_of_the_turns_it_replaces() {
        let messages = vec![
            json!({"role":"user","content":"\u{be4c}\u{b4dc} \u{b85c}\u{adf8} \u{d655}\u{c778}\u{d558}\u{ace0} \u{c2e4}\u{d328}\u{d55c} \u{d14c}\u{c2a4}\u{d2b8} \u{ace0}\u{ccd0}\u{c918}","timestamp":1}),
        ];
        let fields = compaction_reply_language_fields(&messages);
        assert_eq!(fields.user_language.as_deref(), Some("Korean"));
        assert_eq!(fields.user_language_requested, Some(false));
        // A later summary carries the earlier language forward without any user turn.
        let chained = vec![
            json!({"role":"compactionSummary","summary":"s","tokensBefore":1,"timestamp":2,"userLanguage":"Korean","userLanguageRequested":false}),
        ];
        assert_eq!(
            compaction_reply_language_fields(&chained)
                .user_language
                .as_deref(),
            Some("Korean")
        );
        // An unrecorded name is never accepted back from a session file.
        assert_eq!(recorded_reply_language("Klingon", false), None);
    }

    #[test]
    fn reads_the_upstream_language_cases() {
        assert_eq!(
            read_reply_language("아직이야? 얼마나 진행됐어"),
            ReplyLanguageReading::Language("Korean".to_owned())
        );
        assert_eq!(
            read_reply_language("PR #123 리뷰해줘 bundle-inputs check도 돌려"),
            ReplyLanguageReading::Language("Korean".to_owned())
        );
        assert_eq!(
            read_reply_language(
                "<environment_context>\n  <cwd>/repo</cwd>\n</environment_context>\n고쳐줘"
            ),
            ReplyLanguageReading::Language("Korean".to_owned())
        );
        assert_eq!(
            read_reply_language("このテストを直してください"),
            ReplyLanguageReading::Language("Japanese".to_owned())
        );
        assert_eq!(
            read_reply_language("帮我看一下这个测试为什么失败"),
            ReplyLanguageReading::Language("Chinese".to_owned())
        );
        assert_eq!(
            read_reply_language("Почини этот тест, пожалуйста"),
            ReplyLanguageReading::Language("Cyrillic script".to_owned())
        );
        assert_eq!(
            read_reply_language("please translate 안녕 into English for the greeting screen"),
            ReplyLanguageReading::Latin
        );
        assert_eq!(
            read_reply_language("corrige ce test s'il te plaît"),
            ReplyLanguageReading::Latin
        );
        assert_eq!(
            read_reply_language("```\n빌드 실패\n```"),
            ReplyLanguageReading::None
        );
    }

    #[test]
    fn multi_byte_text_inside_a_tag_keeps_the_prose_after_it() {
        assert_eq!(user_prose("<note>한글</note> 고쳐줘"), "  고쳐줘");
        assert_eq!(
            read_reply_language("<note>한글</note> 고쳐줘"),
            ReplyLanguageReading::Language("Korean".to_owned())
        );
        assert_eq!(
            read_reply_language("<note>please fix the build</note> 고쳐줘"),
            ReplyLanguageReading::Language("Korean".to_owned())
        );
    }

    #[test]
    fn a_url_anywhere_in_the_text_is_not_prose() {
        assert_eq!(
            user_prose("check https://example.com/로그 now"),
            "check   now"
        );
        assert_eq!(user_prose("see http://a.b"), "see  ");
        assert_eq!(user_prose("xhttps://a b"), "xhttps://a b");
    }

    #[test]
    fn a_tie_resolves_to_the_script_seen_first() {
        assert_eq!(
            read_reply_language("안녕 привет"),
            ReplyLanguageReading::Language("Korean".to_owned())
        );
        assert_eq!(
            read_reply_language("привет 안녕"),
            ReplyLanguageReading::Language("Cyrillic script".to_owned())
        );
    }

    #[test]
    fn inserts_one_note_after_long_tool_output_and_keeps_prefix_stable() {
        let long = "The build finished and every check reported green on this head. "
            .repeat(REPLY_LANGUAGE_NOTE_MIN_CHARS.div_ceil(60) + 1);
        let user = json!({"role": "user", "content": "아직이야? 얼마나 진행됐어", "timestamp": 1});
        let call = json!({"role": "assistant", "content": [{"type": "toolCall", "id": "call-1", "name": "read", "arguments": {}}], "stopReason": "toolUse", "timestamp": 2});
        let result = json!({"role": "toolResult", "toolCallId": "call-1", "toolName": "read", "content": [{"type": "text", "text": long}], "isError": false, "timestamp": 3});
        let first = insert_reply_language_notes(vec![user.clone(), call.clone(), result.clone()]);
        assert_eq!(first.len(), 4);
        assert_eq!(first[3]["role"], "user");
        assert_eq!(
            first[3]["content"][0]["text"],
            reply_language_note("Korean")
        );
        let second = insert_reply_language_notes(vec![
            user,
            call,
            result,
            json!({"role": "assistant", "content": [{"type": "toolCall", "id": "call-2", "name": "read", "arguments": {}}], "stopReason": "toolUse", "timestamp": 4}),
            json!({"role": "toolResult", "toolCallId": "call-2", "toolName": "read", "content": [{"type": "text", "text": "ok"}], "isError": false, "timestamp": 5}),
        ]);
        assert_eq!(second[..first.len()], first[..]);
    }

    #[test]
    fn adds_no_note_for_an_english_user_or_a_short_result() {
        let long = "The build finished and every check reported green on this head. "
            .repeat(REPLY_LANGUAGE_NOTE_MIN_CHARS.div_ceil(60) + 1);
        for (user_text, output) in [
            (
                "check the build log and fix the failing test",
                long.as_str(),
            ),
            ("빌드 로그 확인해줘", "ok"),
        ] {
            let messages = vec![
                json!({"role": "user", "content": user_text, "timestamp": 1}),
                json!({"role": "assistant", "content": [], "timestamp": 2}),
                json!({"role": "toolResult", "toolCallId": "call-1", "toolName": "read", "content": [{"type": "text", "text": output}], "isError": false, "timestamp": 3}),
            ];
            let out = insert_reply_language_notes(messages.clone());
            assert_eq!(out, messages);
        }
    }

    #[test]
    fn converting_twice_keeps_one_note() {
        let long = "The build finished and every check reported green on this head. "
            .repeat(REPLY_LANGUAGE_NOTE_MIN_CHARS.div_ceil(60) + 1);
        let messages = vec![
            json!({"role": "user", "content": "고쳐줘", "timestamp": 1}),
            json!({"role": "assistant", "content": [], "timestamp": 2}),
            json!({"role": "toolResult", "toolCallId": "call-1", "toolName": "read", "content": [{"type": "text", "text": long}], "isError": false, "timestamp": 3}),
        ];
        let once = insert_reply_language_notes(messages);
        let twice = insert_reply_language_notes(once.clone());
        let notes = twice
            .iter()
            .filter(|message| {
                message["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        block["text"]
                            .as_str()
                            .is_some_and(|text| text.contains("Reply language:"))
                    })
                })
            })
            .count();
        assert_eq!(notes, 1);
        assert_eq!(twice, once);
    }
}
