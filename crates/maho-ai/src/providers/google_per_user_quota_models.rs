//! Port of senpi packages/ai/src/providers/google-per-user-quota.models.ts (fork-owned catalog).
//!
//! Models served on the Google per-user quota route (Google AI Ultra plan). The route has no
//! model list endpoint, so Google's partner docs fix this list. Usage draws on the plan's shared
//! monthly allowance: no per-token cost. Thinking levels per the partner docs; `None` marks a
//! level a model does not accept.

use std::collections::BTreeMap;

use crate::types::{InputModality, Model, ModelCost, ModelThinkingLevel, ThinkingLevelMap};

pub const GOOGLE_PER_USER_QUOTA_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

fn level_map(entries: &[(ModelThinkingLevel, Option<&str>)]) -> ThinkingLevelMap {
    entries
        .iter()
        .map(|(level, value)| (*level, value.map(str::to_owned)))
        .collect()
}

fn up_to_xhigh() -> ThinkingLevelMap {
    level_map(&[
        (ModelThinkingLevel::Off, None),
        (ModelThinkingLevel::Minimal, None),
        (ModelThinkingLevel::Low, Some("low")),
        (ModelThinkingLevel::Medium, Some("medium")),
        (ModelThinkingLevel::High, Some("high")),
        (ModelThinkingLevel::Xhigh, Some("xhigh")),
        (ModelThinkingLevel::Max, None),
    ])
}

fn up_to_high() -> ThinkingLevelMap {
    level_map(&[
        (ModelThinkingLevel::Off, None),
        (ModelThinkingLevel::Minimal, None),
        (ModelThinkingLevel::Low, Some("low")),
        (ModelThinkingLevel::Medium, Some("medium")),
        (ModelThinkingLevel::High, Some("high")),
        (ModelThinkingLevel::Xhigh, None),
        (ModelThinkingLevel::Max, None),
    ])
}

fn minimal_to_high() -> ThinkingLevelMap {
    level_map(&[
        (ModelThinkingLevel::Off, None),
        (ModelThinkingLevel::Minimal, Some("minimal")),
        (ModelThinkingLevel::Low, Some("low")),
        (ModelThinkingLevel::Medium, Some("medium")),
        (ModelThinkingLevel::High, Some("high")),
        (ModelThinkingLevel::Xhigh, None),
        (ModelThinkingLevel::Max, None),
    ])
}

/// The plan's models, each sending the host app's `<product>/<version>` User-Agent that Google
/// identifies apps by.
pub fn google_per_user_quota_models(user_agent: &str) -> Vec<Model> {
    let entries: [(&str, &str, fn() -> ThinkingLevelMap); 4] = [
        ("gemini-4-hydrogen", "Gemini 4 Hydrogen", up_to_xhigh),
        ("gemini-4-neon", "Gemini 4 Neon", up_to_xhigh),
        ("gemini-4-carbon", "Gemini 4 Carbon", up_to_high),
        (
            "gemini-3.5-flash-lite",
            "Gemini 3.5 Flash-Lite",
            minimal_to_high,
        ),
    ];
    entries
        .into_iter()
        .map(|(id, name, levels)| Model {
            id: id.to_owned(),
            name: name.to_owned(),
            api: "google-interactions".to_owned(),
            provider: "google-per-user-quota".to_owned(),
            base_url: GOOGLE_PER_USER_QUOTA_BASE_URL.to_owned(),
            reasoning: true,
            default_thinking_level: None,
            thinking_level_map: Some(levels()),
            prompt_cache: None,
            supports_assistant_prefill: None,
            input: vec![InputModality::Text, InputModality::Image],
            cost: ModelCost {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
                tiers: None,
                effective_rates: None,
                unknown: None,
            },
            context_window: 1_048_576,
            max_tokens: 65_536,
            sampling_params: None,
            headers: Some(BTreeMap::from([(
                "User-Agent".to_owned(),
                user_agent.to_owned(),
            )])),
            cache_retention: None,
            upstream_model_id: None,
            deprecated: None,
            service_tier: None,
            recover_text_tool_calls: None,
            compat: None,
            input_limits: None,
        })
        .collect()
}
