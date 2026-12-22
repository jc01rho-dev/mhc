//! `fast-mode-inheritance.ts`: a delegated child preserves the parent's effective execution tier.
//!
//! When the parent runs on the priority ("fast") tier and the planned model has a `-fast` catalog
//! sibling, the child is planned on that sibling. The tier then travels as MODEL IDENTITY, which is
//! the one thing every child runner already carries (in-process `model`, rpc `--model`, persisted
//! `resolved_model`, resume), and the task row shows the `-fast` id instead of silently running
//! standard. A model already on `-fast`, or one with no priority sibling, is left as planned.

use senpi_task::{
    host::SenpiModelRegistry,
    manager::types::ResolvedChildPlan,
    state::{ResolvedModelRecord, ResolvedModelSource},
};
use serde_json::Value;

pub const FAST_MODEL_SUFFIX: &str = "-fast";

/// The parent's effective execution tier (`parentServiceTier()`).
pub type ResolveParentServiceTier = std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelReference {
    pub provider: String,
    pub id: String,
}

fn split_model_reference(reference: &str) -> Option<ModelReference> {
    let slash = reference.find('/')?;
    if slash == 0 || slash + 1 == reference.len() {
        return None;
    }
    Some(ModelReference {
        provider: reference[..slash].to_string(),
        id: reference[slash + 1..].to_string(),
    })
}

fn text<'a>(entry: &'a Value, key: &str) -> Option<&'a str> {
    entry.get(key).and_then(Value::as_str)
}

fn upstream_of(entry: &Value) -> Option<&str> {
    text(entry, "upstreamModelId").or_else(|| text(entry, "upstream_model_id"))
}

/// `isPriorityAliasOf`: a catalog priority-tier alias of the base model (#11104). Same provider
/// and API, a `<base>-fast` id, `serviceTier: "priority"`, and the same upstream id as the base
/// (each falling back to its own catalog id when it lacks a mapping).
pub fn is_priority_alias_of(candidate: Option<&Value>, base: Option<&Value>) -> bool {
    let (Some(candidate), Some(base)) = (candidate, base) else {
        return false;
    };
    let (Some(provider), Some(id)) = (text(candidate, "provider"), text(candidate, "id")) else {
        return false;
    };
    let (Some(base_provider), Some(base_id)) = (text(base, "provider"), text(base, "id")) else {
        return false;
    };
    if provider != base_provider {
        return false;
    }
    let (Some(api), Some(base_api)) = (text(candidate, "api"), text(base, "api")) else {
        return false;
    };
    if api != base_api {
        return false;
    }
    if id.strip_suffix(FAST_MODEL_SUFFIX) != Some(base_id) {
        return false;
    }
    if text(candidate, "serviceTier") != Some("priority") {
        return false;
    }
    upstream_of(candidate).unwrap_or(id) == upstream_of(base).unwrap_or(base_id)
}

