//! Port of senpi packages/ai/src/api/openai-prompt-cache.ts.

use serde_json::{Map, Value, json};

use crate::types::{Context, Message, TranscriptContext};
use crate::utils::hash::short_hash;
use crate::utils::text::get_system_message_text;
use crate::utils::transcript::get_initial_system_message;

pub const OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH: usize = 64;

const PREFIX_VERSION: &str = "maho-responses-prefix-v1";

/// Legacy adapters flatten the first system message into a string. Restore only its
/// cache marker; the effective tools and unmarked prompt must match the wire context.
pub(super) fn cache_transcript(original: &Context, resolved: &Context) -> TranscriptContext {
    let mut transcript = crate::types::transcript::normalize_context(resolved);
    if original.system_prompt.as_deref().is_none_or(str::is_empty)
        && original.tools.as_deref().is_none_or(<[_]>::is_empty)
        && let Some(initial) = get_initial_system_message(&original.messages)
        && let Some(Message::System(system)) = transcript.messages.first_mut()
    {
        system.stable_prefix.clone_from(&initial.stable_prefix);
    }
    transcript
}

/// Cache affinity belongs to the reusable leading prefix, never to a conversation UUID.
pub fn derive_openai_prompt_cache_key(
    model_id: &str,
    context: &TranscriptContext,
) -> Option<String> {
    let initial = get_initial_system_message(&context.messages);
    let mut tools: Vec<&crate::types::Tool> = initial
        .map(|message| message.tools_added.iter().collect())
        .unwrap_or_default();
    tools.sort_by(|a, b| a.name.encode_utf16().cmp(b.name.encode_utf16()));
    let tools: Vec<Value> = tools
        .into_iter()
        .map(|tool| {
            let mut entry = Map::new();
            entry.insert("name".into(), json!(tool.name));
            entry.insert("description".into(), json!(tool.description));
            entry.insert("parameters".into(), tool.parameters.clone());
            if let Some(freeform) = tool
                .freeform
                .as_ref()
                .and_then(|v| serde_json::to_value(v).ok())
            {
                entry.insert("freeform".into(), freeform);
            }
            if let Some(sampling) = tool
                .constrained_sampling
                .as_ref()
                .and_then(|v| serde_json::to_value(v).ok())
            {
                entry.insert("constrainedSampling".into(), sampling);
            }
            Value::Object(entry)
        })
        .collect();
    let system_text = initial
        .map(|message| {
            message
                .stable_prefix
                .clone()
                .unwrap_or_else(|| get_system_message_text(&message.content, &message.sections))
        })
        .unwrap_or_default();
    let prefix = Value::Array(vec![
        json!(PREFIX_VERSION),
        json!(model_id),
        json!(system_text),
        Value::Array(tools),
    ])
    .to_string();
    clamp_openai_prompt_cache_key(Some(&format!("{PREFIX_VERSION}-{}", short_hash(&prefix))))
}

pub fn clamp_openai_prompt_cache_key(key: Option<&str>) -> Option<String> {
    let key = key?;
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH {
        return Some(key.to_owned());
    }
    Some(chars[..OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH].iter().collect())
}

pub fn apply_chat_gpt_subscription_cache_affinity_headers(
    headers: &mut reqwest::header::HeaderMap,
    session_id: Option<&str>,
) {
    let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
        return;
    };
    for name in ["session-id", "thread-id", "x-client-request-id"] {
        let Ok(value) = reqwest::header::HeaderValue::from_str(session_id) else {
            continue;
        };
        headers.insert(reqwest::header::HeaderName::from_static(name), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_by_code_point_like_array_from() {
        assert_eq!(clamp_openai_prompt_cache_key(None), None);
        assert_eq!(
            clamp_openai_prompt_cache_key(Some("short")),
            Some("short".into())
        );
        let long = "é".repeat(70);
        let clamped = clamp_openai_prompt_cache_key(Some(&long)).expect("clamped");
        assert_eq!(clamped.chars().count(), OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH);
    }

    #[test]
    fn derived_key_is_stable_and_prefix_versioned() {
        let context = TranscriptContext {
            messages: Vec::new(),
            active_tool_names: None,
        };
        let a = derive_openai_prompt_cache_key("gpt-5", &context).expect("key");
        assert_eq!(
            Some(a.clone()),
            derive_openai_prompt_cache_key("gpt-5", &context)
        );
        assert!(a.starts_with("maho-responses-prefix-v1-"));
        assert!(a.chars().count() <= OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH);
        assert_ne!(Some(a), derive_openai_prompt_cache_key("gpt-6", &context));
    }

    #[test]
    fn unmarked_key_includes_sections_but_an_empty_mark_is_explicit() {
        use crate::types::Message;
        use crate::types::transcript::create_initial_system_message;

        let key = |prefix: Option<&str>, tail: &str| {
            let mut initial = create_initial_system_message(Some("base"), None).expect("system");
            initial.stable_prefix = prefix.map(str::to_owned);
            initial.sections.insert("context".into(), Some(tail.into()));
            let context = TranscriptContext {
                messages: vec![Message::System(initial)],
                active_tool_names: None,
            };
            derive_openai_prompt_cache_key("gpt-5", &context).expect("key")
        };
        assert_ne!(key(None, "A"), key(None, "B"));
        assert_eq!(key(Some(""), "A"), key(Some(""), "B"));
        assert_ne!(key(Some(""), "A"), key(Some("base"), "A"));
    }

    #[test]
    fn folded_instructions_change_only_an_unmarked_key() {
        use crate::types::transcript::{normalize_context, resolve_provider_context};
        let key = |prefix: Option<&str>, update: &str| {
            let original: Context = serde_json::from_value(json!({"messages": [
                {"role":"system","content":"stable tail","stablePrefix":prefix,"timestamp":0},
                {"role":"user","content":"hi","timestamp":1},
                {"role":"system","content":update,"timestamp":2}
            ]}))
            .expect("context");
            let resolved = resolve_provider_context(&original, false);
            let key =
                derive_openai_prompt_cache_key("model", &cache_transcript(&original, &resolved));
            if prefix.is_none() {
                assert_eq!(
                    key,
                    derive_openai_prompt_cache_key("model", &normalize_context(&resolved))
                );
            }
            key.expect("cache key")
        };
        assert_ne!(key(None, "first"), key(None, "second"));
        assert_eq!(key(Some("stable"), "first"), key(Some("stable"), "second"));
    }

    #[test]
    fn affinity_headers_are_skipped_without_a_session_id() {
        let mut headers = reqwest::header::HeaderMap::new();
        apply_chat_gpt_subscription_cache_affinity_headers(&mut headers, None);
        assert!(headers.is_empty());

        apply_chat_gpt_subscription_cache_affinity_headers(&mut headers, Some(""));
        assert!(headers.is_empty());

        apply_chat_gpt_subscription_cache_affinity_headers(&mut headers, Some("s1"));
        assert_eq!(
            headers
                .get("session-id")
                .and_then(|value| value.to_str().ok()),
            Some("s1")
        );
        assert_eq!(
            headers
                .get("thread-id")
                .and_then(|value| value.to_str().ok()),
            Some("s1")
        );
        assert_eq!(
            headers
                .get("x-client-request-id")
                .and_then(|value| value.to_str().ok()),
            Some("s1")
        );
    }
}
