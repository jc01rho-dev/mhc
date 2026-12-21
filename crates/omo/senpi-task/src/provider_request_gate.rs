//! `provider-request-gate.ts`: final-dispatch enforcement of `task.allowedProviders` (`omo#10378`, `#16403`).

use std::sync::Arc;

use omo_config_core::{allowed_providers_refusal, disallowed_provider};

use crate::host::HostError;
use crate::runners::in_process::child_handle::RunnerFailureKind;
use crate::runners::in_process::runner_error::RunnerError;

pub const PROVIDER_REQUEST_REFUSED_ERROR: &str = "ProviderRequestRefusedError";
pub const DELEGATION_REFUSED_ENGINE_CANNOT_ENFORCE_ERROR: &str =
    "DelegationRefusedEngineCannotEnforce";
pub const DELEGATION_REFUSED_ANCESTRY_UNRECORDED_ERROR: &str =
    "DelegationRefusedAncestryUnrecorded";
pub const DAG_CHILD_UNGATED_ERROR: &str = "DagChildUngated";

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "task.allowedProviders is set in omo.json, but the running senpi engine cannot refuse a provider request, so a delegated task could reach a provider outside the list. Delegated tasks are refused until senpi is upgraded to a release that includes code-yeongyu/senpi#8465, or until task.allowedProviders is removed."
)]
pub struct DelegationRefusedEngineCannotEnforce;

impl DelegationRefusedEngineCannotEnforce {
    pub const NAME: &'static str = DELEGATION_REFUSED_ENGINE_CANNOT_ENFORCE_ERROR;

    pub fn name(&self) -> &'static str {
        Self::NAME
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "task.allowedProviders is set in omo.json, and this DAG node would run as its own process without the omo extension, so nothing could hold its provider requests to the list. It is refused; run it on the task host (task.process_runner: \"host\") or remove task.allowedProviders."
)]
pub struct DagChildUngated;

impl DagChildUngated {
    pub const NAME: &'static str = DAG_CHILD_UNGATED_ERROR;

    pub fn name(&self) -> &'static str {
        Self::NAME
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderRequestGateError {
    #[error(transparent)]
    ProviderNotAllowed(#[from] ProviderRequestRefusedError),
    #[error(transparent)]
    EngineCannotEnforce(#[from] DelegationRefusedEngineCannotEnforce),
}

impl ProviderRequestGateError {
    pub fn name(&self) -> &'static str {
        match self {
            Self::ProviderNotAllowed(error) => error.name(),
            Self::EngineCannotEnforce(error) => error.name(),
        }
    }

    pub fn message(&self) -> String {
        self.to_string()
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

pub fn refuse_unlisted_provider_request_with_probe(
    model: Option<ProviderRequestModel<'_>>,
    allowed: Option<&[String]>,
    on_abort_turn: Option<&dyn Fn()>,
    engine_refuses: Option<&EngineRefusalProbe>,
) -> Result<(), ProviderRequestGateError> {
    let Some(allowed) = allowed else {
        return Ok(());
    };
    if !resolve_engine_refuses_provider_requests(engine_refuses) {
        if let Some(abort_turn) = on_abort_turn {
            abort_turn();
        }
        return Err(DelegationRefusedEngineCannotEnforce.into());
    }
    refuse_unlisted_provider_request(model, Some(allowed)).map_err(ProviderRequestGateError::from)
}

pub fn refuse_child_when_engine_cannot_enforce(
    allowed: Option<&[String]>,
    engine_refuses: Option<&EngineRefusalProbe>,
) -> Result<(), RunnerError> {
    if allowed.is_none() || resolve_engine_refuses_provider_requests(engine_refuses) {
        return Ok(());
    }
    let message = DelegationRefusedEngineCannotEnforce.to_string();
    Err(RunnerError::caused_by(
        RunnerFailureKind::ModelUnavailable,
        message.clone(),
        HostError {
            message: format!("{DELEGATION_REFUSED_ENGINE_CANNOT_ENFORCE_ERROR}: {message}"),
        },
    ))
}

/// A launch with `task.allowedProviders` set onto an engine older than senpi#8465; `detail` names
/// that engine (omo#16617).
pub fn engine_cannot_enforce_refusal(detail: &str) -> RunnerError {
    let message = format!(
        "task.allowedProviders is set in omo.json, but {detail}, so the delegated child could reach a provider outside the list. The child is not started; upgrade that senpi or remove task.allowedProviders."
    );
    RunnerError::caused_by(
        RunnerFailureKind::ModelUnavailable,
        message.clone(),
        HostError {
            message: format!("{DELEGATION_REFUSED_ENGINE_CANNOT_ENFORCE_ERROR}: {message}"),
        },
    )
}

pub fn ancestry_unrecorded_refusal(detail: &str) -> RunnerError {
    let message = format!(
        "task.allowedProviders is set in omo.json, but {detail}, so the child's provider gate could not tell it is a delegated task. The child is not started; upgrade senpi or remove task.allowedProviders."
    );
    RunnerError::caused_by(
        RunnerFailureKind::ModelUnavailable,
        message.clone(),
        HostError {
            message: format!("{DELEGATION_REFUSED_ANCESTRY_UNRECORDED_ERROR}: {message}"),
        },
    )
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

pub fn refuse_launch_outside_allowed_providers(
    model: Option<&str>,
    allowed: Option<&[String]>,
) -> Result<(), RunnerError> {
    let (Some(allowed), Some(model)) = (allowed, model) else {
        return Ok(());
    };
    if model.is_empty() || disallowed_provider(model, Some(allowed)).is_none() {
        return Ok(());
    }
    let message = allowed_providers_refusal(model, allowed);
    Err(RunnerError::caused_by(
        RunnerFailureKind::ModelUnavailable,
        message.clone(),
        HostError {
            message: format!("{PROVIDER_REQUEST_REFUSED_ERROR}: {message}"),
        },
    ))
}

pub fn refuse_ungated_dag_child(
    dag_owned: bool,
    allowed: Option<&[String]>,
) -> Result<(), RunnerError> {
    if allowed.is_none() || !dag_owned {
        return Ok(());
    }
    let message = DagChildUngated.to_string();
    Err(RunnerError::caused_by(
        RunnerFailureKind::ModelUnavailable,
        message.clone(),
        HostError {
            message: format!("{DAG_CHILD_UNGATED_ERROR}: {message}"),
        },
    ))
}
