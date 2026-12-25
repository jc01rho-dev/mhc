use pretty_assertions::assert_eq;
use serde_json::json;

use super::prompts;
use super::tests::{contains, expect_resolved, models_of, resolve, spec_triple};
use super::*;

fn definition(name: &str) -> &'static BuiltinCategoryDefinition {
    builtin_category(name).unwrap_or_else(|| panic!("missing builtin category {name}"))
}

const ASTRA_IDS: [&str; 5] = [
    "gpt-6-astra",
    "openai/gpt-6-astra",
    "chatgpt-subscription/gpt-6-astra-fast",
    "vercel/openai/gpt-6-astra",
    "GPT-6-Astra",
];
const GPT_5_IDS: [&str; 4] = [
    "openai/gpt-5.6-sol",
    "chatgpt-subscription/gpt-5.6-terra",
    "openai/gpt-5.5",
    "gpt-5-5",
];
const OTHER_IDS: [Option<&str>; 4] = [
    Some("anthropic/claude-opus-5-5"),
    Some("kimi-coding/k3"),
    Some("zai-coding-plan/glm-5.3"),
    None,
];

fn gpt_5_and_other_ids() -> Vec<Option<&'static str>> {
    GPT_5_IDS
        .iter()
        .map(|id| Some(*id))
        .chain(OTHER_IDS)
        .collect()
}

// ---- category/openai-categories.test.ts ----

#[test]
fn gpt6_ids_match_with_and_without_provider_prefixes() {
    for id in ASTRA_IDS {
        assert!(is_gpt6_model(id), "{id}");
    }
    for id in GPT_5_IDS
        .iter()
        .copied()
        .chain(OTHER_IDS.into_iter().flatten())
    {
        assert!(!is_gpt6_model(id), "{id}");
    }
}

#[test]
fn ultrabrain_uses_the_astra_append_only_for_gpt6() {
    let generic = definition("ultrabrain").prompt_append;
    let resolve_append = definition("ultrabrain")
        .resolve_prompt_append
        .expect("ultrabrain resolver");
    for id in ASTRA_IDS {
        assert_eq!(
            resolve_ultrabrain_category_prompt_append(Some(id)),
            prompts::ULTRABRAIN_PROMPT_APPEND_GPT_6_ASTRA,
            "{id}"
        );
        assert_eq!(
            resolve_append(Some(id)),
            prompts::ULTRABRAIN_PROMPT_APPEND_GPT_6_ASTRA
        );
    }
    for id in gpt_5_and_other_ids() {
        assert_eq!(
            resolve_ultrabrain_category_prompt_append(id),
            generic,
            "{id:?}"
        );
        assert_eq!(resolve_append(id), generic);
    }
}

#[test]
fn deep_uses_the_gpt_append_for_any_gpt_model() {
    for id in ASTRA_IDS.iter().chain(GPT_5_IDS.iter()).copied() {
        assert_eq!(
            resolve_deep_category_prompt_append(Some(id)),
            prompts::DEEP_PROMPT_APPEND_GPT,
            "{id}"
        );
    }
}

#[test]
fn deep_uses_the_generic_append_for_other_vendors() {
    for id in OTHER_IDS {
        assert_eq!(
            resolve_deep_category_prompt_append(id),
            prompts::DEEP_PROMPT_APPEND,
            "{id:?}"
        );
    }
    assert_eq!(
        definition("deep").prompt_append,
        prompts::DEEP_PROMPT_APPEND
    );
    let wired = definition("deep").resolve_prompt_append.expect("resolver");
    for id in ASTRA_IDS.iter().map(|id| Some(*id)).chain(OTHER_IDS) {
        assert_eq!(wired(id), resolve_deep_category_prompt_append(id), "{id:?}");
    }
}

#[test]
fn no_deep_append_carries_an_escalation_contract() {
    for append in [prompts::DEEP_PROMPT_APPEND, prompts::DEEP_PROMPT_APPEND_GPT] {
        assert!(!append.contains("ESCALATE"));
        assert!(!append.contains("deep-high"));
    }
    assert!(
        builtin_category("deep-high").is_none(),
        "the split deep-high category is gone"
    );
    assert!(
        builtin_category("deep-low").is_none(),
        "the split deep-low category is gone"
    );
}

#[test]
fn unspecified_high_uses_the_astra_append_only_for_gpt6() {
    let generic = definition("unspecified-high").prompt_append;
    let resolve_append = definition("unspecified-high")
        .resolve_prompt_append
        .expect("unspecified-high resolver");
    for id in ASTRA_IDS {
        assert_eq!(
            resolve_unspecified_high_category_prompt_append(Some(id)),
            prompts::UNSPECIFIED_HIGH_PROMPT_APPEND_GPT_6_ASTRA,
            "{id}"
        );
        assert_eq!(
            resolve_append(Some(id)),
            prompts::UNSPECIFIED_HIGH_PROMPT_APPEND_GPT_6_ASTRA
        );
    }
    for id in gpt_5_and_other_ids() {
        assert_eq!(
            resolve_unspecified_high_category_prompt_append(id),
            generic,
            "{id:?}"
        );
    }
}

