//! `components/task/delegated-provider-gate.ts`: `before_provider_request` allowlist gate for delegated children (`omo#10378`, `#16403`).

use std::collections::BTreeMap;
use std::sync::Arc;

use maho_ext_api::{
    AbortSource, EventKind, EventResult, ExtensionApi, ExtensionEvent, ExtensionFailure,
    SessionBeforeEventResult,
};
use senpi_task::{
    EngineRefusalProbe, ProviderRequestModel, allowed_providers_from_config,
    refuse_compaction_when_engine_cannot_enforce, refuse_unlisted_provider_request_with_probe,
    runners::rpc_host::session_role::read_session_role,
};
use serde_json::json;

use crate::planner::ResolveOmoConfig;

fn launched_as_task_child(api: &ExtensionApi, env: &BTreeMap<String, String>) -> bool {
    read_session_role(
        &json!({ "sessionContext": api.profile.session_context }),
        env,
    )
    .is_some()
}

pub fn register_delegated_provider_gate(api: &mut ExtensionApi, get_omo_config: ResolveOmoConfig) {
    register_delegated_provider_gate_with_probe(api, get_omo_config, None);
}

pub fn register_delegated_provider_gate_with_probe(
    api: &mut ExtensionApi,
    get_omo_config: ResolveOmoConfig,
    engine_refuses: Option<EngineRefusalProbe>,
) {
    let env: BTreeMap<String, String> = maho_support::env_vars().collect();
    register_delegated_provider_gate_with_env(api, get_omo_config, engine_refuses, &env);
}

pub fn register_delegated_provider_gate_with_env(
    api: &mut ExtensionApi,
    get_omo_config: ResolveOmoConfig,
    engine_refuses: Option<EngineRefusalProbe>,
    env: &BTreeMap<String, String>,
) {
    let launched_as_child = launched_as_task_child(api, env);
    let config_for_request = Arc::clone(&get_omo_config);
    let probe_for_request = engine_refuses.clone();
    api.on(
        EventKind::BeforeProviderRequest,
        Arc::new(move |event, ctx| {
            let get_omo_config = Arc::clone(&config_for_request);
            let probe_for_request = probe_for_request.clone();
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
                let abort_turn: &dyn Fn() = &|| {
                    let _ = ctx.abort(Some(AbortSource::System));
                };
                if let Err(refusal) = refuse_unlisted_provider_request_with_probe(
                    model,
                    allowed.as_deref(),
                    Some(abort_turn),
                    probe_for_request.as_ref(),
                ) {
                    return Err(ExtensionFailure::classified(
                        refusal.message(),
                        Some(refusal.name().to_string()),
                        None,
                    ));
                }
                Ok(EventResult::None)
            })
        }),
    );
    api.on(
        EventKind::SessionBeforeCompact,
        Arc::new(move |_event, ctx| {
            let get_omo_config = Arc::clone(&get_omo_config);
            let engine_refuses = engine_refuses.clone();
            Box::pin(async move {
                if !(launched_as_child || ctx.session_manager.is_spawned_child()) {
                    return Ok(EventResult::None);
                }
                let allowed = allowed_providers_from_config(&get_omo_config());
                if let Some(decision) = refuse_compaction_when_engine_cannot_enforce(
                    allowed.as_deref(),
                    engine_refuses.as_ref(),
                ) {
                    return Ok(EventResult::SessionBefore(SessionBeforeEventResult {
                        cancel: Some(decision.cancel),
                        ..Default::default()
                    }));
                }
                Ok(EventResult::None)
            })
        }),
    );
}
