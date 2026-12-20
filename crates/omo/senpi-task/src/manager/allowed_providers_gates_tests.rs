//! Port of `packages/senpi-task/src/manager/allowed-providers-gates.test.ts` (`omo#10378`, `#16403`).

use std::sync::{Arc, Mutex};

use serde_json::json;

use crate::child_model_scope::{AllowedProvidersGetter, AvailableModels, ChildModelScopeRegistry};
use crate::host::HostError;
use crate::provider_request_gate::{PROVIDER_REQUEST_REFUSED_ERROR, ProviderRequestModel};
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
        Err(error) => format!("{}: {}", error.name(), error.message),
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
