//! Port of `packages/senpi-task/src/runners/rpc-process-allowed-providers.test.ts` (`omo#10378`, `#16403` F2).

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use crate::runners::rpc_process::{RpcProcessRunner, RpcProcessRunnerOptions};
use crate::runners::types::RpcRunnerSpec;
use crate::runners::{RunnerFailure, RunnerFailureKind};

fn child_spec(owner: &str) -> (tempfile::TempDir, RpcRunnerSpec) {
    let dir = tempfile::tempdir().expect("tempdir");
    let task_id = "st_dagchild";
    fs::create_dir_all(dir.path().join("tasks")).expect("tasks dir");
    fs::create_dir_all(dir.path().join("children").join(task_id)).expect("child dir");
    let record = if owner == "dag" {
        json!({ "owner": { "kind": "dag", "runId": "run-1" } })
    } else {
        json!({})
    };
    fs::write(
        dir.path().join("tasks").join(format!("{task_id}.json")),
        record.to_string(),
    )
    .expect("record");
    let spec = RpcRunnerSpec {
        task_id: task_id.to_string(),
        cwd: dir.path().to_string_lossy().into_owned(),
        state_dir: dir
            .path()
            .join("children")
            .join(task_id)
            .to_string_lossy()
            .into_owned(),
        prompt: "work".to_string(),
        root_session_id: Some("parent".to_string()),
        model: Some("opencodex/gpt-6".to_string()),
        extensions: Some(vec![
            "/omo/omo.js".to_string(),
            "/provider/ext.js".to_string(),
        ]),
        ..RpcRunnerSpec::default()
    };
    (dir, spec)
}

fn build_runner(
    allowed: Option<Vec<String>>,
    admitted: Arc<AtomicUsize>,
    spawned: Arc<AtomicUsize>,
) -> RpcProcessRunner {
    RpcProcessRunner::new(RpcProcessRunnerOptions {
        allowed_providers: allowed.map(|list| {
            Arc::new(move || Some(list.clone())) as crate::child_model_scope::AllowedProvidersGetter
        }),
        model_scope_source: Some(Arc::new(|| {
            vec![json!({ "provider": "opencodex", "id": "gpt-6" })]
        })),
        model_admission: Some(Arc::new(move |_| {
            admitted.fetch_add(1, Ordering::SeqCst);
            Err(RunnerFailure::new(
                RunnerFailureKind::ChildPromptFailed,
                "stop before spawning",
            ))
        })),
        spawn_child: Some(Arc::new(move |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            panic!("stop at spawn")
        })),
        ..RpcProcessRunnerOptions::default()
    })
}

#[test]
fn given_the_list_set_when_a_dag_owned_child_starts_then_it_is_refused_before_anything_spawns() {
    let (_dir, spec) = child_spec("dag");
    let admitted = Arc::new(AtomicUsize::new(0));
    let spawned = Arc::new(AtomicUsize::new(0));
    let runner = build_runner(
        Some(vec!["opencodex".to_string()]),
        Arc::clone(&admitted),
        Arc::clone(&spawned),
    );
    let failure = runner.start(&spec).err().expect("dag child refused");
    assert_eq!(failure.kind, RunnerFailureKind::ModelUnavailable);
    assert!(
        failure.message.contains("without the omo extension"),
        "{}",
        failure.message
    );
    assert_eq!(admitted.load(Ordering::SeqCst), 0);
    assert_eq!(spawned.load(Ordering::SeqCst), 0);
}

#[test]
fn given_ordinary_child_with_list_or_dag_child_without_list_when_it_starts_then_it_reaches_launch()
{
    for (label, allowed, owner) in [
        (
            "the list set and an ordinary child",
            Some(vec!["opencodex".to_string()]),
            "session",
        ),
        ("no list and a DAG-owned child", None, "dag"),
    ] {
        let (_dir, spec) = child_spec(owner);
        let admitted = Arc::new(AtomicUsize::new(0));
        let spawned = Arc::new(AtomicUsize::new(0));
        let runner = build_runner(allowed, Arc::clone(&admitted), Arc::clone(&spawned));
        let failure = runner.start(&spec).err().expect("stopped at admission");
        assert!(
            failure.message.contains("stop before spawning"),
            "{label}: {}",
            failure.message
        );
        assert_eq!(admitted.load(Ordering::SeqCst), 1, "{label}");
        assert_eq!(spawned.load(Ordering::SeqCst), 0, "{label}");
    }
}

#[test]
fn given_the_list_set_when_spawn_cannot_record_ancestry_then_start_fails_before_spawning() {
    let (_dir, spec) = child_spec("session");
    let spawned = Arc::new(AtomicUsize::new(0));
    let spawned_count = Arc::clone(&spawned);
    let runner = RpcProcessRunner::new(RpcProcessRunnerOptions {
        allowed_providers: Some(Arc::new(|| Some(vec!["opencodex".to_string()]))),
        model_scope_source: Some(Arc::new(|| {
            vec![json!({ "provider": "opencodex", "id": "gpt-6" })]
        })),
        model_admission: Some(Arc::new(|_| Ok(()))),
        build_spawn: Some(Arc::new(|spec| {
            crate::runners::rpc::process::RpcSpawnDescriptor {
                command: "senpi".to_string(),
                args: vec!["--mode".to_string(), "rpc".to_string()],
                cwd: spec.cwd.clone(),
                env: Default::default(),
                ..Default::default()
            }
        })),
        spawn_child: Some(Arc::new(move |_| {
            spawned_count.fetch_add(1, Ordering::SeqCst);
            panic!("must not spawn without --spawned-by when require_ancestry is set")
        })),
        ..RpcProcessRunnerOptions::default()
    });
    let failure = runner
        .start(&spec)
        .err()
        .expect("unrecorded ancestry refused");
    assert_eq!(failure.kind, RunnerFailureKind::ModelUnavailable);
    assert!(
        failure.message.contains("--spawned-by"),
        "{}",
        failure.message
    );
    assert_eq!(spawned.load(Ordering::SeqCst), 0);
}
