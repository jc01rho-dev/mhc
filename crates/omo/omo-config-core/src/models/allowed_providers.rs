//! `task.allowedProviders` matching.
//!
//! Port of `packages/omo-config-core/src/models/allowed-providers.ts`. An opt-in delegation
//! allowlist: unset keeps today's behavior; set, a task child may run only on a model whose
//! provider (the text before the first `/` of `provider/model[:level]`) is listed.

/// The setting name reported in refusals and diagnostics.
pub const ALLOWED_PROVIDERS_SETTING: &str = "task.allowedProviders";

/// The provider a `provider/model[:level]` reference routes to; empty when it names none.
pub fn model_provider(model: &str) -> &str {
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

/// The refusal a caller reports: the disallowed provider, the model and the setting, with what the
/// setting allows.
pub fn allowed_providers_refusal(model: &str, allowed: &[String]) -> String {
    let provider = model_provider(model);
    let listed = if allowed.is_empty() {
        "no provider".to_string()
    } else {
        allowed
            .iter()
            .map(|entry| format!("\"{entry}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if model.is_empty() {
        return format!(
            "This task resolved no explicit model, so {ALLOWED_PROVIDERS_SETTING} in omo.json (allowing {listed}) cannot prove its provider; the task was refused."
        );
    }
    if provider.is_empty() {
        format!(
            "Model \"{model}\" names no provider, so {ALLOWED_PROVIDERS_SETTING} in omo.json (allowing {listed}) refuses it."
        )
    } else {
        format!(
            "Provider \"{provider}\" (model \"{model}\") is not in {ALLOWED_PROVIDERS_SETTING} in omo.json (allowing {listed}); the task was refused."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(providers: &[&str]) -> Vec<String> {
        providers.iter().map(|entry| (*entry).to_string()).collect()
    }

    #[test]
    fn given_no_allowlist_nothing_is_refused() {
        assert_eq!(
            disallowed_provider("opengateway/deepseek/deepseek-v4-pro:high", None),
            None
        );
    }

    #[test]
    fn given_an_allowlist_listed_providers_and_gateway_ids_are_allowed() {
        let allowed = list(&["opencodex"]);
        assert_eq!(
            disallowed_provider("opencodex/deepseek/deepseek-v4-pro:high", Some(&allowed)),
            None
        );
    }

    #[test]
    fn given_an_allowlist_unlisted_provider_is_returned_never_the_nested_vendor() {
        let allowed = list(&["opencodex"]);
        assert_eq!(
            disallowed_provider("opengateway/deepseek/deepseek-v4-pro:high", Some(&allowed)),
            Some("opengateway".to_string())
        );
        assert_eq!(
            disallowed_provider("opencodex2/m", Some(&allowed)),
            Some("opencodex2".to_string())
        );
    }

    #[test]
    fn given_an_allowlist_a_model_naming_no_provider_is_refused() {
        let allowed = list(&["opencodex"]);
        assert_eq!(
            disallowed_provider("deepseek-v4-pro", Some(&allowed)),
            Some(String::new())
        );
        assert_eq!(
            disallowed_provider("/m", Some(&allowed)),
            Some(String::new())
        );
    }

    #[test]
    fn given_an_empty_allowlist_every_provider_is_refused() {
        let allowed = list(&[]);
        assert_eq!(
            disallowed_provider("opencodex/m", Some(&allowed)),
            Some("opencodex".to_string())
        );
    }

    #[test]
    fn refusal_names_the_provider_the_model_and_the_setting() {
        let message = allowed_providers_refusal(
            "opengateway/deepseek/deepseek-v4-pro",
            &list(&["opencodex"]),
        );
        assert!(message.contains("\"opengateway\""), "{message}");
        assert!(
            message.contains("opengateway/deepseek/deepseek-v4-pro"),
            "{message}"
        );
        assert!(message.contains(ALLOWED_PROVIDERS_SETTING), "{message}");
        assert_eq!(ALLOWED_PROVIDERS_SETTING, "task.allowedProviders");
    }
}