/// `inheritParentFastMode`: only a priority parent with a true sibling changes the plan.
pub fn inherit_parent_fast_mode(
    plan: ResolvedChildPlan,
    registry: Option<&dyn SenpiModelRegistry>,
    parent_service_tier: Option<&str>,
) -> ResolvedChildPlan {
    let (Some(registry), Some("priority")) = (registry, parent_service_tier) else {
        return plan;
    };
    let Some(base) = split_model_reference(&plan.model) else {
        return plan;
    };
    if base.id.ends_with(FAST_MODEL_SUFFIX) {
        return plan;
    }
    let fast_id = format!("{}{FAST_MODEL_SUFFIX}", base.id);
    let base_entry = registry.find(&base.provider, &base.id);
    let candidate = registry.find(&base.provider, &fast_id);
    if !is_priority_alias_of(candidate.as_ref(), base_entry.as_ref()) {
        return plan;
    }
    let model = format!("{}/{fast_id}", base.provider);
    let resolved_model = plan
        .resolved_model
        .clone()
        .map(|record| ResolvedModelRecord {
            model_id: fast_id.clone(),
            display: model.clone(),
            ..record
        });
    ResolvedChildPlan {
        model,
        resolved_model: resolved_model.or(Some(ResolvedModelRecord::new(
            ResolvedModelSource::Explicit,
            &base.provider,
            &fast_id,
        ))),
        ..plan
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const API: &str = "openai-codex-responses";

    fn base_entry() -> Value {
        json!({"provider":"openai","id":"gpt-5","api":API})
    }

    #[test]
    fn a_priority_alias_needs_the_tier_the_upstream_and_the_same_api() {
        let base = base_entry();
        assert!(is_priority_alias_of(
            Some(
                &json!({"provider":"openai","id":"gpt-5-fast","api":API,"serviceTier":"priority","upstreamModelId":"gpt-5"})
            ),
            Some(&base)
        ));
        // A different SKU that merely ends in -fast is NOT an alias.
        assert!(!is_priority_alias_of(
            Some(
                &json!({"provider":"cursor","id":"gpt-5-fast","api":API,"serviceTier":"priority","upstreamModelId":"gpt-5"})
            ),
            Some(&base)
        ));
        assert!(!is_priority_alias_of(
            Some(
                &json!({"provider":"openai","id":"gpt-5-fast","api":API,"upstreamModelId":"gpt-5"})
            ),
            Some(&base)
        ));
        // A shared upstream id only pairs priority siblings on the same API.
        let shared_base =
            json!({"provider":"openai","id":"luna","api":API,"upstreamModelId":"wire-luna"});
        let alias = json!({"provider":"openai","id":"luna-fast","api":API,"serviceTier":"priority","upstreamModelId":"wire-luna"});
        assert!(is_priority_alias_of(Some(&alias), Some(&shared_base)));
        let other_api = json!({"provider":"openai","id":"luna-fast","api":"openai-completions","serviceTier":"priority","upstreamModelId":"wire-luna"});
        assert!(!is_priority_alias_of(Some(&other_api), Some(&shared_base)));
        assert!(!is_priority_alias_of(None, Some(&base)));
        assert!(!is_priority_alias_of(Some(&alias), None));
    }

    #[test]
    fn a_standard_parent_keeps_the_planned_model() {
        let plan = ResolvedChildPlan {
            model: "openai/gpt-5".into(),
            ..ResolvedChildPlan::default()
        };
        assert_eq!(
            inherit_parent_fast_mode(plan.clone(), None, Some("priority")).model,
            "openai/gpt-5"
        );
        assert_eq!(
            inherit_parent_fast_mode(plan, None, Some("standard")).model,
            "openai/gpt-5"
        );
    }

    #[test]
    fn a_model_already_on_fast_is_left_alone() {
        let plan = ResolvedChildPlan {
            model: "openai/gpt-5-fast".into(),
            ..ResolvedChildPlan::default()
        };
        assert_eq!(
            inherit_parent_fast_mode(plan, None, Some("priority")).model,
            "openai/gpt-5-fast"
        );
    }

    struct StubRegistry(Vec<Value>);
    impl SenpiModelRegistry for StubRegistry {
        fn get_available(&self) -> Result<Value, senpi_task::host::HostError> {
            Ok(Value::Array(self.0.clone()))
        }
        fn find(&self, provider: &str, model_id: &str) -> Option<Value> {
            self.0
                .iter()
                .find(|entry| {
                    text(entry, "provider") == Some(provider) && text(entry, "id") == Some(model_id)
                })
                .cloned()
        }
    }

    #[test]
    fn inherit_parent_fast_mode_requires_matching_api_and_shared_upstream_in_registry() {
        let base_plan = || ResolvedChildPlan {
            model: "openai/luna".into(),
            resolved_model: Some(ResolvedModelRecord::new(
                ResolvedModelSource::Explicit,
                "openai",
                "luna",
            )),
            ..ResolvedChildPlan::default()
        };

        let matching = StubRegistry(vec![
            json!({"provider":"openai","id":"luna","api":API,"upstreamModelId":"wire-luna"}),
            json!({"provider":"openai","id":"luna-fast","api":API,"serviceTier":"priority","upstreamModelId":"wire-luna"}),
        ]);
        let inherited = inherit_parent_fast_mode(base_plan(), Some(&matching), Some("priority"));
        assert_eq!(inherited.model, "openai/luna-fast");
        assert_eq!(
            inherited
                .resolved_model
                .as_ref()
                .map(|r| r.model_id.as_str()),
            Some("luna-fast")
        );

        let mismatched_api = StubRegistry(vec![
            json!({"provider":"openai","id":"luna","api":API,"upstreamModelId":"wire-luna"}),
            json!({"provider":"openai","id":"luna-fast","api":"openai-completions","serviceTier":"priority","upstreamModelId":"wire-luna"}),
        ]);
        assert_eq!(
            inherit_parent_fast_mode(base_plan(), Some(&mismatched_api), Some("priority")).model,
            "openai/luna"
        );

        let missing_api = StubRegistry(vec![
            json!({"provider":"openai","id":"luna","upstreamModelId":"wire-luna"}),
            json!({"provider":"openai","id":"luna-fast","serviceTier":"priority","upstreamModelId":"wire-luna"}),
        ]);
        assert_eq!(
            inherit_parent_fast_mode(base_plan(), Some(&missing_api), Some("priority")).model,
            "openai/luna"
        );
    }
}
