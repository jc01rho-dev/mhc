//! Port of senpi packages/ai/src/providers/google-per-user-quota.models.ts.

use crate::types::{InputModality, Model, ModelCost, ModelThinkingLevel, ThinkingLevelMap};
use std::collections::BTreeMap;

pub const GOOGLE_PER_USER_QUOTA_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

fn thinking_levels(minimal: bool, xhigh: bool) -> ThinkingLevelMap {
    [
        (ModelThinkingLevel::Off, None),
        (
            ModelThinkingLevel::Minimal,
            minimal.then(|| "minimal".to_owned()),
        ),
        (ModelThinkingLevel::Low, Some("low".to_owned())),
        (ModelThinkingLevel::Medium, Some("medium".to_owned())),
        (ModelThinkingLevel::High, Some("high".to_owned())),
        (ModelThinkingLevel::Xhigh, xhigh.then(|| "xhigh".to_owned())),
        (ModelThinkingLevel::Max, None),
    ]
    .into_iter()
    .collect()
}

fn model(id: &str, name: &str, levels: ThinkingLevelMap, user_agent: &str) -> Model {
    Model {
        id: id.to_owned(),
        name: name.to_owned(),
        api: "google-interactions".to_owned(),
        provider: "google-per-user-quota".to_owned(),
        base_url: GOOGLE_PER_USER_QUOTA_BASE_URL.to_owned(),
        reasoning: true,
        default_thinking_level: None,
        thinking_level_map: Some(levels),
        prompt_cache: None,
        supports_assistant_prefill: None,
        input: vec![InputModality::Text, InputModality::Image],
        cost: ModelCost::default(),
        context_window: 1_048_576,
        max_tokens: 65_536,
        sampling_params: None,
        headers: Some(BTreeMap::from([("User-Agent".into(), user_agent.into())])),
        cache_retention: None,
        upstream_model_id: None,
        deprecated: None,
        service_tier: None,
        recover_text_tool_calls: None,
        compat: None,
        input_limits: None,
        release_date: None,
    }
}

pub fn google_per_user_quota_models(user_agent: &str) -> Vec<Model> {
    vec![
        model(
            "gemini-4-hydrogen",
            "Gemini 4 Hydrogen",
            thinking_levels(false, true),
            user_agent,
        ),
        model(
            "gemini-4-neon",
            "Gemini 4 Neon",
            thinking_levels(false, true),
            user_agent,
        ),
        model(
            "gemini-4-carbon",
            "Gemini 4 Carbon",
            thinking_levels(false, false),
            user_agent,
        ),
        model(
            "gemini-3.5-flash-lite",
            "Gemini 3.5 Flash-Lite",
            thinking_levels(true, false),
            user_agent,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::clamp_thinking_level;

    #[test]
    fn plan_models_use_host_identity_and_supported_effort() {
        let models = google_per_user_quota_models("example/1");
        assert_eq!(models.len(), 4);
        for model in &models {
            assert_eq!(model.api, "google-interactions");
            assert_eq!(model.provider, "google-per-user-quota");
            assert_eq!(
                model
                    .headers
                    .as_ref()
                    .and_then(|headers| headers.get("User-Agent")),
                Some(&"example/1".to_owned())
            );
            assert_eq!(model.cost.input, 0.0);
            assert_eq!(model.cost.output, 0.0);
        }
        assert_eq!(
            clamp_thinking_level(&models[0], ModelThinkingLevel::Max),
            ModelThinkingLevel::Xhigh
        );
        assert_eq!(
            clamp_thinking_level(&models[2], ModelThinkingLevel::Max),
            ModelThinkingLevel::High
        );
        assert_eq!(
            clamp_thinking_level(&models[3], ModelThinkingLevel::Minimal),
            ModelThinkingLevel::Minimal
        );
    }
}
