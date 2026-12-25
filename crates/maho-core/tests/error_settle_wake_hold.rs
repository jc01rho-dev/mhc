use std::sync::Arc;
use std::time::Duration;

use maho_ai::providers::faux::{
    FauxAssistantMessageOptions, FauxModelDefinition, FauxProviderHandle,
    RegisterFauxProviderOptions, faux_assistant_message, faux_provider,
};
use maho_ai::types::StopReason;
use maho_core::agent_session::AgentSession;
use maho_ext_api::{AgentSessionEvent, CustomMessage, DeliverAs, SendMessageOptions, ToolContent};
use tokio::sync::mpsc;

const NO_RETRY_SETTINGS: &str = r#"{"retry":{"enabled":false}}"#;

struct WakeHarness {
    session: AgentSession,
    provider: FauxProviderHandle,
    settled_rx: mpsc::UnboundedReceiver<()>,
    _subscription: maho_core::agent_session::AgentSessionSubscription,
    _dir: tempfile::TempDir,
}

fn model_def(id: &str) -> FauxModelDefinition {
    FauxModelDefinition {
        id: id.to_owned(),
        name: Some(id.to_owned()),
        reasoning: Some(false),
        input: None,
        input_limits: None,
        cost: None,
        context_window: Some(128_000),
        max_tokens: Some(4_096),
    }
}

async fn create_wake_harness(
    responses: Vec<maho_ai::providers::faux::FauxResponseStep>,
) -> WakeHarness {
    let dir = tempfile::tempdir().expect("isolated SDK");
    let cwd = dir.path().to_string_lossy().into_owned();
    let provider = faux_provider(RegisterFauxProviderOptions {
        models: Some(vec![model_def("faux-primary"), model_def("faux-fallback")]),
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    provider.set_responses(responses);
    let mut runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            providers: Some(Vec::new()),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            maho_core::provider_composer::ProviderConfigInput {
                config: maho_core::model_config_schema::ModelsJsonProvider {
                    api_key: Some("fixture-auth".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("faux auth");
    let settings_manager = maho_core::settings_manager::SettingsManager::from_storage(
        Box::new(
            maho_core::settings_manager::InMemorySettingsStorage::with_global_content(
                NO_RETRY_SETTINGS.to_owned(),
            ),
        ),
        true,
    );
    let session = maho_core::sdk::create_agent_session(maho_core::sdk::CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(dir.path().join("agent").to_string_lossy().into_owned()),
        model: Some(
            provider
                .get_model(Some("faux-primary"))
                .expect("primary model"),
        ),
        model_runtime: Some(runtime),
        settings_manager: Some(settings_manager),
        session_manager: Some(maho_core::session_manager::SessionManager::in_memory(
            &cwd, None, None,
        )),
        tools: Some(Vec::new()),
        ..Default::default()
    })
    .await
    .expect("SDK session")
    .session;
    let (settled_tx, settled_rx) = mpsc::unbounded_channel();
    let subscription = session.subscribe(Arc::new(move |event| {
        if matches!(event, AgentSessionEvent::AgentSettled) {
            let _ = settled_tx.send(());
        }
    }));
    WakeHarness {
        session,
        provider,
        settled_rx,
        _subscription: subscription,
        _dir: dir,
    }
}

fn wake_message() -> CustomMessage {
    CustomMessage {
        custom_type: "omo-senpi:wake".to_owned(),
        content: vec![ToolContent::Text {
            text: "child completed".to_owned(),
            audience: None,
        }],
        display: false,
        details: None,
    }
}

fn wake_options() -> SendMessageOptions {
    SendMessageOptions {
        trigger_turn: true,
        deliver_as: Some(DeliverAs::Steer),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn engine_wake_after_error_settle_waits_for_model_switch_and_runs_on_new_model() {
    let mut harness = create_wake_harness(vec![
        faux_assistant_message(
            "",
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some("unfinished tool call".to_owned()),
                ..Default::default()
            },
        )
        .into(),
        faux_assistant_message("recovered on fallback", Default::default()).into(),
    ])
    .await;
    harness
        .session
        .set_error_settle_wake_hold_duration(Duration::from_secs(30));

    harness
        .session
        .prompt("first turn", Default::default())
        .await
        .expect("prompt completes");
    tokio::time::timeout(Duration::from_secs(5), harness.settled_rx.recv())
        .await
        .expect("first settle timeout")
        .expect("first settle event");

    harness
        .session
        .send_custom_message(wake_message(), wake_options())
        .await
        .expect("wake accepted");
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        harness.provider.get_call_log().len(),
        1,
        "engine wake must stay held until model switch or deadline"
    );

    let fallback = harness
        .provider
        .get_model(Some("faux-fallback"))
        .expect("fallback model");
    harness
        .session
        .set_session_model(fallback)
        .await
        .expect("model switch succeeds");

    tokio::time::timeout(Duration::from_secs(5), harness.settled_rx.recv())
        .await
        .expect("released wake settles well before 30s hold")
        .expect("second settle event");

    let calls = harness.provider.get_call_log();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].model_id, "faux-primary");
    assert_eq!(calls[1].model_id, "faux-fallback");
    harness.session.dispose().await;
}

#[tokio::test(flavor = "current_thread")]
async fn engine_wake_after_normal_settle_runs_immediately_without_hold() {
    let mut harness = create_wake_harness(vec![
        faux_assistant_message("normal ok", Default::default()).into(),
        faux_assistant_message("wake ok", Default::default()).into(),
    ])
    .await;
    harness
        .session
        .set_error_settle_wake_hold_duration(Duration::from_secs(30));

    harness
        .session
        .prompt("normal turn", Default::default())
        .await
        .expect("prompt completes");
    tokio::time::timeout(Duration::from_secs(5), harness.settled_rx.recv())
        .await
        .expect("first settle timeout")
        .expect("first settle event");

    harness
        .session
        .send_custom_message(wake_message(), wake_options())
        .await
        .expect("wake accepted");
    tokio::time::timeout(Duration::from_secs(5), harness.settled_rx.recv())
        .await
        .expect("normal settle must not hold engine wake")
        .expect("second settle event");

    let calls = harness.provider.get_call_log();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].model_id, "faux-primary");
    assert_eq!(calls[1].model_id, "faux-primary");
    harness.session.dispose().await;
}

