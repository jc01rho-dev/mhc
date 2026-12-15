//! senpi cli/list-models.ts `listModels` / `formatTokenCount`.
use maho_cli::cli::list_models::{format_token_count, list_models};

fn registry_with(
    models: &[(&str, bool)],
) -> (tempfile::TempDir, maho_core::model_registry::ModelRegistry) {
    let dir = tempfile::tempdir().expect("isolated model runtime");
    let mut runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(dir.path().join("models.json")),
            auth_path: Some(dir.path().join("auth.json")),
            providers: Some(Vec::new()),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    if !models.is_empty() {
        let provider = maho_ai::providers::faux::faux_provider(
            maho_ai::providers::faux::RegisterFauxProviderOptions {
                models: Some(
                    models
                        .iter()
                        .map(
                            |(id, reasoning)| maho_ai::providers::faux::FauxModelDefinition {
                                id: (*id).to_owned(),
                                reasoning: Some(*reasoning),
                                ..Default::default()
                            },
                        )
                        .collect(),
                ),
                ..Default::default()
            },
        )
        .expect("valid faux provider");
        runtime.register_native_provider(provider.provider.clone());
        runtime
            .register_provider(
                "faux",
                maho_core::provider_composer::ProviderConfigInput {
                    config: maho_core::model_config_schema::ModelsJsonProvider {
                        api_key: Some("fixture-key".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .expect("configured provider");
    }
    (dir, maho_core::model_registry::ModelRegistry::new(runtime))
}

#[test]
fn token_counts_render_whole_and_fractional_units() {
    assert_eq!(format_token_count(999), "999");
    assert_eq!(format_token_count(200_000), "200K");
    assert_eq!(format_token_count(1_500), "1.5K");
    assert_eq!(format_token_count(1_000_000), "1M");
    assert_eq!(format_token_count(1_250_000), "1.3M");
    assert_eq!(format_token_count(1_150_000), "1.1M");
    assert_eq!(format_token_count(2_750), "2.8K");
}

#[test]
fn an_empty_catalog_answers_the_guidance_even_with_a_search() {
    let (_dir, registry) = registry_with(&[]);
    assert!(registry.get_all().is_empty(), "no providers registered");
    let guidance = maho_core::auth_guidance::format_no_models_available_message();
    assert_eq!(list_models(&registry, None), guidance);
    assert_eq!(list_models(&registry, Some("gpt")), guidance);
}

#[test]
fn a_search_without_matches_names_the_pattern_and_matches_sort_by_provider_then_id() {
    let (_dir, registry) = registry_with(&[("qa-zeta", true), ("qa-alpha", false)]);
    assert_eq!(
        list_models(&registry, Some("zzzz-no-such-model-qqqq")),
        "No models matching \"zzzz-no-such-model-qqqq\""
    );
    let table = list_models(&registry, Some("faux qa"));
    let lines: Vec<&str> = table.lines().collect();
    assert!(lines[0].starts_with("provider"), "{table}");
    let alpha = lines
        .iter()
        .position(|line| line.contains("qa-alpha"))
        .expect("qa-alpha row");
    let zeta = lines
        .iter()
        .position(|line| line.contains("qa-zeta"))
        .expect("qa-zeta row");
    assert!(alpha < zeta, "{table}");
    assert!(
        lines[zeta].split_whitespace().any(|cell| cell == "yes"),
        "reasoning column: {table}"
    );
}

/// senpi test `engine-functions.test.ts` "flags each model with whether its provider has auth, and lists
/// only those when asked" (senpi#7891, ledger row 76): every record carries `available`, `available_only`
/// narrows the listing to the models `set_model` accepts, and the listing's catalog count stays the
/// catalog size.
#[test]
fn every_listing_marks_availability_from_the_registry_and_available_only_narrows_it() {
    let (_dir, registry) = registry_with(&[("qa-a", false), ("qa-b", true)]);
    let every = maho_core::model_listing::list_models_of(
        &registry,
        &maho_core::model_listing::ModelsListInput::default(),
    );
    let credentialed = maho_core::model_listing::list_models_of(
        &registry,
        &maho_core::model_listing::ModelsListInput {
            pattern: None,
            available_only: true,
        },
    );
    let shown = |listing: &maho_core::model_listing::ModelListing| {
        listing
            .models
            .iter()
            .map(|model| format!("{}/{}:{}", model.provider, model.id, model.available))
            .collect::<Vec<_>>()
    };
    assert_eq!(shown(&every), ["faux/qa-a:true", "faux/qa-b:true"]);
    assert_eq!(
        shown(&credentialed),
        shown(&every),
        "the configured provider's whole catalog is available"
    );
    assert_eq!(
        credentialed.catalog_size, 2,
        "the count is the catalog size"
    );
    assert_eq!(
        every.models[0].to_json()["available"],
        serde_json::json!(true),
        "the record says so in the answer's own field"
    );
}

/// The listing is only as good as the registry: a provider with no auth contributes rows that say
/// `available: false`, and `available_only` drops exactly those.
#[test]
fn an_unconfigured_provider_is_listed_as_unavailable_and_dropped_by_available_only() {
    let dir = tempfile::tempdir().expect("isolated model runtime");
    let mut runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(dir.path().join("models.json")),
            auth_path: Some(dir.path().join("auth.json")),
            providers: Some(Vec::new()),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let provider = maho_ai::providers::faux::faux_provider(
        maho_ai::providers::faux::RegisterFauxProviderOptions {
            models: Some(vec![maho_ai::providers::faux::FauxModelDefinition {
                id: "qa-unconfigured".into(),
                ..Default::default()
            }]),
            ..Default::default()
        },
    )
    .expect("valid faux provider");
    runtime.register_native_provider(provider.provider.clone());
    let registry = maho_core::model_registry::ModelRegistry::new(runtime);

    let every = maho_core::model_listing::list_models_of(
        &registry,
        &maho_core::model_listing::ModelsListInput::default(),
    );
    let credentialed = maho_core::model_listing::list_models_of(
        &registry,
        &maho_core::model_listing::ModelsListInput {
            pattern: None,
            available_only: true,
        },
    );
    assert_eq!(every.models.len(), 1);
    assert!(
        !every.models[0].available,
        "a provider with no auth is not available"
    );
    assert!(credentialed.models.is_empty(), "{credentialed:?}");
    assert_eq!(
        credentialed.catalog_size, 1,
        "the listing's count is still the catalog size"
    );
    // The table names the unconfigured row rather than the guidance: the catalog is not empty.
    assert_eq!(list_models(&registry, None).lines().count(), 2);
}

/// senpi#7891 (ledger row 76): a registry holding both a configured provider and an unconfigured
/// provider marks `available` per model from the registry's available set, emits the 7 closed
/// `engine.models.list` contract fields without `catalog_size`/`headers`/`baseUrl`, and drops only
/// the unconfigured model when `available_only` is requested while keeping `catalog_size` intact.
#[test]
fn mixed_providers_produce_contract_shaped_rows_and_available_only_filters_unconfigured() {
    let dir = tempfile::tempdir().expect("isolated model runtime");
    let mut runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(dir.path().join("models.json")),
            auth_path: Some(dir.path().join("auth.json")),
            providers: Some(Vec::new()),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let configured = maho_ai::providers::faux::faux_provider(
        maho_ai::providers::faux::RegisterFauxProviderOptions {
            provider: Some("faux-authed".into()),
            models: Some(vec![maho_ai::providers::faux::FauxModelDefinition {
                id: "qa-ready".into(),
                reasoning: Some(true),
                ..Default::default()
            }]),
            ..Default::default()
        },
    )
    .expect("valid authed faux provider");
    let unconfigured = maho_ai::providers::faux::faux_provider(
        maho_ai::providers::faux::RegisterFauxProviderOptions {
            provider: Some("faux-noauth".into()),
            models: Some(vec![maho_ai::providers::faux::FauxModelDefinition {
                id: "qa-unauthed".into(),
                ..Default::default()
            }]),
            ..Default::default()
        },
    )
    .expect("valid unauthed faux provider");
    runtime.register_native_provider(configured.provider.clone());
    runtime.register_native_provider(unconfigured.provider.clone());
    runtime
        .register_provider(
            "faux-authed",
            maho_core::provider_composer::ProviderConfigInput {
                config: maho_core::model_config_schema::ModelsJsonProvider {
                    api_key: Some("fixture-key".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("configured provider");
    let registry = maho_core::model_registry::ModelRegistry::new(runtime);

    let every = maho_core::model_listing::list_models_of(
        &registry,
        &maho_core::model_listing::ModelsListInput::default(),
    );
    assert_eq!(every.catalog_size, 2);
    assert_eq!(every.models.len(), 2);
    assert_eq!(every.models[0].provider, "faux-authed");
    assert!(every.models[0].available);
    assert_eq!(every.models[1].provider, "faux-noauth");
    assert!(!every.models[1].available);
    for row in every
        .models
        .iter()
        .map(maho_core::model_listing::ListedModel::to_json)
    {
        let obj = row.as_object().expect("contract row object");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "available",
                "context",
                "images",
                "max_out",
                "model",
                "provider",
                "thinking",
            ]
        );
    }

    let available_only = maho_core::model_listing::list_models_of(
        &registry,
        &maho_core::model_listing::ModelsListInput {
            pattern: None,
            available_only: true,
        },
    );
    assert_eq!(available_only.catalog_size, 2);
    assert_eq!(available_only.models.len(), 1);
    assert_eq!(available_only.models[0].provider, "faux-authed");
    assert_eq!(
        available_only.models[0].to_json()["available"],
        serde_json::json!(true)
    );
}
