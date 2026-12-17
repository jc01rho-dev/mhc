//! `task.allowedProviders` matching.
//!
//! Port of `packages/omo-config-core/src/models/allowed-providers.ts`. An opt-in delegation
//! allowlist: unset keeps today's behavior; set, a task child may run only on a model whose
//! provider (the text before the first `/` of `provider/model[:level]`) is listed.

/// The setting name reported in refusals and diagnostics.
pub const ALLOWED_PROVIDERS_SETTING: &str = "task.allowedProviders";

/// The provider a `provider/model[:level]` reference routes to; empty when it names none.
fn model_provider(model: &str) -> &str {
    let Some(slash) = model.find('/') else {
        return "";
    };
    if slash == 0 {
        return "";
    }
    model[..slash].trim()
}

/// The provider `model` routes to when the allowlist keeps it out (`""` for a model naming none);
/// `None` when the model is allowed.
pub fn disallowed_provider(model: &str, allowed: Option<&[String]>) -> Option<String> {
    let allowed = allowed?;
    let provider = model_provider(model);
    if !provider.is_empty() && allowed.iter().any(|entry| entry.trim() == provider) {
        None
    } else {
        Some(provider.to_string())
    }
}

pub fn is_provider_allowed(model: &str, allowed: Option<&[String]>) -> bool {
    disallowed_provider(model, allowed).is_none()
}
