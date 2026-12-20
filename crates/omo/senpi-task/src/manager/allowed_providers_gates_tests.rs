//! Port of `packages/senpi-task/src/manager/allowed-providers-gates.test.ts` (`omo#10378`, `#16403`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;

use crate::child_model_scope::{AllowedProvidersGetter, AvailableModels, ChildModelScopeRegistry};
use crate::host::HostError;
use crate::provider_request_gate::{
    CompactionCancellation, DELEGATION_REFUSED_ENGINE_CANNOT_ENFORCE_ERROR,
    PROVIDER_REQUEST_REFUSED_ERROR, ProviderRequestModel,
};
use crate::runners::RunnerFailureKind;
use crate::runners::in_process::child_loader::{
    ChildResourceLoaderOptions, create_child_resource_loader,
};
use crate::runners::in_process::child_options::ChildSessionOptions;
use crate::runners::in_process::session_manager::ChildSessionManager;
use crate::runners::in_process::{ChildSpec, InProcessRunner, InProcessRunnerOptions};

fn scope_registry() -> Arc<dyn ChildModelScopeRegistry> {
    Arc::new(AvailableModels(vec![
        json!({ "provider": "opencodex", "id": "glm-5.3" }),
        json!({ "provider": "opengateway", "id": "deepseek/deepseek-v4-pro" }),
    ]))
}

fn capture_child_options(allowed: AllowedProvidersGetter) -> ChildSessionOptions {
    let dir = tempfile::tempdir().expect("tempdir");
    let captured: Arc<Mutex<Option<ChildSessionOptions>>> = Arc::default();
    let sink = Arc::clone(&captured);
    let runner = InProcessRunner::new(InProcessRunnerOptions {
        shared_parent_tools: Vec::new(),
        ui_only_tool_names: Vec::new(),
        max_depth: None,
        allowed_providers: Some(allowed),
        create_session: Arc::new(move |options| {
            *sink.lock().expect("captured") = Some(options);
            Err(HostError {
                message: "stop once the session options are built".to_string(),
            })
        }),
    });
    let _ = runner.start(&ChildSpec {
        task_id: "st_child".to_string(),
        cwd: dir.path().to_string_lossy().into_owned(),
        session_dir: Some(dir.path().join("sessions").to_string_lossy().into_owned()),
        agent_dir: Some(dir.path().join("agent").to_string_lossy().into_owned()),
        prompt: "work".to_string(),
        depth: 1,
        parent_session_id: "parent".to_string(),
        root_session_id: "parent".to_string(),
        model_scope_source: Some(scope_registry()),
        ..ChildSpec::default()
    });
    captured
        .lock()
        .expect("captured")
        .take()
        .expect("the child session options were not built")
}

fn request_outcome(
    options: &ChildSessionOptions,
    model: Option<ProviderRequestModel<'_>>,
) -> String {
    match options.check_before_provider_request(model) {
        Ok(()) => "sent".to_string(),
        Err(error) => format!("{}: {}", error.name(), error.message()),
    }
}

#[test]
fn given_a_resident_child_when_the_allowlist_narrows_between_two_requests_then_the_next_request_is_refused_with_the_engines_refusal_error()
 {
    let allowed: Arc<Mutex<Option<Vec<String>>>> = Arc::new(Mutex::new(Some(vec![
        "opencodex".to_string(),
        "opengateway".to_string(),
    ])));
    let reader = Arc::clone(&allowed);
    let options = capture_child_options(Arc::new(move || reader.lock().expect("allowed").clone()));
    let unlisted = ProviderRequestModel {
        provider: "opengateway",
        id: "deepseek/deepseek-v4-pro",
    };
    assert_eq!(request_outcome(&options, Some(unlisted)), "sent");

    *allowed.lock().expect("allowed") = Some(vec!["opencodex".to_string()]);
    let outcome = request_outcome(&options, Some(unlisted));
    assert!(
        outcome.starts_with(&format!("{PROVIDER_REQUEST_REFUSED_ERROR}: ")),
        "{outcome}"
    );
    assert!(outcome.contains("\"opengateway\""), "{outcome}");
    assert!(outcome.contains("task.allowedProviders"), "{outcome}");
    assert_eq!(
        request_outcome(
            &options,
            Some(ProviderRequestModel {
                provider: "opencodex",
                id: "glm-5.3",
            }),
        ),
        "sent"
    );
}

