//! Rust port of the `@oh-my-opencode/senpi-task` package (SUL-1.0, internal use only).

#[cfg(test)]
mod adversarial;
pub mod agents;
pub mod category;
pub mod child_model_scope;
pub mod completion;
pub mod dag;
mod delegate_adapter;
pub mod eval_handles;
pub mod host;
pub mod isolation;
pub mod kernel_tools;
pub mod lifecycle;
pub mod manager;
pub mod model_chain;
pub mod model_chains;
pub mod model_exclusion;
pub mod pause;
pub mod platform;
pub mod progress;
pub mod provider_request_gate;
pub mod renderer_text;
pub mod run_stats;
pub mod runners;
pub mod senpi;
pub mod shared;
pub mod state;
pub mod status_line;
pub mod steering;
pub mod store;
pub mod task_summary;
pub mod team;
#[cfg(test)]
mod test_support;
pub mod tools;
pub mod workpool;

pub use delegate_adapter::DelegateFallbackEntry;
pub use isolation::OwnerProbe;
pub use isolation::{IsolationRuntime, create_isolation_runtime, isolation_backends};

pub use agents::resolve_task_agents;
pub use child_model_scope::{
    AvailableModels, ChildModelScopeEmptyError, ChildModelScopeNotAppliedError,
    ChildModelScopePort, ChildModelScopeRegistry, ChildModelScopeUnknownError, ChildScopedModel,
    allowed_providers_from_config, apply_child_model_scope, child_model_scope,
    stricter_allowed_providers,
};
pub use completion::{
    ParentModelFallback, ParentModelFallbackPhase, ParentModelFallbackReason,
    describe_parent_model_fallback,
};
pub use manager::start_admission::{
    AdmissionHeld, HELD_START_KIND, HeldStart, StartAdmission, StartAdmissionError,
    StartAdmissions, StartOutcome, admission_held_result, enter_start_admission,
};
pub use manager::task_route::{ResolveRouteGateway, TaskRoute, endpoint_host, task_route};
pub use model_exclusion::{
    AllowedProvidersRegistry, SharedAllowedProvidersRegistry, within_allowed_providers,
    within_allowed_providers_shared,
};
pub use omo_config_core::{
    ALLOWED_PROVIDERS_SETTING, allowed_providers_refusal, disallowed_provider, is_provider_allowed,
    model_provider,
};
pub use pause::admission_barrier::{
    AdmissionBarrier, AdmissionBarrierError, AdmissionCheck, AdmissionCommit, AdmissionEntry,
    AdmissionParticipant, AdmissionState, AdmissionTicket, ResumeCredential,
};
pub use pause::ports::{RunPauseOwner, RunRef, RunRefKind};
pub use provider_request_gate::{
    CompactionCancellation, DAG_CHILD_UNGATED_ERROR, DELEGATION_REFUSED_ANCESTRY_UNRECORDED_ERROR,
    DELEGATION_REFUSED_ENGINE_CANNOT_ENFORCE_ERROR, DagChildUngated,
    DelegationRefusedEngineCannotEnforce, EngineRefusalProbe, PROVIDER_REQUEST_REFUSED_ERROR,
    ProviderRequestGateError, ProviderRequestModel, ProviderRequestRefusedError,
    ancestry_unrecorded_refusal, default_engine_refuses_provider_requests,
    engine_cannot_enforce_refusal, refuse_child_when_engine_cannot_enforce,
    refuse_compaction_when_engine_cannot_enforce, refuse_launch_outside_allowed_providers,
    refuse_ungated_dag_child, refuse_unlisted_provider_request,
    refuse_unlisted_provider_request_with_probe,
};
