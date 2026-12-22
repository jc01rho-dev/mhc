//! `runners/in-process/child-loader.ts`: per-request allowlist gate for in-process children (`omo#10378`).

use std::sync::Arc;

use crate::child_model_scope::AllowedProvidersGetter;
use crate::provider_request_gate::{
    CompactionCancellation, EngineRefusalProbe, ProviderRequestGateError, ProviderRequestModel,
    refuse_compaction_when_engine_cannot_enforce, refuse_unlisted_provider_request_with_probe,
};

pub type OnProviderRequest = Arc<dyn Fn() + Send + Sync>;
pub type StopCompaction = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Default)]
pub struct ChildResourceLoaderOptions {
    pub allowed_providers: Option<AllowedProvidersGetter>,
    pub engine_refuses_provider_requests: Option<EngineRefusalProbe>,
    pub stop_compaction: Option<StopCompaction>,
    pub on_provider_request: Option<OnProviderRequest>,
}

#[derive(Clone, Default)]
pub struct ChildResourceLoaderConfig {
    allowed_providers: Option<AllowedProvidersGetter>,
    engine_refuses_provider_requests: Option<EngineRefusalProbe>,
    stop_compaction: Option<StopCompaction>,
    on_provider_request: Option<OnProviderRequest>,
}

impl ChildResourceLoaderConfig {
    #[must_use]
    pub fn with_stop_compaction(mut self, stop_compaction: StopCompaction) -> Self {
        self.stop_compaction = Some(stop_compaction);
        self
    }

    pub fn has_before_provider_request_gate(&self) -> bool {
        self.allowed_providers.is_some() || self.on_provider_request.is_some()
    }

    pub fn check_before_provider_request(
        &self,
        model: Option<ProviderRequestModel<'_>>,
    ) -> Result<(), ProviderRequestGateError> {
        self.check_before_provider_request_with_abort(model, None)
    }

    pub fn check_before_provider_request_with_abort(
        &self,
        model: Option<ProviderRequestModel<'_>>,
        on_abort_turn: Option<&dyn Fn()>,
    ) -> Result<(), ProviderRequestGateError> {
        let allowed = self.allowed_providers.as_ref().and_then(|getter| getter());
        if let Err(refusal) = refuse_unlisted_provider_request_with_probe(
            model,
            allowed.as_deref(),
            on_abort_turn,
            self.engine_refuses_provider_requests.as_ref(),
        ) {
            if let Some(stop_compaction) = &self.stop_compaction {
                stop_compaction();
            }
            return Err(refusal);
        }
        if let Some(on_request) = &self.on_provider_request {
            on_request();
        }
        Ok(())
    }

    pub fn check_session_before_compact(&self) -> Option<CompactionCancellation> {
        let allowed = self.allowed_providers.as_ref().and_then(|getter| getter());
        refuse_compaction_when_engine_cannot_enforce(
            allowed.as_deref(),
            self.engine_refuses_provider_requests.as_ref(),
        )
    }
}

pub fn create_child_resource_loader(
    options: ChildResourceLoaderOptions,
) -> ChildResourceLoaderConfig {
    ChildResourceLoaderConfig {
        allowed_providers: options.allowed_providers,
        engine_refuses_provider_requests: options.engine_refuses_provider_requests,
        stop_compaction: options.stop_compaction,
        on_provider_request: options.on_provider_request,
    }
}
