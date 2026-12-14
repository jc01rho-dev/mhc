//! Port of senpi `packages/coding-agent/src/engine/models.ts`'s listing core (senpi#7891, ledger row 76):
//! the one listing the CLI renderer and the exported `engine.models.list` share.
//!
//! A listed model never carries its transport: a configured `headers` value can be a literal Authorization
//! token and a `baseUrl` can embed one, so neither leaves the engine through a listing. Every listed model
//! also says whether its provider has configured auth - the registry's available set, the models
//! `set_model` accepts - and a caller can ask for only those.

use maho_ai::types::Model;
use serde_json::{Value, json};

use crate::model_registry::ModelRegistry;

/// senpi `ModelsListInput`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelsListInput {
    /// A fuzzy filter over `<provider> <id>`.
    pub pattern: Option<String>,
    /// `true` lists only the models a session can switch to: those whose provider has configured auth.
    pub available_only: bool,
}

/// One listed model without its transport.
///
/// `available` here is per model (its provider has configured auth). The listing's own
/// [`ModelListing::catalog_size`] is a count and is deliberately not called `available`: senpi's own
/// `ModelListing.available` is that count while `ListedModel.available` is this flag, so the two names
/// collide across the two types and a reader of either would take the wrong one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedModel {
    pub provider: String,
    pub id: String,
    pub context_window: u64,
    pub max_tokens: u64,
    pub reasoning: bool,
    pub images: bool,
    /// Its provider has configured auth (`ModelRegistry::get_available`, the set `set_model` accepts).
    pub available: bool,
}

impl ListedModel {
    /// The listing record the contract's `engine.models.list` answer carries, including `available`. It
    /// never names `headers` or `baseUrl`: either can hold a credential.
    pub fn to_json(&self) -> Value {
        json!({
            "provider": self.provider,
            "model": self.id,
            "context": self.context_window,
            "max_out": self.max_tokens,
            "thinking": self.reasoning,
            "images": self.images,
            "available": self.available,
        })
    }
}

/// senpi `ModelListing`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelListing {
    /// The models.json load error, when the file could not be read; the listing still answers.
    pub load_error: Option<String>,
    /// How many models the catalog holds before the pattern and the availability filter apply.
    ///
    /// Renamed from senpi's `available` so it cannot be mistaken for [`ListedModel::available`], which is
    /// a per-model auth flag rather than a count.
    pub catalog_size: usize,
    pub models: Vec<ListedModel>,
}

/// `modelKey`: the provider/id pair two listings compare.
fn model_key(model: &Model) -> (String, String) {
    (model.provider.clone(), model.id.clone())
}

/// senpi `listModelsOf`: the catalog (`getModels()`) and the registry's available set (`getAvailable()`,
/// what `set_model` accepts). Ordering is by provider then id, so two callers always see one order.
pub fn list_models_of(registry: &ModelRegistry, input: &ModelsListInput) -> ModelListing {
    let load_error = registry.get_error();
    let all = registry.get_all();
    let credentialed: std::collections::HashSet<(String, String)> =
        registry.get_available().iter().map(model_key).collect();
    let has_auth = |model: &Model| credentialed.contains(&model_key(model));
    let scoped: Vec<Model> = all
        .iter()
        .filter(|model| !input.available_only || has_auth(model))
        .cloned()
        .collect();
    let matching = match input
        .pattern
        .as_deref()
        .filter(|pattern| !pattern.is_empty())
    {
        Some(pattern) => maho_tui::fuzzy::fuzzy_filter(&scoped, pattern, |model| {
            format!("{} {}", model.provider, model.id)
        }),
        None => scoped,
    };
    let mut models: Vec<Model> = matching;
    models.sort_by(|left, right| {
        left.provider
            .cmp(&right.provider)
            .then_with(|| left.id.cmp(&right.id))
    });
    ModelListing {
        load_error,
        catalog_size: all.len(),
        models: models
            .iter()
            .map(|model| ListedModel {
                provider: model.provider.clone(),
                id: model.id.clone(),
                context_window: model.context_window,
                max_tokens: model.max_tokens,
                reasoning: model.reasoning,
                images: model.input.contains(&maho_ai::types::InputModality::Image),
                available: has_auth(model),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str) -> Model {
        let mut model = maho_ai::providers::all::get_builtin_models("openai")
            .into_iter()
            .next()
            .expect("a builtin openai model");
        model.id = id.to_owned();
        model.name = id.to_owned();
        model
    }

    /// The listing's record is the contract's `engine.models.list` row plus `available`, and never the
    /// transport: `headers` and `baseUrl` can each hold a credential (senpi#7891).
    /// The registry-driven half lives in `crates/maho-cli/tests/list_models.rs`, which can build one.
    #[test]
    fn a_listed_record_carries_the_contract_fields_and_never_the_transport() {
        let mut source = model("a");
        source.base_url = "https://user:token@example.test".into();
        source.headers = Some([("Authorization".to_owned(), "Bearer t".to_owned())].into());
        let record = ListedModel {
            provider: source.provider.clone(),
            id: source.id.clone(),
            context_window: source.context_window,
            max_tokens: source.max_tokens,
            reasoning: source.reasoning,
            images: true,
            available: false,
        }
        .to_json();
        assert_eq!(
            record,
            json!({
                "provider": source.provider,
                "model": "a",
                "context": source.context_window,
                "max_out": source.max_tokens,
                "thinking": source.reasoning,
                "images": true,
                "available": false,
            })
        );
        assert!(!record.to_string().contains("Bearer t"), "{record}");
        assert!(record.get("baseUrl").is_none() && record.get("headers").is_none());
    }

    /// The two very different things senpi spells `available` stay distinguishable: the listing's is a
    /// catalog count, a model's is an auth flag.
    #[test]
    fn the_catalog_count_and_a_models_auth_flag_are_different_types() {
        let listing = ModelListing {
            load_error: None,
            catalog_size: 3,
            models: vec![ListedModel {
                provider: "p".into(),
                id: "m".into(),
                context_window: 1,
                max_tokens: 1,
                reasoning: false,
                images: false,
                available: false,
            }],
        };
        assert_eq!(listing.catalog_size, 3, "a count over the whole catalog");
        assert!(!listing.models[0].available, "one model's auth flag");
        assert_eq!(listing.models[0].to_json()["available"], json!(false));
    }
}
