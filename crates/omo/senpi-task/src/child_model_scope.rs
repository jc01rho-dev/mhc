//! `child-model-scope.ts`: delegated child model scope under `task.allowedProviders`.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use omo_config_core::{ALLOWED_PROVIDERS_SETTING, is_provider_allowed};
use serde_json::Value;

use crate::host::{HostError, parse_registry_model};
use crate::runners::in_process::child_handle::RunnerFailureKind;
use crate::runners::in_process::runner_error::RunnerError;

/// One entry of a child session's model scope, in the host's `scopedModels` shape (`{ model }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildScopedModel {
    pub model: Value,
}

impl ChildScopedModel {
    pub fn to_wire(&self) -> Value {
        serde_json::json!({ "model": self.model })
    }
}

/// The parent's live available models (`modelRegistry.getAvailable()`), as host model values.
pub trait ChildModelScopeRegistry: Send + Sync {
    fn get_available(&self) -> Vec<Value>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AvailableModels(pub Vec<Value>);

impl ChildModelScopeRegistry for AvailableModels {
    fn get_available(&self) -> Vec<Value> {
        self.0.clone()
    }
}

pub type AllowedProvidersGetter = Arc<dyn Fn() -> Option<Vec<String>> + Send + Sync>;
pub type AvailableModelsGetter = Arc<dyn Fn() -> Vec<Value> + Send + Sync>;

/// `task.allowedProviders` is set, and the parent's registry has no usable model from any listed
/// provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildModelScopeEmptyError {
    pub allowed_providers: Vec<String>,
}

impl fmt::Display for ChildModelScopeEmptyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let listed = if self.allowed_providers.is_empty() {
            "no provider".to_string()
        } else {
            self.allowed_providers
                .iter()
                .map(|provider| format!("\"{provider}\""))
                .collect::<Vec<_>>()
                .join(", ")
        };
        write!(
            formatter,
            "{ALLOWED_PROVIDERS_SETTING} in omo.json (allowing {listed}) matches no available model, so a delegated child would have no model scope; an empty scope means every model, so the task was refused."
        )
    }
}

impl std::error::Error for ChildModelScopeEmptyError {}

/// A child engine did not take the scope it was sent, so the child would pick models outside the
/// list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildModelScopeNotAppliedError {
    pub task_id: String,
    pub reason: String,
}

impl fmt::Display for ChildModelScopeNotAppliedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "task {}: its model scope from {ALLOWED_PROVIDERS_SETTING} was not applied ({}), so the child could pick a model outside the list; it was not started.",
            self.task_id, self.reason
        )
    }
}

impl std::error::Error for ChildModelScopeNotAppliedError {}

/// The model scope a delegated child starts with under `task.allowedProviders`: every model of the
/// parent's live registry that routes to a listed provider. Unset keeps the host's own scope. An
/// empty result means every model to the host, so it fails closed as `model_unavailable`.
pub fn child_model_scope(
    registry: Option<&dyn ChildModelScopeRegistry>,
    allowed: Option<&[String]>,
) -> Result<Option<Vec<ChildScopedModel>>, RunnerError> {
    let Some(allowed) = allowed else {
        return Ok(None);
    };
    let models = registry
        .map(ChildModelScopeRegistry::get_available)
        .unwrap_or_default();
    let scope: Vec<ChildScopedModel> = models
        .iter()
        .filter_map(|model| {
            let parsed = parse_registry_model(model, None)?;
            is_provider_allowed(
                &format!("{}/{}", parsed.provider, parsed.model_id),
                Some(allowed),
            )
            .then_some(ChildScopedModel {
                model: parsed.model,
            })
        })
        .collect();
    if !scope.is_empty() {
        return Ok(Some(scope));
    }
    let empty = ChildModelScopeEmptyError {
        allowed_providers: allowed.to_vec(),
    };
    let message = empty.to_string();
    Err(RunnerError::caused_by(
        RunnerFailureKind::ModelUnavailable,
        message.clone(),
        HostError {
            message: format!("ChildModelScopeEmptyError: {message}"),
        },
    ))
}

/// How a runner reaches a child engine's scope: `set_scoped_models`, then the scope its `get_state`
/// reports.
pub trait ChildModelScopePort {
    fn set(&self, models: &[ChildScopedModel]) -> Result<(), String>;
    fn read(&self) -> Result<Value, String>;
}

pub fn apply_child_model_scope(
    task_id: &str,
    scope: &[ChildScopedModel],
    port: &dyn ChildModelScopePort,
) -> Result<(), ChildModelScopeNotAppliedError> {
    let reason = match port.set(scope) {
        Ok(()) => match port.read() {
            Ok(reported) if same_models(&reported, scope) => return Ok(()),
            Ok(_) => "the child reported a different scope".to_string(),
            Err(error) => error,
        },
        Err(error) => error,
    };
    Err(ChildModelScopeNotAppliedError {
        task_id: task_id.to_string(),
        reason,
    })
}

fn model_key(model: &Value) -> String {
    let provider = model
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("undefined");
    let id = model
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("undefined");
    format!("{provider}/{id}")
}

fn scope_keys(entries: &[ChildScopedModel]) -> BTreeSet<String> {
    entries
        .iter()
        .map(|entry| model_key(&entry.model))
        .collect()
}

fn reported_keys(entries: &[Value]) -> BTreeSet<String> {
    entries
        .iter()
        .map(|entry| {
            let model = entry.get("model").cloned().unwrap_or(Value::Null);
            model_key(&model)
        })
        .collect()
}

fn same_models(reported: &Value, scope: &[ChildScopedModel]) -> bool {
    let Some(reported) = reported.as_array() else {
        return false;
    };
    if reported.len() != scope.len() {
        return false;
    }
    let held = reported_keys(reported);
    let expected = scope_keys(scope);
    held.len() == scope.len() && expected.iter().all(|key| held.contains(key))
}

/// `config.task.allowedProviders`: `None` when unset, `Some` with the trimmed provider ids when
/// set (a malformed present value is `Some(Vec::new())`, allowing nothing).
pub fn allowed_providers_from_config(config: &Value) -> Option<Vec<String>> {
    let task = config.get("task")?.as_object()?;
    let value = task.get("allowedProviders")?;
    Some(match value {
        Value::Array(entries) => entries
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    })
}