#[test]
fn given_an_allowlist_when_a_request_names_no_model_then_it_is_refused_and_with_no_allowlist_it_is_sent()
 {
    let gated = capture_child_options(Arc::new(|| Some(vec!["opencodex".to_string()])));
    let outcome = request_outcome(&gated, None);
    assert!(
        outcome.starts_with(&format!("{PROVIDER_REQUEST_REFUSED_ERROR}: ")),
        "{outcome}"
    );

    let ungated = capture_child_options(Arc::new(|| None));
    assert_eq!(request_outcome(&ungated, None), "sent");
}

#[test]
fn given_a_resumed_in_process_child_when_the_allowlist_narrows_then_its_gate_refuses_unlisted_requests()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    let session_dir = dir.path().join("sessions");
    let session = ChildSessionManager::create(
        &dir.path().to_string_lossy(),
        &session_dir.to_string_lossy(),
    )
    .expect("session");
    session
        .append_message(&json!({ "role": "user", "content": "prior" }))
        .expect("header");

    let allowed: Arc<Mutex<Option<Vec<String>>>> = Arc::new(Mutex::new(Some(vec![
        "opencodex".to_string(),
        "opengateway".to_string(),
    ])));
    let reader = Arc::clone(&allowed);
    let captured: Arc<Mutex<Option<ChildSessionOptions>>> = Arc::default();
    let sink = Arc::clone(&captured);
    let runner = InProcessRunner::new(InProcessRunnerOptions {
        shared_parent_tools: Vec::new(),
        ui_only_tool_names: Vec::new(),
        max_depth: None,
        allowed_providers: Some(Arc::new(move || reader.lock().expect("allowed").clone())),
        create_session: Arc::new(move |options| {
            *sink.lock().expect("captured") = Some(options);
            Err(HostError {
                message: "stop after building resumed options".to_string(),
            })
        }),
    });
    let _ = runner.resume(
        &ChildSpec {
            task_id: "st_resumed".to_string(),
            cwd: dir.path().to_string_lossy().into_owned(),
            session_dir: Some(session_dir.to_string_lossy().into_owned()),
            depth: 1,
            parent_session_id: "parent".to_string(),
            root_session_id: "parent".to_string(),
            model_scope_source: Some(scope_registry()),
            ..ChildSpec::default()
        },
        session.session_file(),
    );
    let options = captured
        .lock()
        .expect("captured")
        .take()
        .expect("resumed options");
    let unlisted = ProviderRequestModel {
        provider: "opengateway",
        id: "deepseek/deepseek-v4-pro",
    };
    assert_eq!(request_outcome(&options, Some(unlisted)), "sent");

    *allowed.lock().expect("allowed") = Some(vec!["opencodex".to_string()]);
    let outcome = request_outcome(&options, Some(unlisted));
    assert!(
        outcome.starts_with(&format!("{PROVIDER_REQUEST_REFUSED_ERROR}: ")),
        "{outcome}"
    );
}

