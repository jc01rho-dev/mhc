//! `child-model-scope.ts`: delegated child model scope under `task.allowedProviders`.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use omo_config_core::{ALLOWED_PROVIDERS_SETTING, disallowed_provider, is_provider_allowed};
use serde_json::Value;

use crate::host::{HostError, parse_registry_model};
use crate::runners::in_process::child_handle::RunnerFailureKind;
use crate::runners::in_process::runner_error::RunnerError;
use crate::runners::types::RpcRunnerSpec;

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

/// `task.allowedProviders` is set, but the parent session provides no available-models source,
/// so a delegated child's model scope cannot be computed (mhc c97d1b05de).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildModelScopeUnknownError {
    pub allowed_providers: Vec<String>,
}

impl fmt::Display for ChildModelScopeUnknownError {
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
            "{ALLOWED_PROVIDERS_SETTING} in omo.json (allowing {listed}) scopes a delegated child to the models available to the session that starts it, but this session has no way to list them, so the child's model scope cannot be computed; an empty scope means every model, so the task was refused."
        )
    }
}

impl std::error::Error for ChildModelScopeUnknownError {}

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
    let Some(registry) = registry else {
        return Err(unknown_scope_error(allowed));
    };
    let models = registry.get_available();
    // One entry per `(provider, id)`: the readback compares the child's scope as a set.
    let mut seen = BTreeSet::new();
    let scope: Vec<ChildScopedModel> = models
        .iter()
        .filter_map(|model| {
            let parsed = parse_registry_model(model, None)?;
            (is_provider_allowed(
                &format!("{}/{}", parsed.provider, parsed.model_id),
                Some(allowed),
            ) && seen.insert((parsed.provider, parsed.model_id)))
            .then_some(ChildScopedModel {
                model: parsed.model,
            })
        })
        .collect();
    if !scope.is_empty() {
        return Ok(Some(scope));
    }
    Err(empty_scope_error(allowed))
}

fn empty_scope_error(allowed: &[String]) -> RunnerError {
    let empty = ChildModelScopeEmptyError {
        allowed_providers: allowed.to_vec(),
    };
    let message = empty.to_string();
    RunnerError::caused_by(
        RunnerFailureKind::ModelUnavailable,
        message.clone(),
        HostError {
            message: format!("ChildModelScopeEmptyError: {message}"),
        },
    )
}

fn unknown_scope_error(allowed: &[String]) -> RunnerError {
    let unknown = ChildModelScopeUnknownError {
        allowed_providers: allowed.to_vec(),
    };
    let message = unknown.to_string();
    RunnerError::caused_by(
        RunnerFailureKind::ModelUnavailable,
        message.clone(),
        HostError {
            message: format!("ChildModelScopeUnknownError: {message}"),
        },
    )
}

/// A child's fixed model under `task.allowedProviders` (omo#16403): one routing to an unlisted
/// provider refuses the child as `model_unavailable` instead of running it.
pub fn refuse_unlisted_child_model(
    task_id: &str,
    model: Option<&str>,
    allowed: Option<&[String]>,
) -> Result<(), RunnerError> {
    let Some(model) = model else {
        return Ok(());
    };
    let Some(provider) = disallowed_provider(model, allowed) else {
        return Ok(());
    };
    let message = format!(
        "task {task_id}: model {model} routes to provider \"{provider}\", which {ALLOWED_PROVIDERS_SETTING} in omo.json does not list, so the child was not started."
    );
    Err(RunnerError::caused_by(
        RunnerFailureKind::ModelUnavailable,
        message.clone(),
        HostError {
            message: format!("DelegationRefusedProviderNotAllowed: {message}"),
        },
    ))
}

