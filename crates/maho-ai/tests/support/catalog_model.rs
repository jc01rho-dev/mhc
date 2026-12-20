//! Port of senpi `packages/ai/test/catalog-model.ts` (senpi#2584).
//!
//! The daily catalog refresh retires vendor ids, so a test that needs "a model of provider X with
//! property Y" picks it here instead of naming an id; deprecated rows are skipped because they are on
//! their way out. Candidates are ordered by id, so the pick is stable for one catalog.

use maho_ai::types::Model;

/// `catalogModel(provider, api, matches, need)`: the first current built-in model of `provider`
/// served on `api` that satisfies `matches`. `need` names the requested properties in the failure.
pub fn catalog_model_where(
    provider: &str,
    api: &str,
    matches: impl Fn(&Model) -> bool,
    need: &str,
) -> Model {
    maho_ai::models_generated::get_builtin_provider_models(provider)
        .unwrap_or_else(|error| panic!("{provider}: {error}"))
        .into_iter()
        .filter(|model| model.api == api && model.deprecated != Some(true) && matches(model))
        .min_by(|a, b| a.id.cmp(&b.id))
        .cloned()
        .unwrap_or_else(|| panic!("the {provider} catalog has no current {api} model with {need}"))
}
