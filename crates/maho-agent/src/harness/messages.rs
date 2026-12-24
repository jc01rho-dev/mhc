//! Port of senpi packages/agent/src/harness/messages.ts.

use maho_ai::types::{ContentBlock, Message, TextContent, UserContent, UserMessage};
use maho_ai::utils::drop_failed_assistant_turns::drop_failed_assistant_turns_owned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::{AgentMessage, CustomAgentMessage};

pub const COMPACTION_SUMMARY_PREFIX: &str = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n";
pub const COMPACTION_SUMMARY_SUFFIX: &str = "\n</summary>";
pub const BRANCH_SUMMARY_PREFIX: &str =
    "The following is a summary of a branch that this conversation came back from:\n\n<summary>\n";
pub const BRANCH_SUMMARY_SUFFIX: &str = "</summary>";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BashExecutionMessage {
    #[serde(default = "bash_execution_role")]
    pub role: String,
    pub command: String,
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    pub cancelled: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
    pub timestamp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_from_context: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CustomMessageContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessage {
    #[serde(default = "custom_role")]
    pub role: String,
    pub custom_type: String,
    pub content: CustomMessageContent,
    pub display: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummaryMessage {
    #[serde(default = "branch_summary_role")]
    pub role: String,
    pub summary: String,
    pub from_id: Option<String>,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionSummaryMessage {
    #[serde(default = "compaction_summary_role")]
    pub role: String,
    pub summary: String,
    pub tokens_before: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// The reply language the user's messages before the compaction established (omo#11527).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_language: Option<String>,
    /// Whether the user explicitly asked for `user_language`, rather than writing in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_language_requested: Option<bool>,
    pub timestamp: i64,
}

fn bash_execution_role() -> String {
    "bashExecution".to_owned()
}

fn custom_role() -> String {
    "custom".to_owned()
}

fn branch_summary_role() -> String {
    "branchSummary".to_owned()
}

fn compaction_summary_role() -> String {
    "compactionSummary".to_owned()
}

pub fn bash_execution_to_text(message: &BashExecutionMessage) -> String {
    let mut text = format!("Ran `{}`\n", message.command);
    if message.output.is_empty() {
        text.push_str("(no output)");
    } else {
        text.push_str(&format!("```\n{}\n```", message.output));
    }
    if message.cancelled {
        text.push_str("\n\n(command cancelled)");
    } else if message.exit_code.is_some_and(|code| code != 0) {
        text.push_str(&format!(
            "\n\nCommand exited with code {}",
            message.exit_code.unwrap_or_default()
        ));
    }
    if message.truncated
        && let Some(path) = &message.full_output_path
    {
        text.push_str(&format!("\n\n[Output truncated. Full output: {path}]"));
    }
    text
}

pub fn create_branch_summary_message(
    summary: impl Into<String>,
    from_id: Option<String>,
    timestamp: impl Into<TimestampInput>,
) -> BranchSummaryMessage {
    BranchSummaryMessage {
        role: branch_summary_role(),
        summary: summary.into(),
        from_id,
        timestamp: timestamp.into().to_millis(),
    }
}

pub fn create_compaction_summary_message(
    summary: impl Into<String>,
    tokens_before: i64,
    timestamp: impl Into<TimestampInput>,
) -> CompactionSummaryMessage {
    CompactionSummaryMessage {
        role: compaction_summary_role(),
        summary: summary.into(),
        tokens_before,
        details: None,
        user_language: None,
        user_language_requested: None,
        timestamp: timestamp.into().to_millis(),
    }
}

pub fn create_custom_message(
    custom_type: impl Into<String>,
    content: CustomMessageContent,
    display: bool,
    details: Option<Value>,
    timestamp: impl Into<TimestampInput>,
) -> CustomMessage {
    CustomMessage {
        role: custom_role(),
        custom_type: custom_type.into(),
        content,
        display,
        details,
        timestamp: timestamp.into().to_millis(),
    }
}

/// `timestamp: string | number` normalized to milliseconds since the Unix epoch.
#[derive(Debug, Clone)]
pub enum TimestampInput {
    Number(i64),
    IsoString(String),
}

impl TimestampInput {
    fn to_millis(&self) -> i64 {
        match self {
            TimestampInput::Number(value) => *value,
            TimestampInput::IsoString(value) => parse_iso_millis(value),
        }
    }
}

impl From<i64> for TimestampInput {
    fn from(value: i64) -> Self {
        TimestampInput::Number(value)
    }
}

impl From<String> for TimestampInput {
    fn from(value: String) -> Self {
        TimestampInput::IsoString(value)
    }
}

impl From<&str> for TimestampInput {
    fn from(value: &str) -> Self {
        TimestampInput::IsoString(value.to_string())
    }
}

fn parse_iso_millis(value: &str) -> i64 {
    time_from_iso(value).unwrap_or_default()
}

fn time_from_iso(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    let normalized = trimmed.strip_suffix(['Z', 'z']).unwrap_or(trimmed);
    let (date, rest) = match normalized.split_once(['T', 't']) {
        Some(parts) => parts,
        None => (normalized, ""),
    };
    let (rest, offset_seconds) = match rest.find(['+', '-']) {
        Some(index) => {
            let (clock, offset) = rest.split_at(index);
            let (hours, minutes) = offset[1..].split_once(':')?;
            let hours: i64 = hours.parse().ok()?;
            let minutes: i64 = minutes.parse().ok()?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let seconds = hours * 3_600 + minutes * 60;
            (
                clock,
                if offset.starts_with('-') {
                    -seconds
                } else {
                    seconds
                },
            )
        }
        None => (rest, 0),
    };
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;

    let mut time_parts = rest.split(':');
    let hour: i64 = time_parts.next().unwrap_or("0").parse().ok()?;
    let minute: i64 = time_parts.next().unwrap_or("0").parse().ok()?;
    let second_part = time_parts.next().unwrap_or("0");
    let (second, fraction) = second_part.split_once('.').unwrap_or((second_part, ""));
    let second: i64 = second.parse().ok()?;
    let millis: i64 = {
        let digits: String = fraction.chars().take(3).collect();
        let padded = format!("{digits:0<3}");
        padded.parse().unwrap_or(0)
    };

    let days = days_from_civil(year, month, day);
    Some(((days * 86_400 + hour * 3_600 + minute * 60 + second - offset_seconds) * 1_000) + millis)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

impl BranchSummaryMessage {
    pub fn to_llm(&self) -> Message {
        summary_to_llm(
            &self.summary,
            BRANCH_SUMMARY_PREFIX,
            BRANCH_SUMMARY_SUFFIX,
            self.timestamp,
        )
    }
}

/// What a reply-language note says the language rests on: the user writes in it.
pub const REPLY_LANGUAGE_WRITTEN: &str = "the language of the user's messages";
/// What a reply-language note says the language rests on: the user asked for it.
pub const REPLY_LANGUAGE_REQUESTED: &str = "the user asked for it";

/// senpi `replyLanguageNote` (omo#11527): the note naming the reply language after a long stretch
/// of harness text. maho-core's reply-language insertion and reading use this same text.
pub fn reply_language_note(language: &str, requested: bool) -> String {
    let basis = if requested {
        REPLY_LANGUAGE_REQUESTED
    } else {
        REPLY_LANGUAGE_WRITTEN
    };
    format!(
        "Reply language: {language} ({basis}). The text since the user's last message is tool output, files, notices or a summary; keep writing to the user in {language}."
    )
}

impl CompactionSummaryMessage {
    /// The summary as a user turn; one that carries `userLanguage` (set from the session's
    /// projection) ends with the reply-language note after the closing tag, as senpi's does.
    pub fn to_llm(&self) -> Message {
        let suffix = match &self.user_language {
            Some(language) => format!(
                "{COMPACTION_SUMMARY_SUFFIX}\n\n{}",
                reply_language_note(language, self.user_language_requested == Some(true))
            ),
            None => COMPACTION_SUMMARY_SUFFIX.to_owned(),
        };
        let mut message = summary_to_llm(
            &self.summary,
            COMPACTION_SUMMARY_PREFIX,
            &suffix,
            self.timestamp,
        );
        if is_append_only_chunk_log(self.details.as_ref())
            && let Message::User(user) = &mut message
        {
            user.prompt_cache_breakpoint = Some(true);
        }
        message
    }
}

/// senpi `isAppendOnlyChunkLog`: a sealed chunk-log summary keeps the cache boundary stable.
fn is_append_only_chunk_log(details: Option<&Value>) -> bool {
    details
        .and_then(|details| details.get("chunkLog"))
        .and_then(|chunk_log| chunk_log.get("schema"))
        .and_then(Value::as_str)
        == Some("senpi.compaction.chunk-log.v1")
}

fn summary_to_llm(summary: &str, prefix: &str, suffix: &str, timestamp: i64) -> Message {
    Message::User(UserMessage {
        content: UserContent::Blocks(vec![ContentBlock::text(format!(
            "{prefix}{summary}{suffix}"
        ))]),
        timestamp,
        client_message_id: None,
        client_turn_id: None,
        details: None,
        prompt_cache_breakpoint: None,
    })
}

fn custom_message_to_llm(message: &CustomMessage) -> Message {
    let content = match &message.content {
        CustomMessageContent::Text(text) => vec![ContentBlock::Text(TextContent {
            text: text.clone(),
            ..TextContent::default()
        })],
        CustomMessageContent::Blocks(blocks) => blocks.clone(),
    };
    Message::User(UserMessage {
        content: UserContent::Blocks(content),
        timestamp: message.timestamp,
        client_message_id: None,
        client_turn_id: None,
        details: None,
        prompt_cache_breakpoint: None,
    })
}

/// Project one custom app message onto the provider message the model sees.
pub fn custom_agent_message_to_llm(message: &CustomAgentMessage) -> Message {
    match message {
        CustomAgentMessage::BashExecution(bash) => Message::User(UserMessage {
            content: UserContent::Blocks(vec![ContentBlock::text(bash_execution_to_text(bash))]),
            timestamp: bash.timestamp,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        }),
        CustomAgentMessage::Custom(custom) => custom_message_to_llm(custom),
        CustomAgentMessage::BranchSummary(branch) => branch.to_llm(),
        CustomAgentMessage::CompactionSummary(compaction) => compaction.to_llm(),
    }
}

/// Role discriminant of a custom app message.
pub fn custom_agent_message_role(message: &CustomAgentMessage) -> &'static str {
    match message {
        CustomAgentMessage::BashExecution(_) => "bashExecution",
        CustomAgentMessage::Custom(_) => "custom",
        CustomAgentMessage::BranchSummary(_) => "branchSummary",
        CustomAgentMessage::CompactionSummary(_) => "compactionSummary",
    }
}

/// convertToLlm: drop excluded bash-execution messages, then drop failed assistant turns.
pub fn convert_to_llm(messages: Vec<AgentMessage>) -> Vec<Message> {
    let converted: Vec<Message> = messages
        .into_iter()
        .filter_map(|message| match message {
            AgentMessage::Llm(message) => Some(message),
            AgentMessage::Custom(custom) => match custom {
                CustomAgentMessage::BashExecution(bash)
                    if bash.exclude_from_context == Some(true) =>
                {
                    None
                }
                custom => Some(custom_agent_message_to_llm(&custom)),
            },
        })
        .collect();
    drop_failed_assistant_turns_owned(converted)
}

/// Borrowing variant of [`convert_to_llm`].
// PERF-DIVERGENCE(senpi compaction.ts): upstream's convertToLlm maps the input array without copying it; we add a slice-taking variant that clones only the kept messages instead of callers deep-copying the whole slice first. Output is identical to `convert_to_llm(messages.to_vec())`.
pub fn convert_to_llm_ref(messages: &[AgentMessage]) -> Vec<Message> {
    let converted: Vec<Message> = messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::Llm(message) => Some(message.clone()),
            AgentMessage::Custom(custom) => match custom {
                CustomAgentMessage::BashExecution(bash)
                    if bash.exclude_from_context == Some(true) =>
                {
                    None
                }
                custom => Some(custom_agent_message_to_llm(custom)),
            },
        })
        .collect();
    drop_failed_assistant_turns_owned(converted)
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;

    #[test]
    fn constructors_normalize_timezone_offsets() {
        // Given timestamps representing the same instant across day boundaries.
        for timestamp in [
            "1970-01-01T02:00:01.123+02:00",
            "1969-12-31T18:30:01.123-05:30",
            "1970-01-01T00:00:01.123Z",
        ] {
            // When constructing each timestamp-bearing message.
            let branch = create_branch_summary_message("", None, timestamp);
            let compaction = create_compaction_summary_message("", 0, timestamp);
            let custom = create_custom_message(
                "",
                CustomMessageContent::Text(String::new()),
                false,
                None,
                timestamp,
            );
            // Then the constructors agree on UTC epoch milliseconds.
            assert_eq!(
                [branch.timestamp, compaction.timestamp, custom.timestamp],
                [1_123; 3]
            );
        }
    }

    #[test]
    fn parses_timezone_offsets_without_fractional_seconds() {
        // Given a positive timezone offset without fractional seconds.
        let timestamp = "1970-01-01T02:00:01+02:00";
        // When parsing the timestamp.
        let millis = time_from_iso(timestamp);
        // Then the offset is subtracted from the local clock.
        assert_eq!(millis, Some(1_000));
    }
}

#[cfg(test)]
mod reply_language_note_tests {
    use super::*;

    fn summary_text(summary: &CompactionSummaryMessage) -> String {
        let Message::User(user) = summary.to_llm() else {
            panic!("a compaction summary converts to a user message");
        };
        let UserContent::Blocks(blocks) = user.content else {
            panic!("a compaction summary converts to content blocks");
        };
        blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_summary_says_whether_the_user_asked_for_the_reply_language() {
        // Given a summary that carries a reply language the user wrote in.
        let mut summary = create_compaction_summary_message("s", 5, 6);
        summary.user_language = Some("English".to_owned());
        let written = summary_text(&summary);

        // When the same language was explicitly requested.
        summary.user_language_requested = Some(true);
        let requested = summary_text(&summary);

        // Then each note names its own basis and only that one.
        assert!(written.contains(&reply_language_note("English", false)));
        assert!(!written.contains(&reply_language_note("English", true)));
        assert!(requested.contains(&reply_language_note("English", true)));
        assert!(!requested.contains(&reply_language_note("English", false)));
    }

    #[test]
    fn a_summary_without_a_reply_language_carries_no_note() {
        let summary = create_compaction_summary_message("s", 5, 6);

        assert!(!summary_text(&summary).contains("Reply language:"));
    }
}