/// `task.allowedProviders` over a process or host child's launch spec: a carried empty scope is
/// refused (to the host it means every model), and with the list set the fixed model must route to
/// a listed provider, unlisted fallbacks are dropped, and an unscoped child gets its scope from
/// `available`.
pub fn scope_rpc_spec(
    spec: &mut RpcRunnerSpec,
    allowed: Option<&[String]>,
    available: impl FnOnce() -> Vec<Value>,
) -> Result<(), RunnerError> {
    if spec.scoped_models.as_ref().is_some_and(Vec::is_empty) {
        return Err(empty_scope_error(allowed.unwrap_or_default()));
    }
    let Some(allowed) = allowed else {
        return Ok(());
    };
    refuse_unlisted_child_model(&spec.task_id, spec.model.as_deref(), Some(allowed))?;
    if let Some(chain) = spec.fallback_models.as_mut() {
        chain.retain(|selector| is_provider_allowed(selector, Some(allowed)));
    }
    if spec.scoped_models.is_none() {
        spec.scoped_models = child_model_scope(Some(&AvailableModels(available())), Some(allowed))?;
    }
    Ok(())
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
    if scope.is_empty() {
        // An empty scope means every model to the child, so it is never sent.
        return Err(ChildModelScopeNotAppliedError {
            task_id: task_id.to_string(),
            reason: "the scope is empty".to_string(),
        });
    }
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

/// A model value's `(provider, id)`; `None` when either is missing, not a string, or empty.
fn model_identity(model: &Value) -> Option<(&str, &str)> {
    let provider = model.get("provider")?.as_str()?;
    let id = model.get("id")?.as_str()?;
    (!provider.is_empty() && !id.is_empty()).then_some((provider, id))
}

fn same_models(reported: &Value, scope: &[ChildScopedModel]) -> bool {
    let Some(reported) = reported.as_array() else {
        return false;
    };
    let Some(expected) = scope
        .iter()
        .map(|entry| model_identity(&entry.model))
        .collect::<Option<BTreeSet<_>>>()
    else {
        return false;
    };
    let Some(held) = reported
        .iter()
        .map(|entry| entry.get("model").and_then(model_identity))
        .collect::<Option<BTreeSet<_>>>()
    else {
        return false;
    };
    !expected.is_empty() && reported.len() == held.len() && held == expected
}

/// `config.task.allowedProviders`: `None` when unset, `Some` with the trimmed provider ids when
/// set (a malformed present value, or any entry that is not a non-blank string, is
/// `Some(Vec::new())`, allowing nothing).
pub fn allowed_providers_from_config(config: &Value) -> Option<Vec<String>> {
    let task = config.get("task")?.as_object()?;
    let value = task.get("allowedProviders")?;
    let Value::Array(entries) = value else {
        return Some(Vec::new());
    };
    Some(
        entries
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .map(str::trim)
                    .filter(|provider| !provider.is_empty())
                    .map(str::to_string)
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default(),
    )
}

/// The stricter of the list a session started with and the one it reads now (omo:544c3915b2):
/// both set -> the intersection; only one set -> that one; neither -> `None`.
pub fn stricter_allowed_providers(
    kept: Option<Vec<String>>,
    live: Option<Vec<String>>,
) -> Option<Vec<String>> {
    match (kept, live) {
        (Some(kept), Some(live)) => Some(
            kept.into_iter()
                .filter(|provider| live.contains(provider))
                .collect(),
        ),
        (Some(only), None) | (None, Some(only)) => Some(only),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    fn model(provider: &str, id: &str) -> Value {
        json!({ "provider": provider, "id": id })
    }

    fn allowed() -> Vec<String> {
        vec!["opencodex".to_string()]
    }

    struct FakePort {
        sets: Mutex<usize>,
        reported: Value,
    }

    impl ChildModelScopePort for FakePort {
        fn set(&self, _: &[ChildScopedModel]) -> Result<(), String> {
            *self.sets.lock().expect("sets") += 1;
            Ok(())
        }
        fn read(&self) -> Result<Value, String> {
            Ok(self.reported.clone())
        }
    }

    fn port(reported: Value) -> FakePort {
        FakePort {
            sets: Mutex::new(0),
            reported,
        }
    }

    fn wire(models: &[Value]) -> Value {
        Value::Array(
            models
                .iter()
                .map(|model| json!({ "model": model }))
                .collect(),
        )
    }

    #[test]
    fn scope_keeps_one_entry_per_listed_model() {
        let registry = AvailableModels(vec![
            model("opencodex", "gpt-6"),
            model("opencodex", "gpt-6"),
            model("opengateway", "deepseek/v4"),
        ]);
        let scope = child_model_scope(Some(&registry), Some(allowed().as_slice()))
            .expect("scope")
            .expect("set");
        assert_eq!(
            scope,
            vec![ChildScopedModel {
                model: model("opencodex", "gpt-6"),
            }]
        );
    }

    #[test]
    fn missing_registry_reports_unknown_scope_error() {
        let error = child_model_scope(None, Some(allowed().as_slice()))
            .expect_err("missing models source must refuse");
        assert_eq!(error.kind(), RunnerFailureKind::ModelUnavailable);
        assert!(
            error.to_string().contains("has no way to list them"),
            "{error}"
        );
        assert!(
            error
                .cause
                .as_ref()
                .is_some_and(|cause| cause.message.contains("ChildModelScopeUnknownError")),
            "{error:?}"
        );
    }

    #[test]
    fn readback_must_equal_the_scope_as_a_set_of_identities() {
        let scope = vec![ChildScopedModel {
            model: model("opencodex", "gpt-6"),
        }];
        let held = port(wire(&[model("opencodex", "gpt-6")]));
        apply_child_model_scope("st", &scope, &held).expect("held");
        assert_eq!(*held.sets.lock().expect("sets"), 1);
        for reported in [
            wire(&[model("opencodex", "gpt-6"), model("opengateway", "x")]),
            wire(&[model("opencodex", "gpt-6"), model("opencodex", "gpt-6")]),
            wire(&[json!({ "provider": "opencodex" })]),
            wire(&[]),
            Value::Null,
        ] {
            let error = apply_child_model_scope("st", &scope, &port(reported.clone()))
                .expect_err("a different scope is refused");
            assert_eq!(error.task_id, "st", "{reported}");
        }
        let ambiguous = vec![ChildScopedModel {
            model: model("a", "b/c"),
        }];
        let error = apply_child_model_scope("st", &ambiguous, &port(wire(&[model("a/b", "c")])))
            .expect_err("identities are compared field by field");
        assert_eq!(error.task_id, "st");
    }

    #[test]
    fn an_empty_scope_is_never_sent() {
        let empty = port(wire(&[]));
        let error = apply_child_model_scope("st", &[], &empty).expect_err("refused");
        assert_eq!(error.task_id, "st");
        assert_eq!(*empty.sets.lock().expect("sets"), 0);
    }

    #[test]
    fn rpc_spec_refuses_unlisted_models_and_empty_scopes_and_drops_unlisted_fallbacks() {
        let mut spec = RpcRunnerSpec {
            task_id: "st".into(),
            model: Some("opencodex/gpt-6:high".into()),
            fallback_models: Some(vec![
                "opengateway/deepseek/v4".into(),
                "opencodex/gpt-6-mini".into(),
            ]),
            ..RpcRunnerSpec::default()
        };
        scope_rpc_spec(&mut spec, Some(allowed().as_slice()), || {
            vec![model("opencodex", "gpt-6"), model("opengateway", "x")]
        })
        .expect("listed");
        assert_eq!(
            spec.fallback_models,
            Some(vec!["opencodex/gpt-6-mini".to_string()])
        );
        assert_eq!(
            spec.scoped_models,
            Some(vec![ChildScopedModel {
                model: model("opencodex", "gpt-6"),
            }])
        );

        let mut unlisted = RpcRunnerSpec {
            task_id: "st".into(),
            model: Some("opengateway/deepseek/v4".into()),
            ..RpcRunnerSpec::default()
        };
        let error = scope_rpc_spec(&mut unlisted, Some(allowed().as_slice()), || {
            vec![model("opencodex", "gpt-6")]
        })
        .expect_err("unlisted model");
        assert_eq!(error.kind(), RunnerFailureKind::ModelUnavailable);

        for allowed in [Some(allowed()), None] {
            let mut carried = RpcRunnerSpec {
                task_id: "st".into(),
                scoped_models: Some(Vec::new()),
                ..RpcRunnerSpec::default()
            };
            let error = scope_rpc_spec(&mut carried, allowed.as_deref(), Vec::new)
                .expect_err("empty carried scope");
            assert_eq!(error.kind(), RunnerFailureKind::ModelUnavailable);
        }

        let mut unset = RpcRunnerSpec {
            task_id: "st".into(),
            model: Some("opengateway/deepseek/v4".into()),
            ..RpcRunnerSpec::default()
        };
        scope_rpc_spec(&mut unset, None, Vec::new).expect("no allowlist");
        assert_eq!(unset.scoped_models, None);
    }

    #[test]
    fn the_stricter_list_never_widens_either_side() {
        let list = |providers: &[&str]| {
            Some(
                providers
                    .iter()
                    .map(|provider| (*provider).to_string())
                    .collect::<Vec<_>>(),
            )
        };
        for (kept, live, expected) in [
            (list(&["a", "b"]), list(&["b", "c"]), list(&["b"])),
            (list(&["a"]), list(&["b"]), list(&[])),
            (list(&["a"]), None, list(&["a"])),
            (None, list(&["b"]), list(&["b"])),
            (None, None, None),
        ] {
            assert_eq!(
                stricter_allowed_providers(kept.clone(), live.clone()),
                expected,
                "{kept:?} with {live:?}"
            );
        }
    }

    #[test]
    fn config_with_any_malformed_entry_allows_nothing() {
        for (config, expected) in [
            (json!({}), None),
            (
                json!({ "task": { "allowedProviders": [" opencodex "] } }),
                Some(allowed()),
            ),
            (
                json!({ "task": { "allowedProviders": ["opencodex", 123] } }),
                Some(Vec::new()),
            ),
            (
                json!({ "task": { "allowedProviders": ["opencodex", "   "] } }),
                Some(Vec::new()),
            ),
            (
                json!({ "task": { "allowedProviders": "opencodex" } }),
                Some(Vec::new()),
            ),
        ] {
            assert_eq!(allowed_providers_from_config(&config), expected, "{config}");
        }
    }
}
