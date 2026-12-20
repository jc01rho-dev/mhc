//! `provider-request-gate.ts`: final-dispatch enforcement of `task.allowedProviders` (`omo#10378`, `#16403`).

use std::sync::Arc;

use omo_config_core::{allowed_providers_refusal, disallowed_provider};

pub const PROVIDER_REQUEST_REFUSED_ERROR: &str = "ProviderRequestRefusedError";

pub type EngineRefusalProbe = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionCancellation {
    pub cancel: bool,
}

pub fn default_engine_refuses_provider_requests() -> bool {
    true
}

pub fn resolve_engine_refuses_provider_requests(
    engine_refuses: Option<&EngineRefusalProbe>,
) -> bool {
    engine_refuses.map_or_else(default_engine_refuses_provider_requests, |probe| probe())
}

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

pub fn refuse_compaction_when_engine_cannot_enforce(
    allowed: Option<&[String]>,
    engine_refuses: Option<&EngineRefusalProbe>,
) -> Option<CompactionCancellation> {
    if allowed.is_none() || resolve_engine_refuses_provider_requests(engine_refuses) {
        return None;
    }
    Some(CompactionCancellation { cancel: true })
}
