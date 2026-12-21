//! Classification and envelope cleanup for user turns entering agreement extraction.

use std::borrow::Cow;

use serde_json::Value;

const GATEWAY_BOILERPLATE_KEYS: [&str; 4] =
    ["taskContext", "outputLanguage", "turnPlan", "authority"];

const INELIGIBLE_PREFIXES: [&str; 4] = [
    "[LEAD]",
    "subtask (",
    "불편 백로그에서 시작:",
    "You are one slice of a larger task",
];

fn has_ineligible_prefix(text: &str) -> bool {
    let trimmed = text.trim_start();
    INELIGIBLE_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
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
            .is_some_and(has_ineligible_prefix)
        {
            return false;
        }
        return true;
    }
    !has_ineligible_prefix(trimmed)
}

pub fn strip_gateway_envelope_boilerplate(text: &str) -> Cow<'_, str> {
    let trimmed = text.trim_start();
    if !trimmed.starts_with('{') {
        return Cow::Borrowed(text);
    }
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(trimmed) else {
        return Cow::Borrowed(text);
    };
    if !map.contains_key("source") || !map.contains_key("content") {
        return Cow::Borrowed(text);
    }
    let mut removed = false;
    for key in GATEWAY_BOILERPLATE_KEYS {
        if map.remove(key).is_some() {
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
