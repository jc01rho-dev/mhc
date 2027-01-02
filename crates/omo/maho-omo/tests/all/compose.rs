use crate::support::{FakeComponent, command_names, manual_runtime_options, new_api, test_context};
use maho_ext_api::{
    EventKind, Extension, ExtensionApi, ExtensionEvent, FlagValue, InputEvent, InputSource,
    JsonValue,
};
use maho_omo::{LogLevel, OMO_DISABLED_FLAG, OmoExtension, OmoSenpiComponent, RecordingLogger};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[test]
fn enabled_components_preserve_tools_commands_and_lifecycle_handlers() {
    let logger = Arc::new(RecordingLogger::new());
    let extension = OmoExtension::with_options(
        vec![
            OmoSenpiComponent::new(
                "alpha",
                Box::new(FakeComponent::new(|api| {
                    api.register_tool(crate::support::fake_tool("alpha_tool"));
                    api.on(
                        maho_ext_api::EventKind::SessionStart,
                        Arc::new(|_, _| Box::pin(async { Ok(maho_ext_api::EventResult::None) })),
                    );
                })),
            ),
            OmoSenpiComponent::new(
                "beta",
                Box::new(FakeComponent::new(|api| {
                    api.register_command(
                        "beta",
                        None,
                        None,
                        Arc::new(|_, _| Box::pin(async { Ok(()) })),
                    );
                })),
            ),
        ],
        manual_runtime_options(logger),
        Default::default(),
    );
    let mut api = new_api();
    extension.register(&mut api);
    assert_eq!(crate::support::tool_names(&api), ["alpha_tool"]);
    assert_eq!(command_names(&api), ["beta"]);
    assert_eq!(
        api.registered.handlers[&maho_ext_api::EventKind::SessionStart].len(),
        2
    );
    let runtime = extension.runtime().expect("runtime");
    assert_eq!(runtime.captured_tools()[0].name, "alpha_tool");
    assert_eq!(
        runtime.context().get_flag(OMO_DISABLED_FLAG),
        Some(FlagValue::Boolean(false))
    );
}

#[test]
fn top_level_disable_skips_components_and_logs_once() {
    let logger = Arc::new(RecordingLogger::new());
    let extension = OmoExtension::with_options(
        vec![OmoSenpiComponent::new(
            "alpha",
            Box::new(FakeComponent::new(|_| panic!("disabled component"))),
        )],
        manual_runtime_options(logger.clone()),
        Default::default(),
    );
    let mut api = new_api();
    api.set_flag(OMO_DISABLED_FLAG, FlagValue::Boolean(true));
    extension.register(&mut api);
    assert!(extension.runtime().is_none());
    assert!(api.registered.tools.is_empty());
    let entries = logger.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].level, LogLevel::Info);
}

#[test]
fn disabled_env_skips_components_like_the_flag() {
    let logger = Arc::new(RecordingLogger::new());
    let provisioning = maho_omo::ProvisioningOptions {
        env: Some(Arc::new(|name: &str| {
            (name == maho_omo::OMO_SENPI_DISABLED_ENV).then(|| "1".to_owned())
        })),
        ..Default::default()
    };
    let extension = OmoExtension::with_options(
        vec![OmoSenpiComponent::new(
            "alpha",
            Box::new(FakeComponent::new(|_| panic!("disabled component"))),
        )],
        manual_runtime_options(logger),
        provisioning,
    );
    let mut api = new_api();
    extension.register(&mut api);
    assert!(extension.runtime().is_none());
    assert!(api.registered.tools.is_empty());
}

#[test]
fn a_reflection_child_keeps_its_write_confinement_with_omo_disabled() {
    let logger = Arc::new(RecordingLogger::new());
    let provisioning = maho_omo::ProvisioningOptions {
        env: Some(Arc::new(|name: &str| {
            (name == maho_omo::OMO_SENPI_DISABLED_ENV || name == "SENPI_MEMORY_REFLECTION")
                .then(|| "1".to_owned())
        })),
        ..Default::default()
    };
    let extension =
        OmoExtension::with_options(vec![], manual_runtime_options(logger), provisioning);
    let mut api = new_api();
    extension.register(&mut api);
    assert!(extension.runtime().is_none());
    assert_eq!(api.registered.filesystem_policies.len(), 1);
}

