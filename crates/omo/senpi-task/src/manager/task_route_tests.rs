//! Port of `packages/senpi-task/src/manager/task-route.test.ts` (`omo#10378`).

use std::sync::{Arc, Mutex};

use serde_json::json;

use super::{ResolveRouteGateway, TaskRoute, endpoint_host, task_route};
use crate::manager::execution_mode::ExecutionMode;
use crate::manager::manager_tests::fakes::{HarnessOptions, make_manager};
use crate::manager::types::{ChildPlanner, ManagerStartSpec, ResolvedChildPlan, StartResult};
use crate::state::{ResolvedModelRecord, ResolvedModelSource};
use crate::tools::task::result_details::{SingleSpawnParams, started_details};

#[test]
fn given_a_resolved_model_when_the_route_is_built_then_provider_model_effort_and_gateway_are_named()
{
    let mut resolved = ResolvedModelRecord::new(
        ResolvedModelSource::Category,
        "opengateway",
        "deepseek/deepseek-v4-pro",
    );
    resolved.display = "x".to_string();
    resolved.reasoning = Some("high".to_string());
    let gateway: ResolveRouteGateway = Arc::new(|_, _| Some("gateway.example.test".to_string()));

    assert_eq!(
        task_route(Some(&resolved), Some(&gateway)),
        Some(TaskRoute {
            provider: "opengateway".to_string(),
            model: "deepseek/deepseek-v4-pro".to_string(),
            effort: Some("high".to_string()),
            gateway: Some("gateway.example.test".to_string()),
        })
    );
    assert_eq!(task_route(None, Some(&gateway)), None);
}

#[test]
fn given_registry_models_when_their_endpoint_host_is_read_then_a_base_url_gives_its_host_and_anything_else_none()
 {
    assert_eq!(
        endpoint_host(&json!({ "baseUrl": "https://gateway.example.test:8443/v1" })),
        Some("gateway.example.test:8443".to_string())
    );
    assert_eq!(
        endpoint_host(&json!({ "baseUrl": "https://gateway.example.test:443/v1" })),
        Some("gateway.example.test".to_string())
    );
    assert_eq!(endpoint_host(&json!({ "baseUrl": "not a url" })), None);
    assert_eq!(endpoint_host(&json!({})), None);
}

#[test]
fn given_a_manager_wired_with_the_gateway_lookup_when_a_task_starts_then_its_start_result_carries_the_route()
 {
    let planner: ChildPlanner = Arc::new(|spec| {
        let mut resolved =
            ResolvedModelRecord::new(ResolvedModelSource::Category, "opencodex", "glm-5.3");
        resolved.display = "GLM".to_string();
        resolved.variant = Some("max".to_string());
        Ok(ResolvedChildPlan {
            model: "opencodex/glm-5.3".to_string(),
            resolved_model: Some(resolved),
            category: spec.category.clone(),
            ..ResolvedChildPlan::default()
        })
    });
    let lookups: Arc<Mutex<Vec<String>>> = Arc::default();
    let recorded = Arc::clone(&lookups);
    let lookup: ResolveRouteGateway = Arc::new(move |provider, model_id| {
        recorded
            .lock()
            .expect("lookups")
            .push(format!("{provider}/{model_id}"));
        Some("codex.example.test".to_string())
    });
    let harness = make_manager(HarnessOptions {
        planner: Some(planner),
        customize: Some(Box::new(move |options| {
            options.resolve_route_gateway = Some(lookup);
        })),
        ..HarnessOptions::default()
    });

    let started = harness.manager.start(&ManagerStartSpec {
        prompt: "go".to_string(),
        parent_session_id: "parent".to_string(),
        depth: 0,
        category: Some("quick".to_string()),
        ..ManagerStartSpec::default()
    });
    let StartResult::Started(started) = started else {
        panic!("expected started, got {started:?}");
    };
    let expected = TaskRoute {
        provider: "opencodex".to_string(),
        model: "glm-5.3".to_string(),
        effort: Some("max".to_string()),
        gateway: Some("codex.example.test".to_string()),
    };
    assert_eq!(started.route, Some(expected.clone()));
    assert_eq!(
        *lookups.lock().expect("lookups"),
        vec!["opencodex/glm-5.3".to_string()]
    );

    let details = started_details(
        &started,
        &SingleSpawnParams {
            prompt: "go".to_string(),
            category: Some("quick".to_string()),
            ..SingleSpawnParams::default()
        },
        ExecutionMode::InProcess,
        None,
    );
    assert_eq!(details.route, Some(expected));
}