#[test]
fn each_model_specific_append_is_a_distinct_block_named_after_its_category() {
    let appends = [
        ("ultrabrain", prompts::ULTRABRAIN_PROMPT_APPEND_GPT_6_ASTRA),
        ("deep", prompts::DEEP_PROMPT_APPEND_GPT),
        (
            "unspecified-high",
            prompts::UNSPECIFIED_HIGH_PROMPT_APPEND_GPT_6_ASTRA,
        ),
    ];
    for (name, append) in appends {
        assert!(
            append.starts_with(&format!("<Category_Context name=\"{name}\">")),
            "{name}"
        );
        assert!(append.ends_with("</Category_Context>"), "{name}");
        assert_ne!(append, definition(name).prompt_append, "{name}");
    }
    let distinct: std::collections::BTreeSet<&str> =
        appends.iter().map(|(_, append)| *append).collect();
    assert_eq!(distinct.len(), 3);
}

#[test]
fn the_gpt_lanes_default_to_astra_medium_on_the_subscription_lane() {
    let config = |name: &str| {
        let config = definition(name).config;
        (config.model, config.variant)
    };
    assert_eq!(
        config("ultrabrain"),
        ("chatgpt-subscription/gpt-6.3-astra", Some("max"))
    );
    assert_eq!(
        config("deep"),
        ("chatgpt-subscription/gpt-6.3-astra", Some("medium"))
    );
    assert_eq!(
        config("unspecified-high"),
        ("anthropic/claude-opus-5-6", Some("medium"))
    );
}

#[test]
fn the_gpt_gates_open_on_their_own_models() {
    assert_eq!(
        definition("ultrabrain").requires_model.to_vec(),
        vec!["gpt-6.3-astra", "gpt-6.2-astra"]
    );
    assert_eq!(
        definition("deep").requires_model.to_vec(),
        vec!["gpt-6.3-astra", "gpt-6.2-astra"]
    );
    assert!(definition("unspecified-high").requires_model.is_empty());
}

fn served_models(spec: &ResolvedChildSpec) -> Vec<String> {
    let mut models = vec![format!("{}/{}", spec.provider, spec.model_id)];
    if let Some(fallbacks) = &spec.fallback_models {
        for entry in fallbacks {
            models.push(format!("{}/{}", entry.provider, entry.model_id));
        }
    }
    models
}

#[test]
fn astra_resolves_ultrabrain_and_deep_with_their_appends_on_either_lane() {
    for provider in ["openai", "chatgpt-subscription"] {
        let models = models_of(&[(provider, "gpt-6.2-astra")]);
        for (category, variant, append) in [
            (
                "ultrabrain",
                "max",
                prompts::ULTRABRAIN_PROMPT_APPEND_GPT_6_ASTRA,
            ),
            ("deep", "medium", prompts::DEEP_PROMPT_APPEND_GPT),
        ] {
            let resolved = expect_resolved(resolve(category, json!({}), &models));
            assert_eq!(
                spec_triple(&resolved),
                (provider, "gpt-6.2-astra", Some(variant))
            );
            assert_eq!(
                resolved.spec.prompt_append.as_deref(),
                Some(append),
                "{category}"
            );
        }
    }
}

#[test]
fn deep_selects_gpt_6_2_astra_with_no_older_astra_fallback() {
    let models = models_of(&[
        ("chatgpt-subscription", "gpt-6-astra"),
        ("chatgpt-subscription", "gpt-6.1-astra"),
        ("chatgpt-subscription", "gpt-6.2-astra"),
    ]);
    let resolved = expect_resolved(resolve("deep", json!({}), &models));
    assert_eq!(
        spec_triple(&resolved),
        ("chatgpt-subscription", "gpt-6.2-astra", Some("medium"))
    );
    assert_eq!(
        resolved.spec.prompt_append.as_deref(),
        Some(prompts::DEEP_PROMPT_APPEND_GPT)
    );
    assert_eq!(
        served_models(&resolved.spec),
        vec!["chatgpt-subscription/gpt-6.2-astra".to_string()]
    );
}

#[test]
fn fast_on_preferred_provider_never_blocks_exact_model_on_secondary() {
    for (category, fast, exact, secondary) in [
        ("deep", "gpt-6.3-astra-fast", "gpt-6.3-astra", "openai"),
        (
            "ultrabrain",
            "gpt-6.3-astra-fast",
            "gpt-6.3-astra",
            "opencode",
        ),
    ] {
        for config in [
            json!({}),
            json!({ "categories": { category: { "description": "house lane" } } }),
        ] {
            let resolved = expect_resolved(resolve(
                category,
                config,
                &models_of(&[("chatgpt-subscription", fast), (secondary, exact)]),
            ));
            assert_eq!(resolved.selection.source, ModelSelectionSource::Builtin);
            assert_eq!(
                resolved.selection.fallback_entry,
                category_fallback_chain(category).and_then(|chain| chain.first().cloned())
            );
            assert_eq!(
                served_models(&resolved.spec),
                vec![format!("{secondary}/{exact}")]
            );
        }
    }
}