#[test]
fn given_an_engine_that_cannot_refuse_when_in_process_child_starts_or_resumes_under_allowlist_then_it_is_refused_before_session_create()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    let session_dir = dir.path().join("sessions");
    let session = ChildSessionManager::create(
        &dir.path().to_string_lossy(),
        &session_dir.to_string_lossy(),
    )
    .expect("session");
    session
        .append_message(&json!({ "role": "user", "content": "prior" }))
        .expect("header");

    let create_calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&create_calls);
    let runner = InProcessRunner::new(InProcessRunnerOptions {
        shared_parent_tools: Vec::new(),
        ui_only_tool_names: Vec::new(),
        max_depth: None,
        allowed_providers: Some(Arc::new(|| Some(vec!["opencodex".to_string()]))),
        create_session: Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Err(HostError {
                message: "must not be called".to_string(),
            })
        }),
    })
    .with_engine_refuses_provider_requests(Arc::new(|| false));
    let spec = ChildSpec {
        task_id: "st_cannot_enforce".to_string(),
        cwd: dir.path().to_string_lossy().into_owned(),
        session_dir: Some(session_dir.to_string_lossy().into_owned()),
        prompt: "work".to_string(),
        depth: 1,
        parent_session_id: "parent".to_string(),
        root_session_id: "parent".to_string(),
        model_scope_source: Some(scope_registry()),
        ..ChildSpec::default()
    };

    let start_err = runner.start(&spec).err().expect("start refused");
    assert_eq!(start_err.kind(), RunnerFailureKind::ModelUnavailable);
    assert!(
        start_err.cause.as_ref().is_some_and(|cause| cause
            .message
            .contains(DELEGATION_REFUSED_ENGINE_CANNOT_ENFORCE_ERROR)),
        "{start_err:?}"
    );

    let resume_err = runner
        .resume(&spec, session.session_file())
        .err()
        .expect("resume refused");
    assert_eq!(resume_err.kind(), RunnerFailureKind::ModelUnavailable);
    assert!(
        resume_err.cause.as_ref().is_some_and(|cause| cause
            .message
            .contains(DELEGATION_REFUSED_ENGINE_CANNOT_ENFORCE_ERROR)),
        "{resume_err:?}"
    );
    assert_eq!(create_calls.load(Ordering::SeqCst), 0);

    let ungated_calls = Arc::new(AtomicUsize::new(0));
    let ungated_counter = Arc::clone(&ungated_calls);
    let ungated = InProcessRunner::new(InProcessRunnerOptions {
        shared_parent_tools: Vec::new(),
        ui_only_tool_names: Vec::new(),
        max_depth: None,
        allowed_providers: Some(Arc::new(|| None)),
        create_session: Arc::new(move |_| {
            ungated_counter.fetch_add(1, Ordering::SeqCst);
            Err(HostError {
                message: "reached session create".to_string(),
            })
        }),
    })
    .with_engine_refuses_provider_requests(Arc::new(|| false));
    let _ = ungated.start(&spec);
    assert_eq!(ungated_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn given_child_loader_when_refused_then_abort_turn_and_stop_compaction_run_and_compaction_cancels_when_engine_cannot_enforce()
 {
    let aborts = Arc::new(AtomicUsize::new(0));
    let compactions_stopped = Arc::new(AtomicUsize::new(0));
    let stop_counter = Arc::clone(&compactions_stopped);
    let gate = create_child_resource_loader(ChildResourceLoaderOptions {
        allowed_providers: Some(Arc::new(|| Some(vec!["opencodex".to_string()]))),
        engine_refuses_provider_requests: Some(Arc::new(|| false)),
        stop_compaction: Some(Arc::new(move || {
            stop_counter.fetch_add(1, Ordering::SeqCst);
        })),
        on_provider_request: None,
    });
    let abort_counter = Arc::clone(&aborts);
    let abort_cb: &dyn Fn() = &move || {
        abort_counter.fetch_add(1, Ordering::SeqCst);
    };
    let err = gate
        .check_before_provider_request_with_abort(
            Some(ProviderRequestModel {
                provider: "opencodex",
                id: "glm-5.3",
            }),
            Some(abort_cb),
        )
        .expect_err("engine cannot enforce");
    assert_eq!(err.name(), DELEGATION_REFUSED_ENGINE_CANNOT_ENFORCE_ERROR);
    assert_eq!(aborts.load(Ordering::SeqCst), 1);
    assert_eq!(compactions_stopped.load(Ordering::SeqCst), 1);
    assert_eq!(
        gate.check_session_before_compact(),
        Some(CompactionCancellation { cancel: true })
    );
}
