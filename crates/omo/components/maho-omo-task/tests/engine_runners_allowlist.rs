//! Port of `packages/omo-senpi/src/components/task/engine-runners-allowlist.test.ts` (`omo#10378`, `#16403`).

use std::sync::{Arc, Mutex};

use maho_omo_task::engine_runners::{build_process_runner, build_rpc_respawn_runner};
use senpi_task::{
    manager::types::{ManagedRunnerError, ManagedStartSpec},
    runners::{
        RunnerFailure, RunnerFailureKind, rpc_process::RpcProcessRunnerOptions,
        types::RpcRunnerSpec,
    },
};
use serde_json::json;

fn capture_options(
    allowed_providers: Option<Vec<String>>,
    engine_refuses: bool,
    seen: Arc<Mutex<Vec<RpcRunnerSpec>>>,
) -> RpcProcessRunnerOptions {
    RpcProcessRunnerOptions {
        allowed_providers: allowed_providers.map(|list| {
            Arc::new(move || Some(list.clone()))
                as senpi_task::child_model_scope::AllowedProvidersGetter
        }),
        engine_refuses_provider_requests: Some(Arc::new(move || engine_refuses)),
        model_scope_source: Some(Arc::new(|| {
            vec![json!({ "provider": "opencodex", "id": "gpt-6" })]
        })),
        model_admission: Some(Arc::new(move |spec: &RpcRunnerSpec| {
            seen.lock().expect("seen").push(spec.clone());
            Err(RunnerFailure::new(
                RunnerFailureKind::ChildPromptFailed,
                "stop before spawning",
            ))
        })),
        ..RpcProcessRunnerOptions::default()
    }
}

fn start_both(
    allowed_providers: Option<Vec<String>>,
    engine_refuses: bool,
) -> Vec<(&'static str, ManagedRunnerError, Vec<RpcRunnerSpec>)> {
    start_both_with_model(allowed_providers, engine_refuses, None)
}

fn start_both_with_model(
    allowed_providers: Option<Vec<String>>,
    engine_refuses: bool,
    model: Option<&str>,
) -> Vec<(&'static str, ManagedRunnerError, Vec<RpcRunnerSpec>)> {
    let seen_respawn: Arc<Mutex<Vec<RpcRunnerSpec>>> = Arc::default();
    let respawn_err = build_rpc_respawn_runner(capture_options(
        allowed_providers.clone(),
        engine_refuses,
        Arc::clone(&seen_respawn),
    ))
    .start(&RpcRunnerSpec {
        task_id: "st_characterize".to_string(),
        cwd: "/project".to_string(),
        state_dir: "/state/children/st_characterize".to_string(),
        prompt: "characterize".to_string(),
        parent_session_id: Some("parent".to_string()),
        root_session_id: Some("parent".to_string()),
        model: model.map(str::to_string),
        ..RpcRunnerSpec::default()
    })
    .err()
    .expect("respawn returns error");

    let seen_fresh: Arc<Mutex<Vec<RpcRunnerSpec>>> = Arc::default();
    let fresh_err = build_process_runner(capture_options(
        allowed_providers,
        engine_refuses,
        Arc::clone(&seen_fresh),
    ))
    .start(&ManagedStartSpec {
        task_id: "st_characterize".to_string(),
        cwd: "/project".to_string(),
        state_dir: "/state/children/st_characterize".to_string(),
        prompt: "characterize".to_string(),
        depth: 1,
        parent_session_id: "parent".to_string(),
        root_session_id: "parent".to_string(),
        model: model.map(str::to_string),
        ..ManagedStartSpec::default()
    })
    .err()
    .expect("fresh returns error");

    vec![
        (
            "respawned",
            respawn_err,
            seen_respawn.lock().expect("seen").clone(),
        ),
        (
            "spawned fresh",
            fresh_err,
            seen_fresh.lock().expect("seen").clone(),
        ),
    ]
}

#[test]
fn given_allowlist_on_non_enforcing_engine_when_process_child_starts_or_respawns_then_it_is_refused_before_spawn()
 {
    for (path, err, seen) in start_both(Some(vec!["opencodex".to_string()]), false) {
        match err {
            ManagedRunnerError::Runner(failure) => {
                assert_eq!(failure.kind, RunnerFailureKind::ModelUnavailable, "{path}");
                assert!(
                    failure.message.contains("cannot refuse a provider request"),
                    "{path}: {}",
                    failure.message
                );
            }
            other => panic!("{path}: unexpected error {other:?}"),
        }
        assert!(seen.is_empty(), "{path}: must not reach spawn");
    }
}

#[test]
fn given_no_allowlist_on_non_enforcing_engine_when_process_child_starts_or_respawns_then_it_reaches_spawn_without_ancestry_demand()
 {
    for (path, err, seen) in start_both(None, false) {
        assert!(
            err.to_string().contains("stop before spawning"),
            "{path}: {err}"
        );
        assert_eq!(
            seen.iter()
                .map(|spec| spec.require_ancestry)
                .collect::<Vec<_>>(),
            vec![false],
            "{path}"
        );
    }
}

#[test]
fn given_allowlist_on_enforcing_engine_when_process_child_starts_or_respawns_then_launch_demands_ancestry()
 {
    for (path, err, seen) in start_both(Some(vec!["opencodex".to_string()]), true) {
        assert!(
            err.to_string().contains("stop before spawning"),
            "{path}: {err}"
        );
        assert_eq!(
            seen.iter()
                .map(|spec| spec.require_ancestry)
                .collect::<Vec<_>>(),
            vec![true],
            "{path}"
        );
    }
}

#[test]
fn given_a_model_outside_the_list_when_a_process_child_is_spawned_or_respawned_then_it_is_refused_before_anything_spawns()
 {
    let unlisted = "opengateway/deepseek/deepseek-v4-pro";
    for (path, err, seen) in
        start_both_with_model(Some(vec!["opencodex".to_string()]), true, Some(unlisted))
    {
        match err {
            ManagedRunnerError::Runner(failure) => {
                assert_eq!(failure.kind, RunnerFailureKind::ModelUnavailable, "{path}");
                assert!(
                    failure.message.contains("\"opengateway\""),
                    "{path}: {}",
                    failure.message
                );
                assert!(
                    failure.message.contains(unlisted),
                    "{path}: {}",
                    failure.message
                );
                assert!(
                    failure.message.contains("task.allowedProviders"),
                    "{path}: {}",
                    failure.message
                );
            }
            other => panic!("{path}: unexpected error {other:?}"),
        }
        assert!(seen.is_empty(), "{path}: must not reach spawn");
    }
}

#[test]
fn given_a_model_on_the_list_when_a_process_child_is_spawned_or_respawned_then_it_reaches_the_spawn()
 {
    for (path, err, seen) in start_both_with_model(
        Some(vec!["opencodex".to_string()]),
        true,
        Some("opencodex/gpt-6"),
    ) {
        assert!(
            err.to_string().contains("stop before spawning"),
            "{path}: {err}"
        );
        assert_eq!(
            seen.iter()
                .map(|spec| spec.model.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("opencodex/gpt-6")],
            "{path}"
        );
    }
}
