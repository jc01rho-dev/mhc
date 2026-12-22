//! Port of `packages/omo-senpi/src/components/task/planner-allowed-providers.test.ts` (`omo#10378`).

use std::sync::{Arc, Mutex};

use maho_omo_task::engine_runners::{build_rpc_respawn_runner, resolve_task_agents};
use maho_omo_task::planner::{create_task_child_planner, create_task_child_planner_with_tiers};
use senpi_task::{
    host::{HostError, SenpiModelRegistry},
    manager::types::{ManagerStartSpec, PlanResolutionCode, ResolvedChildPlan},
    runners::{
        RunnerFailure, RunnerFailureKind, rpc_process::RpcProcessRunnerOptions,
        types::RpcRunnerSpec,
    },
};
use serde_json::{Value, json};

struct FixtureRegistry;

impl SenpiModelRegistry for FixtureRegistry {
    fn get_available(&self) -> Result<Value, HostError> {
        Ok(json!([
            { "provider": "opengateway", "id": "deepseek/deepseek-v4-pro" },
            { "provider": "opencodex", "id": "deepseek/deepseek-v4-pro" },
            { "provider": "opencodex", "id": "glm-5.3" },
        ]))
    }

    fn find(&self, provider: &str, id: &str) -> Option<Value> {
        let models = [
            ("opengateway", "deepseek/deepseek-v4-pro"),
            ("opencodex", "deepseek/deepseek-v4-pro"),
            ("opencodex", "glm-5.3"),
        ];
        models
            .iter()
            .find(|&&(p, m)| p == provider && m == id)
            .map(|&(p, m)| json!({ "provider": p, "id": m }))
    }
}

fn plan_for(
    allowed_providers: Option<&[&str]>,
    target: ManagerStartSpec,
) -> Result<ResolvedChildPlan, String> {
    let chain = json!([
        "opengateway/deepseek/deepseek-v4-pro",
        "opencodex/deepseek/deepseek-v4-pro",
        "opencodex/glm-5.3",
    ]);
    let gateway_only = json!(["opengateway/deepseek/deepseek-v4-pro"]);
    let mut config = json!({
        "categories": {
            "work": { "models": chain },
            "leak": { "models": gateway_only },
        },
        "agents": {
            "worker": { "models": chain },
            "leaker": { "models": gateway_only },
        },
    });
    if let Some(allowed) = allowed_providers {
        config["task"] = json!({ "allowedProviders": allowed });
    }
    let agents = resolve_task_agents(&config).into_iter().collect();
    let registry: Arc<dyn SenpiModelRegistry> = Arc::new(FixtureRegistry);
    let planner = create_task_child_planner(
        config,
        agents,
        Arc::new(move || Some(Arc::clone(&registry))),
    );
    planner(&ManagerStartSpec {
        prompt: "go".to_string(),
        parent_session_id: "parent".to_string(),
        depth: 0,
        ..target
    })
    .map_err(|error| {
        assert_eq!(error.code, PlanResolutionCode::ModelUnavailable);
        error.message
    })
}

#[test]
fn given_no_allowlist_when_a_category_is_planned_then_todays_first_route_is_kept() {
    let plan = plan_for(
        None,
        ManagerStartSpec {
            category: Some("work".to_string()),
            ..Default::default()
        },
    )
    .expect("resolved");
    assert_eq!(plan.model, "opengateway/deepseek/deepseek-v4-pro");
}

#[test]
fn given_an_allowlist_when_a_category_chain_starts_on_an_unlisted_provider_then_it_runs_on_the_first_listed_one_and_its_fallbacks_stay_listed()
 {
    let plan = plan_for(
        Some(&["opencodex"]),
        ManagerStartSpec {
            category: Some("work".to_string()),
            ..Default::default()
        },
    )
    .expect("resolved");
    assert_eq!(plan.model, "opencodex/deepseek/deepseek-v4-pro");
    let fallbacks = plan.fallback_models.expect("fallbacks");
    assert!(fallbacks.iter().all(|model| model.provider == "opencodex"));
}

#[test]
fn given_an_allowlist_when_a_subagent_chain_starts_on_an_unlisted_provider_then_it_runs_on_a_listed_one()
 {
    let plan = plan_for(
        Some(&["opencodex"]),
        ManagerStartSpec {
            subagent_type: Some("worker".to_string()),
            ..Default::default()
        },
    )
    .expect("resolved");
    assert!(plan.model.starts_with("opencodex/"), "{}", plan.model);
    assert!(
        plan.fallback_models
            .unwrap_or_default()
            .iter()
            .all(|model| model.provider == "opencodex")
    );
}

#[test]
fn given_an_allowlist_unlisted_categories_subagents_and_explicit_overrides_are_refused_naming_provider_model_and_setting()
 {
    let cases = [
        (
            "a category with only unlisted models",
            ManagerStartSpec {
                category: Some("leak".to_string()),
                ..Default::default()
            },
        ),
        (
            "a subagent with only unlisted models",
            ManagerStartSpec {
                subagent_type: Some("leaker".to_string()),
                ..Default::default()
            },
        ),
        (
            "an explicit model override",
            ManagerStartSpec {
                model: Some("opengateway/deepseek/deepseek-v4-pro:high".to_string()),
                ..Default::default()
            },
        ),
        (
            "a subagent with a model override",
            ManagerStartSpec {
                subagent_type: Some("worker".to_string()),
                model: Some("opengateway/deepseek/deepseek-v4-pro".to_string()),
                ..Default::default()
            },
        ),
    ];
    for (label, target) in cases {
        let message = plan_for(Some(&["opencodex"]), target).expect_err(label);
        assert!(message.contains("\"opengateway\""), "{label}: {message}");
        assert!(
            message.contains("opengateway/deepseek/deepseek-v4-pro"),
            "{label}: {message}"
        );
        assert!(
            message.contains("task.allowedProviders"),
            "{label}: {message}"
        );
    }
}