#[test]
fn subscription_exact_model_wins_over_fast_and_api_lane() {
    let resolved = expect_resolved(resolve(
        "deep",
        json!({}),
        &models_of(&[
            ("openai", "gpt-6.2-astra"),
            ("chatgpt-subscription", "gpt-6.2-astra-fast"),
            ("chatgpt-subscription", "gpt-6.2-astra"),
        ]),
    ));
    assert_eq!(
        served_models(&resolved.spec),
        vec!["chatgpt-subscription/gpt-6.2-astra".to_string()]
    );
}

#[test]
fn older_and_fast_models_leave_both_lanes_unavailable() {
    let mut pairs = Vec::new();
    for provider in [
        "chatgpt-subscription",
        "openai",
        "github-copilot",
        "opencode",
    ] {
        for id in [
            "gpt-6-astra",
            "gpt-6.2-astra-fast",
            "gpt-6.1-sol",
            "gpt-6.2-sol-fast",
            "gpt-5.6-sol",
        ] {
            pairs.push((provider, id));
        }
    }
    let models = models_of(&pairs);
    for category in ["ultrabrain", "deep"] {
        let result = resolve(category, json!({}), &models);
        assert_eq!(result.kind(), "model_unavailable", "{category}");
        assert!(!contains(result.available_categories(), category));
    }
}

#[test]
fn description_only_entry_with_fast_tier_never_selects_fast() {
    let result = resolve(
        "deep",
        json!({ "categories": { "deep": { "description": "house lane" } } }),
        &models_of(&[("chatgpt-subscription", "gpt-6.2-astra-fast")]),
    );
    assert_eq!(result.kind(), "model_unavailable");
}

#[test]
fn user_model_override_onto_older_astra_is_honored() {
    let resolved = expect_resolved(resolve(
        "ultrabrain",
        json!({ "categories": { "ultrabrain": { "model": "openai/gpt-6-astra" } } }),
        &models_of(&[("openai", "gpt-6-astra")]),
    ));
    assert_eq!(resolved.spec.provider, "openai");
    assert_eq!(resolved.spec.model_id, "gpt-6-astra");
    assert_eq!(resolved.selection.source, ModelSelectionSource::User);
}

#[test]
fn user_fallback_models_naming_fast_tier_is_honored() {
    let resolved = expect_resolved(resolve(
        "deep",
        json!({ "categories": { "deep": { "fallback_models": ["chatgpt-subscription/gpt-6.2-astra-fast"] } } }),
        &models_of(&[("chatgpt-subscription", "gpt-6.2-astra-fast")]),
    ));
    assert_eq!(resolved.spec.model_id, "gpt-6.2-astra-fast");
    assert_eq!(resolved.selection.source, ModelSelectionSource::User);
}

#[test]
fn deep_has_no_gpt_6_sol_rung() {
    let result = resolve("deep", json!({}), &models_of(&[("openai", "gpt-6-sol")]));
    assert_eq!(result.kind(), "model_unavailable");
    assert!(!contains(result.available_categories(), "deep"));
}

#[test]
fn unspecified_high_carries_no_gpt_rung_and_runs_opus_5_5_at_medium() {
    for provider in ["openai", "chatgpt-subscription"] {
        let result = resolve(
            "unspecified-high",
            json!({}),
            &models_of(&[(provider, "gpt-6.2-astra")]),
        );
        assert_eq!(result.kind(), "model_unavailable", "{provider}");
    }
    let resolved = expect_resolved(resolve(
        "unspecified-high",
        json!({}),
        &models_of(&[("anthropic", "claude-opus-5-5")]),
    ));
    assert_eq!(
        spec_triple(&resolved),
        ("anthropic", "claude-opus-5-5", Some("medium"))
    );
    assert_eq!(
        resolved.spec.prompt_append.as_deref(),
        Some(definition("unspecified-high").prompt_append)
    );
}

#[test]
fn deep_never_resolves_on_gpt_6_2_sol_alone() {
    assert_eq!(
        resolve("deep", json!({}), &models_of(&[("openai", "gpt-6.2-sol")])).kind(),
        "model_unavailable"
    );
}

#[test]
fn either_retired_split_name_resolves_as_deep() {
    let models = models_of(&[("openai", "gpt-6.2-astra")]);
    for legacy in ["deep-low", "deep-high"] {
        let resolved = expect_resolved(resolve(legacy, json!({}), &models));
        assert_eq!(resolved.category, "deep", "{legacy}");
        assert_eq!(resolved.spec.model_id, "gpt-6.2-astra", "{legacy}");
        assert_eq!(resolved.spec.variant.as_deref(), Some("medium"), "{legacy}");
    }
}

#[test]
fn a_deep_overlay_follows_the_lane_append() {
    let resolved = expect_resolved(resolve(
        "deep",
        json!({ "categories": { "deep": { "prompt_append": "team-overlay" } } }),
        &models_of(&[("openai", "gpt-6.2-astra")]),
    ));
    assert_eq!(
        resolved.spec.prompt_append,
        Some(format!(
            "{}\n\nteam-overlay",
            prompts::DEEP_PROMPT_APPEND_GPT
        ))
    );
}
