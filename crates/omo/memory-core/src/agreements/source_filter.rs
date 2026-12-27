//! Classification and envelope cleanup for user turns entering agreement extraction.

use std::borrow::Cow;

use serde_json::Value;

const GATEWAY_BOILERPLATE_KEYS: [&str; 4] =
    ["taskContext", "outputLanguage", "turnPlan", "authority"];

const GATEWAY_ENVELOPE_METADATA_KEYS: [&str; 4] =
    ["channelId", "messageId", "requestKind", "language"];

const GATEWAY_PLATFORMS: [&str; 5] = ["slack", "discord", "mattermost", "telegram", "buzz"];

const GATEWAY_ROLES: [&str; 3] = ["owner", "member", "observation"];

const INELIGIBLE_PREFIXES: [&str; 5] = [
    "[LEAD]",
    "[다른 작업에서 전달됨:",
    "subtask (",
    "불편 백로그에서 시작:",
    "You are one slice of a larger task",
];

/// First lines the ask-user extension writes when a question closes without the person answering it.
const NO_ANSWER_REASONS: [&str; 4] = [
    "The user did not answer",
    "The user dismissed the question.",
    "The pending question could not be resumed after a restart",
    "This session has no user attached",
];

/// Lines of such a frame that still carry the person's own comment or picks.
const PERSON_REPLY_LINES: [&str; 2] = [
    "The user responded: ",
    "Before going idle the user had selected",
];

fn starts_with_any(text: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|prefix| text.starts_with(prefix))
}

/// An `[Answer to question ID]` frame is delivered as a user turn even when nobody answered.
fn is_unanswered_question_frame(text: &str) -> bool {
    let Some((_, body)) = text
        .strip_prefix("[Answer to question ")
        .and_then(|rest| rest.split_once(']'))
    else {
        return false;
    };
    let body = body.trim_start();
    starts_with_any(body, &NO_ANSWER_REASONS)
        && !body
            .lines()
            .any(|line| starts_with_any(line, &PERSON_REPLY_LINES))
}

fn is_harness_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    starts_with_any(trimmed, &INELIGIBLE_PREFIXES) || is_unanswered_question_frame(trimmed)
}

fn is_gateway_source(source: &str) -> bool {
    if source.starts_with("internal-") && source.len() > "internal-".len() {
        return true;
    }
    let Some((platform, role)) = source.split_once('-') else {
        return false;
    };
    GATEWAY_PLATFORMS.contains(&platform) && GATEWAY_ROLES.contains(&role)
}

fn is_gateway_envelope(map: &serde_json::Map<String, Value>) -> bool {
    let valid_source = map
        .get("source")
        .and_then(Value::as_str)
        .is_some_and(is_gateway_source);
    if !valid_source || !map.get("content").is_some_and(Value::is_string) {
        return false;
    }
    GATEWAY_ENVELOPE_METADATA_KEYS
        .iter()
        .any(|key| map.get(*key).is_some_and(Value::is_string))
}

fn is_ineligible_gateway_source(source: &str) -> bool {
    source.starts_with("internal-")
        || source.ends_with("-observation")
        || source.ends_with("-member")
}

pub fn is_agreement_eligible_user_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.starts_with('{')
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed)
    {
        if map
            .get("source")
            .and_then(Value::as_str)
            .is_some_and(is_ineligible_gateway_source)
        {
            return false;
        }
        if map
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(is_harness_text)
        {
            return false;
        }
        return true;
    }
    !is_harness_text(trimmed)
}

pub fn strip_gateway_envelope_boilerplate(text: &str) -> Cow<'_, str> {
    let trimmed = text.trim_start();
    if !trimmed.starts_with('{') {
        return Cow::Borrowed(text);
    }
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(trimmed) else {
        return Cow::Borrowed(text);
    };
    if !is_gateway_envelope(&map) {
        return Cow::Borrowed(text);
    }
    let mut removed = false;
    for key in GATEWAY_BOILERPLATE_KEYS {
        if map.get(key).is_some_and(Value::is_string) && map.remove(key).is_some() {
            removed = true;
        }
    }
    if !removed {
        return Cow::Borrowed(text);
    }
    match serde_json::to_string(&Value::Object(map)) {
        Ok(compact) => Cow::Owned(compact),
        Err(_) => Cow::Borrowed(text),
    }
}

#[cfg(test)]
#[path = "source_filter_tests.rs"]
mod tests;
