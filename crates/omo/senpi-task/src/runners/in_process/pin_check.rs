//! Post-create pin validation (`in-process/pin-check.ts`).
use super::{
    child_handle::{ChildSession, RunnerFailureKind},
    runner::ChildSpec,
    runner_error::RunnerError,
};
use crate::runners::pinned_model_equivalence::*;

pub fn assert_pinned_model_honoured(
    spec: &ChildSpec,
    session: &dyn ChildSession,
) -> Result<(), RunnerError> {
    let Some(model) = &spec.model else {
        return Ok(());
    };
    let selected = spec
        .resolved_model
        .as_ref()
        .map(|model| ModelIdentity::new(&model.provider, &model.model_id))
        .or_else(|| parse_selected_model(spec.selected_model.as_deref()));
    let (Some(selected), Some(effective)) = (selected, session.model()) else {
        return Ok(());
    };
    let registry = spec
        .model_registry
        .as_ref()
        .and_then(|registry| registry.downcast_ref::<std::sync::Arc<dyn PriorityPairingRegistry>>())
        .map(|registry| registry.as_ref());
    let registry = session.priority_pairing_registry().or(registry);
    let mut started_entry = session
        .catalog_model()
        .unwrap_or_else(|| CatalogModelIdentity::from_identity(&effective));
    if started_entry.api.is_none() {
        started_entry.api = effective
            .api
            .clone()
            .or_else(|| registry.and_then(|registry| registry.get_api(&effective)));
    }
    let mut pinned_entry = model
        .downcast_ref::<CatalogModelIdentity>()
        .cloned()
        .unwrap_or_else(|| CatalogModelIdentity::new(&selected.provider, &selected.id));
    if pinned_entry.api.is_none() {
        pinned_entry.api = selected
            .api
            .clone()
            .or_else(|| registry.and_then(|registry| registry.get_api(&selected)));
    }
    if started_on_pinned_model(&started_entry, &selected, Some(&pinned_entry), registry) {
        return Ok(());
    }
    Err(RunnerError::new(
        RunnerFailureKind::ModelUnavailable,
        format!(
            "the child session started on {}/{} instead of the pinned {}/{}; refusing the substitution",
            effective.provider, effective.id, selected.provider, selected.id
        ),
    ))
}
fn parse_selected_model(reference: Option<&str>) -> Option<ModelIdentity> {
    let (provider, id) = reference?.split_once('/')?;
    if provider.is_empty() || id.is_empty() {
        return None;
    }
    Some(ModelIdentity::new(provider, id))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_reference_requires_both_parts() {
        assert_eq!(
            parse_selected_model(Some("provider/model/variant")),
            Some(ModelIdentity::new("provider", "model/variant"))
        );
        for value in [None, Some("model"), Some("/model"), Some("provider/")] {
            assert_eq!(parse_selected_model(value), None);
        }
    }
}
