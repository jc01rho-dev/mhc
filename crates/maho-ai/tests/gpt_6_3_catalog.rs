//! Catalog rows for GPT-6.3 Astra (senpi#8564, GPT-6.3 Astra support).

use maho_ai::models::{
    clamp_thinking_level, get_supported_thinking_levels, supports_configuration_update,
    supports_max, supports_xhigh,
};
use maho_ai::models_generated::get_builtin_model;
use maho_ai::types::{ModelThinkingLevel as L, ServiceTierPreference};

fn builtin(provider: &str, id: &str) -> maho_ai::types::Model {
    get_builtin_model(provider, id)
        .unwrap_or_else(|error| panic!("{provider}/{id}: {error}"))
        .clone()
}

#[test]
fn gpt_6_3_astra_ships_on_the_openai_provider_with_its_fast_tier() {
    for id in ["gpt-6.3-astra", "gpt-6.3-astra-fast"] {
        let model = builtin("openai", id);
        assert_eq!(model.api, "openai-responses", "{id}");
        assert_eq!(model.provider, "openai", "{id}");
        assert!(model.reasoning, "{id}");
        assert_eq!(model.context_window, 600_000, "{id}");
        assert_eq!(model.max_tokens, 128_000, "{id}");
    }
    let base = builtin("openai", "gpt-6.3-astra");
    let fast = builtin("openai", "gpt-6.3-astra-fast");
    assert_eq!(fast.upstream_model_id.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(fast.service_tier, Some(ServiceTierPreference::Priority));
    assert_eq!(fast.context_window, base.context_window);
    assert_eq!(fast.cost, base.cost);
}

#[test]
fn the_gpt_6_3_astra_effort_ladder_runs_low_to_max_and_off_clamps_to_low() {
    let model = builtin("openai", "gpt-6.3-astra");
    assert_eq!(
        get_supported_thinking_levels(&model),
        vec![L::Low, L::Medium, L::High, L::Xhigh, L::Max, L::Persistent]
    );
    assert_eq!(clamp_thinking_level(&model, L::Minimal), L::Low);
    assert_eq!(clamp_thinking_level(&model, L::Off), L::Low);
    assert!(supports_xhigh(&model) && supports_max(&model));
}

#[test]
fn custom_gpt_6_3_astra_without_a_catalog_map_still_infers_the_full_ladder() {
    for id in ["gpt-6.3-astra", "gpt-6.3-astra-fast"] {
        let mut model = builtin("openai", id);
        model.thinking_level_map = None;
        let inferred = maho_ai::models::infer_openai_thinking_level_map(&model)
            .unwrap_or_else(|| panic!("{id}: expected inferred thinking level map"));
        assert_eq!(
            inferred.get(&L::Xhigh),
            Some(&Some("xhigh".to_string())),
            "{id}"
        );
        assert_eq!(
            inferred.get(&L::Max),
            Some(&Some("max".to_string())),
            "{id}"
        );
        // senpi#9837: persistent runs as max until the real mode is built.
        assert_eq!(
            inferred.get(&L::Persistent),
            Some(&Some("max".to_string())),
            "{id}"
        );
        assert!(supports_xhigh(&model), "{id}");
        assert!(supports_max(&model), "{id}");
        assert_eq!(
            get_supported_thinking_levels(&model),
            vec![L::Low, L::Medium, L::High, L::Xhigh, L::Max, L::Persistent],
            "{id}"
        );
    }
}

#[test]
fn persistent_is_not_offered_on_subscription_or_azure_routes() {
    for provider in ["chatgpt-subscription", "azure-openai-responses"] {
        let model = builtin(provider, "gpt-6.3-astra");
        assert!(
            !get_supported_thinking_levels(&model).contains(&L::Persistent),
            "{provider}"
        );
    }
}

#[test]
fn explicit_persistent_mapping_can_disable_the_inferred_level() {
    let mut model = builtin("openai", "gpt-6.3-astra");
    model
        .thinking_level_map
        .get_or_insert_with(Default::default)
        .insert(L::Persistent, None);
    assert!(!get_supported_thinking_levels(&model).contains(&L::Persistent));
}

#[test]
fn the_gpt_6_3_astra_rows_opt_into_configuration_updates() {
    for id in ["gpt-6.3-astra", "gpt-6.3-astra-fast"] {
        assert!(
            supports_configuration_update(&builtin("openai", id)),
            "{id}"
        );
    }
}
