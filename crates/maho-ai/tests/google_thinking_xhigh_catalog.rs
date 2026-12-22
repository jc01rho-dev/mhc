//! Port of senpi packages/ai/test/google-thinking-xhigh-catalog.test.ts.
//!
//! Generation-4 Google and Vertex rows advertise `xhigh`; both adapters must accept it, sending the
//! native `XHIGH` level on the discrete path and the `high` token budget (custom overrides
//! included) on the budget path.

use crate::google_fixtures;

use google_fixtures::{context, model_with, user_text};
use maho_ai::api::google_generative_ai::stream_simple as stream_simple_google;
use maho_ai::api::google_shared::{
    resolve_google_thinking_level, to_google_thinking_level, uses_google_thinking_level,
};
use maho_ai::api::google_vertex::stream_simple as stream_simple_vertex;
use maho_ai::models::get_supported_thinking_levels;
use maho_ai::types::{
    Model, ModelThinkingLevel, ProviderRequestOptions, SimpleStreamOptions, StreamOptions,
    ThinkingBudgets, ThinkingLevel,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const ADAPTERS: [(&str, &str); 2] = [
    ("google-generative-ai", "test-google"),
    ("google-vertex", "test-vertex"),
];

const CATALOGS: [&str; 2] = ["google", "google-vertex"];

/// `syntheticModel(api, id, thinkingLevelMap)`.
fn synthetic(api: &str, id: &str, map: &[(ModelThinkingLevel, Option<&str>)]) -> Model {
    let mut model = model_with(api, "test", id);
    model.provider = format!("test-{api}");
    model.reasoning = true;
    model.thinking_level_map = Some(
        map.iter()
            .map(|(level, value)| (*level, value.map(str::to_owned)))
            .collect(),
    );
    model
}

fn thinking_level(level: ModelThinkingLevel) -> ThinkingLevel {
    match level {
        ModelThinkingLevel::Minimal => ThinkingLevel::Minimal,
        ModelThinkingLevel::Low => ThinkingLevel::Low,
        ModelThinkingLevel::Medium => ThinkingLevel::Medium,
        ModelThinkingLevel::High => ThinkingLevel::High,
        ModelThinkingLevel::Xhigh => ThinkingLevel::Xhigh,
        ModelThinkingLevel::Max => ThinkingLevel::Max,
        ModelThinkingLevel::Persistent => ThinkingLevel::Persistent,
        ModelThinkingLevel::Off => unreachable!("off is not a ThinkingLevel"),
    }
}

/// `captureThinkingConfig(...)`: build the payload, then fail the request against an unroutable
/// base URL, so the captured `thinkingConfig` is all the case observes.
async fn thinking_config(
    model: &Model,
    reasoning: ThinkingLevel,
    budgets: Option<ThinkingBudgets>,
) -> Value {
    let captured = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&captured);
    let mut model = model.clone();
    model.base_url = "http://127.0.0.1:9".into();
    let options = SimpleStreamOptions {
        stream: StreamOptions {
            request: ProviderRequestOptions {
                api_key: Some("test".into()),
                on_payload: Some(Arc::new(move |payload: &Value, _model, _metadata| {
                    *sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                        Some(payload.clone());
                    Some(payload.clone())
                })),
                ..ProviderRequestOptions::default()
            },
            ..StreamOptions::default()
        },
        reasoning: Some(reasoning),
        thinking_budgets: budgets,
        ..SimpleStreamOptions::default()
    };
    let context = context(vec![user_text("Hello")]);
    let stream = if model.api == "google-vertex" {
        stream_simple_vertex(&model, &context, Some(options))
    } else {
        stream_simple_google(&model, &context, Some(options))
    };
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
        .await
        .expect("bounded wait")
        .expect("result");
    assert!(
        result.error_message.is_some(),
        "the request must fail after the payload was captured"
    );
    let payload = captured
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    payload.expect("Google payload was not captured")["config"]["thinkingConfig"].clone()
}

fn reasoning_models(provider: &str) -> Vec<&'static Model> {
    maho_ai::models_generated::get_builtin_provider_models(provider)
        .unwrap_or_else(|error| panic!("{provider}: {error}"))
        .into_iter()
        .filter(|model| model.reasoning)
        .collect()
}

#[test]
fn both_catalogs_advertise_xhigh_on_at_least_one_reasoning_row() {
    for provider in CATALOGS {
        assert!(
            reasoning_models(provider)
                .into_iter()
                .any(|model| get_supported_thinking_levels(model)
                    .contains(&ModelThinkingLevel::Xhigh)),
            "{provider}"
        );
    }
}

