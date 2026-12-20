//! `provider-request-gate.ts`: final-dispatch enforcement of `task.allowedProviders` (`omo#10378`, `#16403`).

use omo_config_core::{allowed_providers_refusal, disallowed_provider};

/// Error class name senpi's `before_provider_request` runner rethrows instead of sending the request.
pub const PROVIDER_REQUEST_REFUSED_ERROR: &str = "ProviderRequestRefusedError";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ProviderRequestRefusedError {
    pub message: String,
}

impl ProviderRequestRefusedError {
    pub const NAME: &'static str = PROVIDER_REQUEST_REFUSED_ERROR;

    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn name(&self) -> &'static str {
        Self::NAME
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderRequestModel<'a> {
    pub provider: &'a str,
    pub id: &'a str,
}

/// Fail-closed final dispatch check for a delegated child's provider request (`omo#10378`).
pub fn refuse_unlisted_provider_request(
    model: Option<ProviderRequestModel<'_>>,
    allowed: Option<&[String]>,
) -> Result<(), ProviderRequestRefusedError> {
    let Some(allowed) = allowed else {
        return Ok(());
    };
    let selector = match model {
        Some(model) if !model.provider.is_empty() && !model.id.is_empty() => {
            format!("{}/{}", model.provider, model.id)
        }
        _ => String::new(),
    };
    if disallowed_provider(&selector, Some(allowed)).is_some() {
        return Err(ProviderRequestRefusedError::new(allowed_providers_refusal(
            &selector, allowed,
        )));
    }
    Ok(())
}