#[test]
fn components_receive_one_runtime_and_see_earlier_captured_tools() {
    let shared = Arc::new(Mutex::new(Vec::new()));
    let first = shared.clone();
    let second = shared.clone();
    let extension = OmoExtension::new(vec![
        OmoSenpiComponent::from_context_register("first", move |api, runtime| {
            first
                .lock()
                .unwrap()
                .push(runtime.context().idle_coordinator.clone());
            api.register_tool(crate::support::fake_tool("first"));
        }),
        OmoSenpiComponent::from_context_register("second", move |_, runtime| {
            assert_eq!(runtime.captured_tools()[0].name, "first");
            second
                .lock()
                .unwrap()
                .push(runtime.context().idle_coordinator.clone());
        }),
    ]);
    let mut api = crate::support::new_api();
    extension.register(&mut api);
    let shared = shared.lock().unwrap();
    assert_eq!(shared.len(), 2);
    assert!(Arc::ptr_eq(&shared[0], &shared[1]));
}

#[test]
fn disabled_reregistration_clears_the_previous_runtime() {
    let extension = OmoExtension::new(Vec::new());
    let mut api = crate::support::new_api();
    extension.register(&mut api);
    assert!(extension.runtime().is_some());
    api.set_flag(OMO_DISABLED_FLAG, FlagValue::Boolean(true));
    extension.register(&mut api);
    assert!(extension.runtime().is_none());
}

#[test]
fn a_failed_component_registration_keeps_its_error_identity_without_duplicating_the_mount() {
    let recording = Arc::new(RecordingLogger::new());
    let extension = OmoExtension::with_options(
        vec![
            OmoSenpiComponent::new(
                "boom",
                Box::new(FakeComponent::new(|_: &mut ExtensionApi| {
                    panic!("boom registration failed")
                })),
            ),
            OmoSenpiComponent::new(
                "survivor",
                Box::new(FakeComponent::new(|api: &mut ExtensionApi| {
                    api.register_command(
                        "survivor",
                        Some("slot".to_owned()),
                        None,
                        Arc::new(|_, _| Box::pin(async { Ok(()) })),
                    );
                })),
            ),
        ],
        manual_runtime_options(recording.clone()),
        Default::default(),
    );

    let mut api = new_api();
    extension.register(&mut api);

    // The failed component keeps its own identity in the structured log...
    let errors: Vec<_> = recording
        .entries()
        .into_iter()
        .filter(|entry| entry.level == LogLevel::Error)
        .collect();
    assert_eq!(errors.len(), 1, "exactly one registration failure logged");
    let details = errors[0]
        .details
        .as_ref()
        .expect("structured failure details");
    assert_eq!(details["component"], "boom");
    assert_eq!(details["error"], "boom registration failed");

    // ...the loop continues past it, and the single retained runtime is the only mount.
    assert_eq!(command_names(&api), vec!["survivor".to_owned()]);
    let first = extension
        .runtime()
        .expect("one retained runtime after a failed component");
    extension.register(&mut api);
    let second = extension
        .runtime()
        .expect("still the same retained runtime");
    assert!(
        Arc::ptr_eq(&first, &second),
        "a failed component must not duplicate the mount"
    );
}

#[test]
fn pycache_prefix_goes_to_the_user_cache_unless_the_user_set_python_bytecode_vars() {
    let run = |set: Option<&'static str>| {
        let logger = Arc::new(RecordingLogger::new());
        let provisioning = maho_omo::ProvisioningOptions {
            env: Some(Arc::new(move |name: &str| match name {
                "XDG_CACHE_HOME" | "LOCALAPPDATA" => Some("/cache".to_owned()),
                n if Some(n) == set => Some(String::new()),
                _ => None,
            })),
            ..Default::default()
        };
        let extension =
            OmoExtension::with_options(Vec::new(), manual_runtime_options(logger), provisioning);
        let mut api = new_api();
        extension.register(&mut api);
        extension.environment().get("PYTHONPYCACHEPREFIX").cloned()
    };
    let expected = std::path::Path::new("/cache")
        .join("omo-senpi")
        .join("pycache");
    assert_eq!(run(None), Some(expected.to_string_lossy().into_owned()));
    assert_eq!(run(Some("PYTHONDONTWRITEBYTECODE")), None);
    assert_eq!(run(Some("PYTHONPYCACHEPREFIX")), None);
}

