//! `runners/in-process/child-loader.ts`: per-request allowlist gate for in-process children (`omo#10378`).

use std::sync::Arc;

use crate::child_model_scope::AllowedProvidersGetter;
use crate::provider_request_gate::{
    ProviderRequestModel, ProviderRequestRefusedError, refuse_unlisted_provider_request,
};

pub type OnProviderRequest = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Default)]
pub struct ChildResourceLoaderOptions {
    pub allowed_providers: Option<AllowedProvidersGetter>,
    pub on_provider_request: Option<OnProviderRequest>,
}

#[derive(Clone, Default)]
pub struct ChildResourceLoaderConfig {
    allowed_providers: Option<AllowedProvidersGetter>,
    on_provider_request: Option<OnProviderRequest>,
}

impl ChildResourceLoaderConfig {
    pub fn has_before_provider_request_gate(&self) -> bool {
        self.allowed_providers.is_some() || self.on_provider_request.is_some()
    }

    pub fn check_before_provider_request(
        &self,
        model: Option<ProviderRequestModel<'_>>,
    ) -> Result<(), ProviderRequestRefusedError> {
        let allowed = self.allowed_providers.as_ref().and_then(|getter| getter());
        refuse_unlisted_provider_request(model, allowed.as_deref())?;
        if let Some(on_request) = &self.on_provider_request {
            on_request();
        }
        Ok(())
    }
}

pub fn create_child_resource_loader(
    options: ChildResourceLoaderOptions,
) -> ChildResourceLoaderConfig {
    ChildResourceLoaderConfig {
        allowed_providers: options.allowed_providers,
        on_provider_request: options.on_provider_request,
    }
}