#[test]
fn given_an_allowlist_when_a_listed_explicit_model_is_planned_then_it_resolves() {
    let plan = plan_for(
        Some(&["opencodex"]),
        ManagerStartSpec {
            model: Some("opencodex/glm-5.3".to_string()),
            ..Default::default()
        },
    )
    .expect("resolved");
    assert_eq!(plan.model, "opencodex/glm-5.3");
}

#[test]
fn given_an_empty_allowlist_when_anything_is_planned_then_it_is_refused() {
    let message = plan_for(
        Some(&[]),
        ManagerStartSpec {
            category: Some("work".to_string()),
            ..Default::default()
        },
    )
    .expect_err("refused");
    assert!(message.contains("task.allowedProviders"), "{message}");
}

#[test]
fn given_an_allowlist_when_parent_has_priority_tier_then_listed_fast_sibling_is_kept() {
    struct FastRegistry;
    impl SenpiModelRegistry for FastRegistry {
        fn get_available(&self) -> Result<Value, HostError> {
            Ok(json!([
                { "provider": "opencodex", "id": "glm-5.3", "api": "openai-completions" },
                { "provider": "opencodex", "id": "glm-5.3-fast", "api": "openai-completions", "serviceTier": "priority", "upstreamModelId": "glm-5.3" },
            ]))
        }
        fn find(&self, provider: &str, id: &str) -> Option<Value> {
            match (provider, id) {
                ("opencodex", "glm-5.3") => Some(json!({
                    "provider": "opencodex",
                    "id": "glm-5.3",
                    "api": "openai-completions"
                })),
                ("opencodex", "glm-5.3-fast") => Some(json!({
                    "provider": "opencodex",
                    "id": "glm-5.3-fast",
                    "api": "openai-completions",
                    "serviceTier": "priority",
                    "upstreamModelId": "glm-5.3"
                })),
                _ => None,
            }
        }
    }
    let config = json!({
        "categories": { "work": { "models": ["opencodex/glm-5.3"] } },
        "task": { "allowedProviders": ["opencodex"] },
    });
    let registry: Arc<dyn SenpiModelRegistry> = Arc::new(FastRegistry);
    let planner = create_task_child_planner_with_tiers(
        config,
        vec![],
        Arc::new(move || Some(Arc::clone(&registry))),
        Arc::new(|| Some("priority".to_string())),
        None,
    );
    let plan = planner(&ManagerStartSpec {
        prompt: "go".to_string(),
        parent_session_id: "parent".to_string(),
        category: Some("work".to_string()),
        ..Default::default()
    })
    .expect("resolved");
    assert_eq!(plan.model, "opencodex/glm-5.3-fast");
}

#[test]
fn given_a_record_whose_chain_lists_an_unlisted_provider_when_the_respawn_runner_revives_it_then_only_listed_providers_reach_the_child()
 {
    let chains: Arc<Mutex<Vec<Option<Vec<String>>>>> = Arc::default();
    let seen = Arc::clone(&chains);
    let runner = build_rpc_respawn_runner(RpcProcessRunnerOptions {
        allowed_providers: Some(Arc::new(|| Some(vec!["opencodex".to_string()]))),
        engine_refuses_provider_requests: Some(Arc::new(|| true)),
        model_scope_source: Some(Arc::new(|| {
            vec![
                json!({ "provider": "opencodex", "id": "glm-5.3" }),
                json!({ "provider": "opencodex", "id": "deepseek/deepseek-v4-pro" }),
            ]
        })),
        model_admission: Some(Arc::new(move |spec: &RpcRunnerSpec| {
            seen.lock()
                .expect("chains")
                .push(spec.fallback_models.clone());
            Err(RunnerFailure::new(
                RunnerFailureKind::ChildPromptFailed,
                "stop before spawning",
            ))
        })),
        ..RpcProcessRunnerOptions::default()
    });
    let error = runner
        .start(&RpcRunnerSpec {
            task_id: "st_revived".to_string(),
            cwd: "/project".to_string(),
            state_dir: "/state".to_string(),
            prompt: String::new(),
            parent_session_id: Some("parent".to_string()),
            model: Some("opencodex/glm-5.3".to_string()),
            fallback_models: Some(vec![
                "opengateway/deepseek/deepseek-v4-pro:high".to_string(),
                "opencodex/deepseek/deepseek-v4-pro".to_string(),
            ]),
            extensions: Some(vec![]),
            ..RpcRunnerSpec::default()
        })
        .err()
        .expect("stopped");
    assert!(
        error.to_string().contains("stop before spawning"),
        "{error}"
    );
    assert_eq!(
        *chains.lock().expect("chains"),
        vec![Some(vec!["opencodex/deepseek/deepseek-v4-pro".to_string()])]
    );
}
