//! senpi print-mode.ts `bindExtensions({ onError })` (senpi#4990): a handler that fails inside a real print
//! run reaches the mode's error writer as the calm notice, and the stack stays out of it.
use maho_ai::providers::faux::{
    FauxAssistantMessageOptions, RegisterFauxProviderOptions, faux_assistant_message, faux_provider,
};
use maho_core::{
    agent_session::ExtensionBindings,
    model_runtime::{CreateModelRuntimeOptions, ModelRuntime},
    sdk::{CreateAgentSessionOptions, NoToolsMode, create_agent_session},
    session_manager::SessionManager,
    settings_manager::{InMemorySettingsStorage, SettingsManager},
};
use maho_ext_api::{EventKind, ExtensionFailure, ExtensionMode, SourceInfo};
use maho_ext_host::loader::NativeAsyncExtensionFactory;
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn a_failing_handler_in_a_print_run_reaches_the_error_writer_without_its_stack() {
    let temp = tempfile::tempdir().expect("temp dir");
    let cwd = temp.path().to_string_lossy().into_owned();
    let provider = faux_provider(RegisterFauxProviderOptions {
        api: Some("faux".into()),
        tokens_per_second: Some(0.),
        ..Default::default()
    })
    .expect("valid faux provider");
    let model = provider.get_model(Some("faux-1")).expect("faux model");
    provider.set_responses(vec![
        faux_assistant_message(
            "print ok",
            FauxAssistantMessageOptions {
                timestamp: Some(0),
                ..Default::default()
            },
        )
        .into(),
    ]);
    let credentials = maho_core::auth_storage::AuthStorage::in_memory(Default::default());
    credentials
        .set(
            &model.provider,
            Some(serde_json::json!({"type":"api_key","key":"faux-test"})),
        )
        .expect("faux credential");
    let runtime = ModelRuntime::create_sync(CreateModelRuntimeOptions {
        models_path: Some(temp.path().join("models.json")),
        auth_path: Some(temp.path().join("auth.json")),
        credentials: Some(Arc::new(credentials)),
        providers: Some(vec![provider.provider]),
        ..Default::default()
    })
    .expect("valid model runtime");
    let failing = NativeAsyncExtensionFactory {
        path: "/opt/app/flaky-ext.js".into(),
        source_info: SourceInfo::default(),
        factory: Arc::new(|api| {
            Box::pin(async move {
                api.on(
                    EventKind::BeforeAgentStart,
                    Arc::new(|_, _| {
                        Box::pin(async {
                            let mut failure = ExtensionFailure::new(
                                "could not read /home/someone/state/cache.json",
                            );
                            failure.stack = Some(
                                "Error: could not read\n    at secretFrame (flaky-ext.js:9:9)"
                                    .into(),
                            );
                            Err(failure)
                        })
                    }),
                );
                Ok(())
            })
        }),
    };
    let session = create_agent_session(CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(cwd.clone()),
        model_runtime: Some(runtime),
        model: Some(model),
        session_manager: Some(SessionManager::in_memory(&cwd, None, None)),
        settings_manager: Some(SettingsManager::from_storage(
            Box::new(InMemorySettingsStorage::default()),
            false,
        )),
        no_tools: Some(NoToolsMode::All),
        auto_title_sessions: Some(false),
        extension_factories: vec![failing],
        ..Default::default()
    })
    .await
    .expect("session")
    .session;
    let written = Arc::new(Mutex::new(String::new()));
    let sink = written.clone();
    session
        .bind_extensions(ExtensionBindings {
            mode: Some(ExtensionMode::Print),
            on_error: Some(maho_rpc::print_mode::extension_error_printer(move |text| {
                sink.lock().expect("writer lock").push_str(text)
            })),
            ..Default::default()
        })
        .await;
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let code = maho_rpc::print_mode::run_print_session(
        &session,
        false,
        Some(("first".into(), vec![], vec![])),
        &[],
        &mut output,
        &mut diagnostics,
    )
    .await
    .expect("print run");
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&diagnostics));
    assert_eq!(output, b"print ok\n");
    let written = written.lock().expect("writer lock").clone();
    assert!(written.contains("flaky-ext"), "{written}");
    assert!(written.contains("cache.json"), "{written}");
    assert!(!written.contains("someone"), "{written}");
    assert!(!written.contains("secretFrame"), "{written}");
}