/// Moves the paused clock forward and lets the tasks the timers woke run.
async fn tick(duration: Duration) {
    tokio::time::sleep(duration).await;
    tokio::task::yield_now().await;
}

fn startup_gate_extension() -> (OmoExtension, ExtensionApi) {
    // The bytecode prune is deferred on the same startup gate; disabling it keeps the gate under
    // test free of unrelated work.
    let provisioning = maho_omo::ProvisioningOptions {
        env: Some(Arc::new(|name: &str| {
            (name == "PYTHONDONTWRITEBYTECODE").then(|| "1".to_owned())
        })),
        ..Default::default()
    };
    let extension = OmoExtension::with_options(
        Vec::new(),
        manual_runtime_options(Arc::new(RecordingLogger::new())),
        provisioning,
    );
    let mut api = new_api();
    extension.register(&mut api);
    (extension, api)
}

/// Queues one deferred task on the composition's startup gate and returns its run counter.
fn schedule_startup_work(extension: &OmoExtension) -> Arc<AtomicUsize> {
    let count = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&count);
    extension
        .runtime()
        .expect("runtime")
        .startup_deferral()
        .schedule(Box::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
        }));
    count
}

#[tokio::test(start_paused = true)]
async fn the_input_handler_restarts_the_quiet_wait_instead_of_opening_the_gate() {
    let (extension, api) = startup_gate_extension();
    let count = schedule_startup_work(&extension);
    tick(Duration::from_millis(500)).await;
    assert_eq!(count.load(Ordering::SeqCst), 0);

    let context = test_context("compose-startup-wiring");
    let mut event = ExtensionEvent::Input(InputEvent {
        input_id: "i-1".to_owned(),
        text: "hello".to_owned(),
        images: None,
        source: InputSource::Interactive,
        streaming_behavior: None,
    });
    let handlers = api.registered.handlers[&EventKind::Input].clone();
    assert_eq!(handlers.len(), 1, "the composition wires one input handler");
    for handler in handlers {
        assert!(handler(&mut event, &context).await.is_ok());
    }
    assert_eq!(
        count.load(Ordering::SeqCst),
        0,
        "an input restarts the quiet wait and never opens the gate itself"
    );

    // The 750 ms quiet wait would have opened the gate at 750 ms; the input moved it to 1250 ms.
    tick(Duration::from_millis(400)).await;
    assert_eq!(count.load(Ordering::SeqCst), 0);
    tick(Duration::from_millis(400)).await;
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn the_before_provider_request_handler_opens_the_gate_on_the_next_macrotask() {
    let (extension, api) = startup_gate_extension();
    let count = schedule_startup_work(&extension);
    tick(Duration::from_millis(100)).await;
    assert_eq!(count.load(Ordering::SeqCst), 0);

    let context = test_context("compose-startup-wiring");
    let mut event = ExtensionEvent::BeforeProviderRequest {
        payload: JsonValue::Null,
        model: None,
        headers: None,
    };
    let handlers = api.registered.handlers[&EventKind::BeforeProviderRequest].clone();
    assert_eq!(
        handlers.len(),
        1,
        "the composition wires one before_provider_request handler"
    );
    for handler in handlers {
        assert!(handler(&mut event, &context).await.is_ok());
    }
    assert_eq!(
        count.load(Ordering::SeqCst),
        0,
        "the gate opens one macrotask after the request, not inside the handler"
    );
    tick(Duration::from_millis(1)).await;
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn before_agent_start_is_not_wired_to_the_startup_gate() {
    let (_extension, api) = startup_gate_extension();
    assert!(
        !api.registered
            .handlers
            .contains_key(&EventKind::BeforeAgentStart),
        "before_agent_start must not open the startup gate"
    );
}