#[tokio::test(flavor = "current_thread")]
async fn engine_wake_after_error_settle_aborts_cleanly_without_running() {
    let mut harness = create_wake_harness(vec![
        faux_assistant_message(
            "",
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some("stream error".to_owned()),
                ..Default::default()
            },
        )
        .into(),
        faux_assistant_message("must not run", Default::default()).into(),
    ])
    .await;
    harness
        .session
        .set_error_settle_wake_hold_duration(Duration::from_secs(30));

    harness
        .session
        .prompt("failing turn", Default::default())
        .await
        .expect("prompt completes");
    tokio::time::timeout(Duration::from_secs(5), harness.settled_rx.recv())
        .await
        .expect("first settle timeout")
        .expect("first settle event");

    harness
        .session
        .send_custom_message(wake_message(), wake_options())
        .await
        .expect("wake accepted");
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    harness.session.abort().await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    assert_eq!(harness.provider.get_call_log().len(), 1);
    harness.session.dispose().await;
}

#[tokio::test(flavor = "current_thread")]
async fn standalone_session_defaults_to_zero_hold_without_rpc_controller() {
    let mut harness = create_wake_harness(vec![
        faux_assistant_message(
            "",
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some("stream error".to_owned()),
                ..Default::default()
            },
        )
        .into(),
        faux_assistant_message("immediate wake ok", Default::default()).into(),
    ])
    .await;
    assert_eq!(
        harness.session.error_settle_wake_hold_duration(),
        Duration::ZERO
    );

    harness
        .session
        .prompt("failing turn", Default::default())
        .await
        .expect("prompt completes");
    tokio::time::timeout(Duration::from_secs(5), harness.settled_rx.recv())
        .await
        .expect("first settle timeout")
        .expect("first settle event");

    harness
        .session
        .send_custom_message(wake_message(), wake_options())
        .await
        .expect("wake accepted");
    tokio::time::timeout(Duration::from_secs(2), harness.settled_rx.recv())
        .await
        .expect("standalone session must not hold engine wake")
        .expect("second settle event");

    assert_eq!(harness.provider.get_call_log().len(), 2);
    harness.session.dispose().await;
}