#[tokio::test]
async fn accepts_every_advertised_level() {
    for provider in CATALOGS {
        for model in reasoning_models(provider) {
            for level in get_supported_thinking_levels(model) {
                if level == ModelThinkingLevel::Off {
                    continue;
                }
                let resolved = resolve_google_thinking_level(model, level)
                    .unwrap_or_else(|error| panic!("{provider}/{}: {error}", model.id));
                let config = thinking_config(model, thinking_level(level), None).await;
                if uses_google_thinking_level(model) {
                    assert_eq!(
                        config,
                        json!({
                            "includeThoughts": true,
                            "thinkingLevel": to_google_thinking_level(resolved).as_str(),
                        }),
                        "{provider}/{} {level:?}",
                        model.id
                    );
                } else {
                    assert_eq!(
                        config["includeThoughts"],
                        json!(true),
                        "{provider}/{} {level:?}",
                        model.id
                    );
                    assert!(
                        config["thinkingBudget"].is_number(),
                        "{provider}/{} {level:?}: {config}",
                        model.id
                    );
                }
            }
        }
    }
}

/// senpi#9025: a catalog refresh can add a native level model with no version in its id.
#[tokio::test]
async fn sends_discrete_levels_for_an_unversioned_model_advertising_native_xhigh() {
    for (api, _) in ADAPTERS {
        let model = synthetic(
            api,
            "named-release",
            &[
                (ModelThinkingLevel::High, Some("high")),
                (ModelThinkingLevel::Xhigh, Some("XHIGH")),
            ],
        );
        assert_eq!(
            thinking_config(&model, ThinkingLevel::Xhigh, None).await,
            json!({ "includeThoughts": true, "thinkingLevel": "XHIGH" }),
            "{api}"
        );
        assert_eq!(
            thinking_config(&model, ThinkingLevel::High, None).await,
            json!({ "includeThoughts": true, "thinkingLevel": "HIGH" }),
            "{api}"
        );
    }
}

#[tokio::test]
async fn sends_native_xhigh_for_xhigh() {
    for provider in CATALOGS {
        for model in reasoning_models(provider) {
            if !get_supported_thinking_levels(model).contains(&ModelThinkingLevel::Xhigh) {
                continue;
            }
            let config = thinking_config(model, ThinkingLevel::Xhigh, None).await;
            assert_eq!(
                config,
                json!({ "includeThoughts": true, "thinkingLevel": "XHIGH" }),
                "{provider}/{}",
                model.id
            );
        }
    }
}

#[test]
fn resolves_native_and_aliased_xhigh_and_keeps_unmapped_max_and_invalid_maps_rejected() {
    let native = synthetic("google-generative-ai", "gemini-4-neon", &[]);
    assert_eq!(
        resolve_google_thinking_level(&native, ModelThinkingLevel::Xhigh)
            .expect("native xhigh")
            .as_str(),
        "xhigh"
    );

    let uppercase = synthetic(
        "google-vertex",
        "gemini-4-neon",
        &[(ModelThinkingLevel::Xhigh, Some("XHIGH"))],
    );
    assert_eq!(
        resolve_google_thinking_level(&uppercase, ModelThinkingLevel::Xhigh)
            .expect("aliased xhigh")
            .as_str(),
        "xhigh"
    );

    let aliased = synthetic(
        "google-vertex",
        "gemini-4-neon",
        &[(ModelThinkingLevel::Xhigh, Some("high"))],
    );
    assert_eq!(
        resolve_google_thinking_level(&aliased, ModelThinkingLevel::Xhigh)
            .expect("high alias")
            .as_str(),
        "high"
    );

    assert_eq!(
        resolve_google_thinking_level(&native, ModelThinkingLevel::Max).expect_err("unmapped max"),
        "Unsupported Google thinking level mapping for test-google-generative-ai/gemini-4-neon: max -> undefined"
    );

    let invalid = synthetic(
        "google-vertex",
        "gemini-4-neon",
        &[(ModelThinkingLevel::Xhigh, Some("extreme"))],
    );
    assert_eq!(
        resolve_google_thinking_level(&invalid, ModelThinkingLevel::Xhigh)
            .expect_err("invalid mapping"),
        "Unsupported Google thinking level mapping for test-google-vertex/gemini-4-neon: xhigh -> extreme"
    );
}

#[test]
fn drops_xhigh_when_the_map_vetoes_it() {
    for (api, _) in ADAPTERS {
        let model = synthetic(api, "gemini-4-neon", &[(ModelThinkingLevel::Xhigh, None)]);
        assert!(
            !get_supported_thinking_levels(&model).contains(&ModelThinkingLevel::Xhigh),
            "{api}"
        );
    }
}

#[tokio::test]
async fn uses_the_high_token_budget_for_xhigh_on_the_budget_path() {
    for (api, _) in ADAPTERS {
        let model = synthetic(
            api,
            "gemini-2.5-pro",
            &[(ModelThinkingLevel::Xhigh, Some("xhigh"))],
        );
        assert_eq!(
            thinking_config(&model, ThinkingLevel::Xhigh, None).await["thinkingBudget"],
            json!(32768),
            "{api}"
        );
        assert_eq!(
            thinking_config(
                &model,
                ThinkingLevel::Xhigh,
                Some(ThinkingBudgets {
                    high: Some(777),
                    ..ThinkingBudgets::default()
                })
            )
            .await["thinkingBudget"],
            json!(777),
            "{api}"
        );
    }
}
