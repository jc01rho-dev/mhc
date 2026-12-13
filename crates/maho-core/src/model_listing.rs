//! Port of senpi `packages/coding-agent/src/engine/models.ts`'s listing core (senpi#7891): the one
//! listing the CLI renderer and the exported `models.list` share.
//!
//! A listed model never carries its transport: a configured `headers` value can be a literal
//! Authorization token and a `baseUrl` can embed one, so neither leaves the engine through a listing.
//! Every listed model also says whether its provider has configured auth - the registry's available
//! set, which `set_model` accepts - and the listing can be narrowed to just those.

use std::collections::HashSet;

use maho_ai::types::Model;
use serde_json::{Value, json};

/// senpi `ModelsListInput`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelsListInput {
    /// A fuzzy filter over `<provider> <id>`.
    pub pattern: Option<String>,
    /// `true` lists only the models a session can switch to: those whose provider has configured auth.
    pub available_only: bool,
}

/// One listed model without its transport.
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
    /// The listing record: the fields the contract's `engine.models.list` answer names, plus `available`.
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
    /// How many models the provider catalog has before the pattern is applied.
    pub available: usize,
    pub models: Vec<ListedModel>,
}

/// `modelKey`: the provider/id pair two listings compare.
fn model_key(model: &Model) -> (String, String) {
    (model.provider.clone(), model.id.clone())
}

/// senpi `listModelsOf`: `all` is the catalog the listing shows, and `credentialed` the registry's
/// available set. Ordering here is by provider then id, so the shared core is deterministic; a caller
/// that renders a table re-sorts with its own collator.
pub fn list_models_of(
    all: Vec<Model>,
    credentialed: &[Model],
    input: &ModelsListInput,
) -> ModelListing {
    // Membership, not a scan: the catalog and the available set are compared per model.
    let credentialed: HashSet<(String, String)> = credentialed.iter().map(model_key).collect();
    let has_auth = |model: &Model| credentialed.contains(&model_key(model));
    // References, not copies: the catalog is walked twice (filter, then render) without cloning it.
    let mut scoped: Vec<&Model> = all
        .iter()
        .filter(|model| !input.available_only || has_auth(model))
        .collect();
    if let Some(pattern) = input
        .pattern
        .as_deref()
        .filter(|pattern| !pattern.is_empty())
    {
        scoped = maho_tui::fuzzy::fuzzy_filter(&scoped, pattern, |model| {
            format!("{} {}", model.provider, model.id)
        });
    }
    scoped.sort_by(|left, right| {
        left.provider
            .cmp(&right.provider)
            .then_with(|| left.id.cmp(&right.id))
    });
    ModelListing {
        load_error: None,
        available: all.len(),
        models: scoped
            .into_iter()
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

    fn model(provider: &str, id: &str) -> Model {
        let mut model = maho_ai::providers::all::get_builtin_models("openai")
            .into_iter()
            .next()
            .expect("builtin model");
        model.provider = provider.to_owned();
        model.id = id.to_owned();
        model.name = id.to_owned();
        model
    }

    fn shown(listing: &ModelListing) -> Vec<String> {
        listing
            .models
            .iter()
            .map(|model| format!("{}/{}:{}", model.provider, model.id, model.available))
            .collect()
    }

    /// senpi test `engine-functions.test.ts` (senpi#7891): each model says whether its provider has
    /// auth, and `available_only` narrows the listing to those, while the count stays the whole catalog.
    #[test]
    fn each_model_says_whether_its_provider_has_auth() {
        let all = vec![model("zeta", "b"), model("alpha", "a"), model("alpha", "c")];
        let credentialed = [model("alpha", "c"), model("zeta", "b")];

        let every = list_models_of(all.clone(), &credentialed, &ModelsListInput::default());
        let narrowed = list_models_of(
            all,
            &credentialed,
            &ModelsListInput {
                pattern: None,
                available_only: true,
            },
        );

        assert_eq!(
            shown(&every),
            ["alpha/a:false", "alpha/c:true", "zeta/b:true"]
        );
        assert_eq!(shown(&narrowed), ["alpha/c:true", "zeta/b:true"]);
        assert_eq!(narrowed.available, 3, "the count is the whole catalog");
    }

    #[test]
    fn the_pattern_applies_after_the_availability_filter() {
        let all = vec![model("alpha", "a"), model("alpha", "c")];
        let credentialed = [model("alpha", "c")];
        let listing = list_models_of(
            all,
            &credentialed,
            &ModelsListInput {
                pattern: Some("alpha".to_owned()),
                available_only: true,
            },
        );
        assert_eq!(shown(&listing), ["alpha/c:true"]);
    }

    #[test]
    fn the_record_carries_the_contract_fields_and_availability() {
        let record = ListedModel {
            provider: "alpha".to_owned(),
            id: "c".to_owned(),
            context_window: 200_000,
            max_tokens: 8_000,
            reasoning: true,
            images: true,
            available: true,
        }
        .to_json();
        assert_eq!(
            record,
            json!({
                "provider": "alpha",
                "model": "c",
                "context": 200_000,
                "max_out": 8_000,
                "thinking": true,
                "images": true,
                "available": true,
            })
        );
    }
}
