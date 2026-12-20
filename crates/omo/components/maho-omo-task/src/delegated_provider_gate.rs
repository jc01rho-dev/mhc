//! `components/task/delegated-provider-gate.ts`: `before_provider_request` allowlist gate for delegated children (`omo#10378`, `#16403`).

use std::collections::BTreeMap;
use std::sync::Arc;

use maho_ext_api::{EventKind, EventResult, ExtensionApi, ExtensionEvent, ExtensionFailure};
use senpi_task::{
    PROVIDER_REQUEST_REFUSED_ERROR, ProviderRequestModel, allowed_providers_from_config,
    refuse_unlisted_provider_request, runners::rpc_host::session_role::read_session_role,
};
use serde_json::json;

use crate::planner::ResolveOmoConfig;

fn launched_as_task_child(api: &ExtensionApi) -> bool {
    read_session_role(
        &json!({ "sessionContext": api.profile.session_context }),
        &BTreeMap::new(),
    )
    .is_some()
}

pub fn register_delegated_provider_gate(api: &mut ExtensionApi, get_omo_config: ResolveOmoConfig) {
    let launched_as_child = launched_as_task_child(api);
    api.on(
        EventKind::BeforeProviderRequest,
        Arc::new(move |event, ctx| {
            let get_omo_config = Arc::clone(&get_omo_config);
            Box::pin(async move {
                if !(launched_as_child || ctx.session_manager.is_spawned_child()) {
                    return Ok(EventResult::None);
                }
                let allowed = allowed_providers_from_config(&get_omo_config());
                let model = match event {
                    ExtensionEvent::BeforeProviderRequest { model, .. } => {
                        model.as_ref().map(|model| ProviderRequestModel {
                            provider: model.provider.as_str(),
                            id: model.id.as_str(),
                        })
                    }
                    _ => None,
                };
                if let Err(refusal) = refuse_unlisted_provider_request(model, allowed.as_deref()) {
                    return Err(ExtensionFailure::classified(
                        refusal.message,
                        Some(PROVIDER_REQUEST_REFUSED_ERROR.to_string()),
                        None,
                    ));
                }
                Ok(EventResult::None)
            })
        }),
    );
}
