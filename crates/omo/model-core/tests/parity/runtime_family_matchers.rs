use std::collections::BTreeSet;

use model_core::AGENT_MODEL_REQUIREMENTS;
use model_core::ModelResolutionProvenance;
use model_core::ModelResolutionRequest;
use model_core::PipelineModelResolutionResult;
use model_core::ResolutionConstraints;
use model_core::ResolutionIntent;
use model_core::ResolutionPolicy;
use model_core::latest_models::LATEST_MODEL_BY_FAMILY;
use model_core::newest_family_model_on_provider;
use model_core::resolve_model_pipeline;

use crate::support::entry;
use crate::support::set;

fn resolve_sisyphus(
    available: &[&str],
    connected: Option<&[&str]>,
) -> Option<PipelineModelResolutionResult> {
    resolve_model_pipeline(&ModelResolutionRequest {
        constraints: ResolutionConstraints {
            available_models: set(available),
            connected_providers: connected.map(crate::support::strings),
        },
        policy: ResolutionPolicy {
            fallback_chain: Some(AGENT_MODEL_REQUIREMENTS["sisyphus"].fallback_chain.clone()),
            ..Default::default()
        },
        ..Default::default()
    })
}

#[test]
fn fallback_selects_the_newest_available_ga_and_preserves_its_variant() {
    for available in [
        &["anthropic/claude-opus-5-5", "anthropic/claude-opus-5-6"][..],
        &["anthropic/claude-opus-5-6"][..],
    ] {
        let result = resolve_sisyphus(available, Some(&["anthropic"])).expect("resolved");
        assert_eq!(result.model, "anthropic/claude-opus-5-6");
        assert_eq!(result.variant.as_deref(), Some("max"));
        assert_eq!(
            result.provenance,
            ModelResolutionProvenance::ProviderFallback
        );
    }
}

#[test]
fn cold_registry_uses_the_shipped_literal() {
    let result = resolve_sisyphus(&[], Some(&["anthropic"])).expect("resolved");
    assert_eq!(result.model, "anthropic/claude-opus-5-6");
}

#[test]
fn opus_lead_is_5_6_with_5_5_directly_behind() {
    let chain = &AGENT_MODEL_REQUIREMENTS["sisyphus"].fallback_chain;
    assert_eq!(chain[0].model, "claude-opus-5-6");
    assert_eq!(chain[0].variant.as_deref(), Some("max"));
    assert_eq!(chain[1].model, "claude-opus-5-5");
    assert_eq!(chain[1].variant.as_deref(), Some("max"));
}

#[test]
fn preview_beta_and_dated_ids_do_not_replace_the_ga_model() {
    let result = resolve_sisyphus(
        &[
            "anthropic/claude-opus-5-5",
            "anthropic/claude-opus-6-preview",
            "anthropic/claude-opus-6-0-beta",
            "anthropic/claude-opus-6-20270101",
        ],
        Some(&["anthropic"]),
    )
    .expect("resolved");
    assert_eq!(result.model, "anthropic/claude-opus-5-5");
}

#[test]
fn explicitly_configured_model_wins_over_newer_family_member() {
    let result = resolve_model_pipeline(&ModelResolutionRequest {
        intent: ResolutionIntent {
            user_model: Some("anthropic/claude-opus-4-6".to_string()),
            ..Default::default()
        },
        constraints: ResolutionConstraints {
            available_models: set(&["anthropic/claude-opus-5-6"]),
            ..Default::default()
        },
        policy: ResolutionPolicy {
            fallback_chain: Some(AGENT_MODEL_REQUIREMENTS["sisyphus"].fallback_chain.clone()),
            ..Default::default()
        },
    })
    .expect("resolved");
    assert_eq!(result.model, "anthropic/claude-opus-4-6");
    assert_eq!(result.provenance, ModelResolutionProvenance::Override);
}

#[test]
fn older_models_do_not_satisfy_the_latest_family_rung() {
    assert_eq!(resolve_sisyphus(&["anthropic/claude-opus-5-1"], None), None);
}

#[test]
fn each_latest_literal_matches_its_own_family_except_the_pinned_kimi() {
    for (family, model) in LATEST_MODEL_BY_FAMILY {
        let qualified = format!("provider/{model}");
        let available = set(&[qualified.as_str()]);
        let selected = newest_family_model_on_provider(model, "provider", &available);
        let expected = (*family != "kimiK3").then_some(qualified);
        assert_eq!(selected, expected, "{family}");
    }
}

#[test]
fn pinned_older_rung_stays_literal_when_newer_models_are_available() {
    let result = resolve_model_pipeline(&ModelResolutionRequest {
        constraints: ResolutionConstraints {
            available_models: set(&["openai/gpt-5.6-sol", "openai/gpt-6.3-sol"]),
            ..Default::default()
        },
        policy: ResolutionPolicy {
            fallback_chain: Some(vec![entry(&["openai"], "gpt-5.6-sol", None)]),
            ..Default::default()
        },
        ..Default::default()
    })
    .expect("resolved");
    assert_eq!(result.model, "openai/gpt-5.6-sol");
}

#[test]
fn family_versions_sort_numerically_and_never_cross_providers() {
    let available = set(&[
        "anthropic/claude-opus-5-9",
        "anthropic/claude-opus-5-10",
        "other/claude-opus-9-0",
    ]);
    assert_eq!(
        newest_family_model_on_provider("claude-opus-5-6", "anthropic", &available).as_deref(),
        Some("anthropic/claude-opus-5-10")
    );
}

#[test]
fn family_selection_accepts_a_btree_set_from_external_callers() {
    let available = BTreeSet::from([
        "anthropic/claude-opus-5-6".to_string(),
        "anthropic/claude-opus-5-7".to_string(),
    ]);
    assert_eq!(
        newest_family_model_on_provider("claude-opus-5-6", "anthropic", &available).as_deref(),
        Some("anthropic/claude-opus-5-7")
    );
}
