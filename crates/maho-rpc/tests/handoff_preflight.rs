//! senpi#8057 and senpi#8061 (ledger rows 49 and 51), ported from `test/rpc-handoff-activity.test.ts`
//! ("does not park while an acknowledged prompt is still in its preflight"),
//! `test/suite/regressions/8061-admission-stall-abandon.test.ts` ("answers a failure and never starts the
//! prompt when %s stalls past the handoff grace") and `8061-acked-prompt-handoff.test.ts` (the
//! acknowledged prompt either lands in the successor's transcript or fails explicitly across a handoff).
//!
//! NATIVE-DIVERGENCE(senpi#8057): senpi answers `queued` before the preflight runs the turn, so its drain can
//! only see the still-owed prompt through `binding.pendingPrompts`. The fork answers `started` after the
//! preflight, so its `prompt` request is still in flight here as well; the session's preflight registry
//! (`prompt_preflights`) is what both drains consult, so the stated contract is the same while the prompt
//! request itself is additionally still outstanding in the fork.
//!
//! The drain-side contract these tests assert: the session is kept while the prompt is unanswered; the prompt
//! either runs here (its message in the transcript) or is abandoned with `handoff_preflight_expired` once the
//! grace passed (nothing of it recorded); the session is handed over only after that.

use maho_rpc::multi_session_host::HostCore;
use serde_json::{Value, json};
use std::sync::Arc;

const BOUND: std::time::Duration = std::time::Duration::from_secs(10);

/// The in-process host of `multi_session_host`'s own tests: faux provider, one scripted response whose turn
/// waits on `gate`, and a persisted manager at every open's `sessionPath`.
fn gated_core(
    dir: &std::path::Path,
) -> (
    Arc<HostCore>,
    tokio::sync::watch::Sender<bool>,
    tokio::sync::mpsc::UnboundedReceiver<()>,
) {
    let (gate, gate_rx) = tokio::sync::watch::channel(false);
    let (calls_tx, calls) = tokio::sync::mpsc::unbounded_channel();
    let cwd = dir.to_string_lossy().into_owned();
    let factory_cwd = cwd.clone();
    let create_runtime: maho_rpc::multi_session_host::HostRuntimeFactory = std::sync::Arc::new(
        move |profile: maho_rpc::session_registry::RpcSessionLaunchProfile| {
            let cwd = factory_cwd.clone();
            let session_path = profile.session_path;
            let gate_rx = gate_rx.clone();
            let calls_tx = calls_tx.clone();
            Box::pin(async move {
                use maho_ai::providers::faux::{
                    FauxAssistantMessageOptions, FauxTokenSize, RegisterFauxProviderOptions,
                    faux_assistant_message, faux_provider,
                };
                use maho_core::settings_manager::{InMemorySettingsStorage, SettingsManager};
                let provider = faux_provider(RegisterFauxProviderOptions {
                    api: Some("faux".to_owned()),
                    token_size: Some(FauxTokenSize {
                        min: Some(1),
                        max: Some(1),
                    }),
                    scheduler_hook: Some(std::sync::Arc::new(move || {
                        let _ = calls_tx.send(());
                        let mut gate = gate_rx.clone();
                        Box::pin(async move {
                            while !*gate.borrow_and_update() {
                                if gate.changed().await.is_err() {
                                    break;
                                }
                            }
                        })
                    })),
                    ..Default::default()
                })
                .map_err(|error| error.to_string())?;
                let model = provider
                    .get_model(Some("faux-1"))
                    .ok_or("the faux provider registers faux-1")?;
                provider.set_responses(vec![
                    faux_assistant_message("done", FauxAssistantMessageOptions::default()).into(),
                ]);
                let credentials =
                    maho_core::auth_storage::AuthStorage::in_memory(Default::default());
                credentials.set(
                    &model.provider,
                    Some(json!({"type":"api_key","key":"faux-test"})),
                )?;
                let dir = std::path::PathBuf::from(&cwd);
                let mut models = maho_core::model_runtime::ModelRuntime::create_sync(
                    maho_core::model_runtime::CreateModelRuntimeOptions {
                        models_path: Some(dir.join("models.json")),
                        auth_path: Some(dir.join("auth.json")),
                        credentials: Some(Arc::new(credentials)),
                        providers: Some(vec![provider.provider.clone()]),
                        ..Default::default()
                    },
                )
                .map_err(|error| error.to_string())?;
                models.register_provider(
                    &model.provider,
                    maho_core::provider_composer::ProviderConfigInput {
                        config: maho_core::model_config_schema::ModelsJsonProvider {
                            api_key: Some("faux-test".into()),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )?;
                let session = maho_core::sdk::create_agent_session(
                    maho_core::sdk::CreateAgentSessionOptions {
                        cwd: Some(cwd.clone()),
                        agent_dir: Some(cwd.clone()),
                        model_runtime: Some(models),
                        model: Some(model),
                        session_manager: Some(match session_path.as_deref() {
                            Some(path) => maho_core::session_manager::SessionManager::open(
                                path,
                                None,
                                Some(cwd.as_str()),
                                None,
                            )?,
                            None => maho_core::session_manager::SessionManager::in_memory(
                                &cwd, None, None,
                            ),
                        }),
                        settings_manager: Some(SettingsManager::from_storage(
                            Box::new(InMemorySettingsStorage::default()),
                            false,
                        )),
                        no_tools: Some(maho_core::sdk::NoToolsMode::All),
                        auto_title_sessions: Some(false),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|error| error.to_string())?
                .session;
                let registry = session.model_registry().clone();
                let services = maho_core::agent_session_services::AgentSessionServices {
                    cwd: cwd.clone(),
                    agent_dir: cwd,
                    auth_storage: std::sync::Arc::clone(&registry.auth_storage),
                    model_registry: registry,
                    settings_manager: SettingsManager::from_storage(
                        Box::new(InMemorySettingsStorage::default()),
                        false,
                    ),
                    diagnostics: vec![],
                };
                Ok(maho_core::agent_session_runtime::AgentSessionRuntime::new(
                    session,
                    services,
                    vec![],
                    None,
                    None,
                ))
            })
                as std::pin::Pin<
                    Box<
                        dyn std::future::Future<
                                Output = Result<
                                    maho_core::agent_session_runtime::AgentSessionRuntime,
                                    String,
                                >,
                            > + Send,
                    >,
                >
        },
    );
    let writer = std::sync::Arc::new(maho_rpc::session_event_writer::SessionWriterActor::new(
        tokio::io::sink(),
    ));
    let core = std::sync::Arc::new(HostCore::new(
        maho_rpc::multi_session_host::HostCoreOptions {
            agent_dir: dir.to_path_buf(),
            cwd,
            create_runtime,
            capabilities: Vec::new(),
            close_grace_ms: 10_000,
            on_telemetry_containment_lost: None,
        },
        writer,
    ));
    (core, gate, calls)
}

#[tokio::test]
async fn rpc_started_response_precedes_provider_completion_and_carries_turn_identity() {
    let temp = tempfile::tempdir().unwrap();
    let (core, gate, mut calls) = gated_core(temp.path());
    let mut client = peer(&core, "c");
    let session_path = temp.path().join("rpc-started.jsonl");
    let session_id = open_session(&core, &mut client, &session_path).await;
    let input_core = core.clone();
    let input = tokio::spawn(async move {
        input_core.handle(Some("c"), &json!({"id":"start", "type":"prompt", "sessionId":session_id, "message":"identity", "clientMessageId":"message-1", "clientTurnId":"turn-1"}).to_string()).await
    });
    let response = reply_to(&mut client, "start").await;
    assert_eq!(response["data"]["disposition"], "started");
    assert_eq!(response["data"]["clientTurnId"], "turn-1");
    tokio::time::timeout(BOUND, calls.recv())
        .await
        .unwrap()
        .expect("provider entered");
    gate.send(true).unwrap();
    tokio::time::timeout(BOUND, input)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let raw = std::fs::read_to_string(session_path).unwrap();
    assert!(
        raw.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|entry| entry["message"]["role"] == "user"
                && entry["message"]["clientMessageId"] == "message-1"
                && entry["message"]["clientTurnId"] == "turn-1")
    );
}

#[tokio::test]
async fn rpc_when_idle_start_for_both_modes_starts_and_answers_before_completion() {
    for (kind, expected) in [("steer", "steer"), ("follow_up", "follow_up")] {
        let temp = tempfile::tempdir().unwrap();
        let (core, gate, mut calls) = gated_core(temp.path());
        let mut client = peer(&core, "c");
        let session_path = temp.path().join("rpc-idle.jsonl");
        let session_id = open_session(&core, &mut client, &session_path).await;
        let input_core = core.clone();
        let input = tokio::spawn(async move {
            input_core.handle(Some("c"), &json!({"id":"start", "type":kind, "whenIdle":"start", "sessionId":session_id, "message":"start now", "clientMessageId":"idle-1", "clientTurnId":"idle-turn"}).to_string()).await
        });
        let response = reply_to(&mut client, "start").await;
        assert_eq!(response["command"], expected);
        assert_eq!(response["data"]["disposition"], "started");
        assert_eq!(response["data"]["clientTurnId"], "idle-turn");
        tokio::time::timeout(BOUND, calls.recv())
            .await
            .unwrap()
            .expect("provider entered");
        gate.send(true).unwrap();
        tokio::time::timeout(BOUND, input)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let raw = std::fs::read_to_string(session_path).unwrap();
        assert!(
            raw.lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|entry| entry["message"]["role"] == "user"
                    && entry["message"]["clientTurnId"] == "idle-turn")
        );
    }
}

#[tokio::test]
async fn rpc_queued_prompt_answers_before_active_turn_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let (core, gate, mut calls) = gated_core(temp.path());
    let mut client = peer(&core, "c");
    let path = temp.path().join("rpc-queued.jsonl");
    let session_id = open_session(&core, &mut client, &path).await;
    let first_core = core.clone();
    let first_session = session_id.clone();
    let first = tokio::spawn(async move {
        first_core
            .handle(
                Some("c"),
                &json!({"id":"first","type":"prompt","sessionId":first_session,"message":"first"})
                    .to_string(),
            )
            .await
    });
    assert_eq!(
        reply_to(&mut client, "first").await["data"]["disposition"],
        "started"
    );
    tokio::time::timeout(BOUND, calls.recv())
        .await
        .unwrap()
        .expect("provider entered");
    let queued_core = core.clone();
    let queued = tokio::spawn(async move {
        queued_core.handle(Some("c"), &json!({"id":"queued","type":"prompt","sessionId":session_id,"message":"later","streamingBehavior":"followUp","clientMessageId":"queued-1","clientTurnId":"queued-turn"}).to_string()).await
    });
    let response = reply_to(&mut client, "queued").await;
    assert_eq!(response["data"]["disposition"], "queued");
    assert_eq!(response["data"]["admission"]["state"], "queued");
    assert_eq!(response["data"]["clientTurnId"], "queued-turn");
    gate.send(true).unwrap();
    tokio::time::timeout(BOUND, first)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(BOUND, queued)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// Whether this host still holds the session loaded (the registry is the host's own open-session set).
async fn loaded(core: &HostCore, session_id: &str) -> bool {
    core.registry.lock().await.get(session_id).is_some()
}

fn peer(core: &HostCore, id: &str) -> tokio::io::BufReader<tokio::io::DuplexStream> {
    let (write, read) = tokio::io::duplex(64 * 1024);
    core.register_connection(
        id,
        maho_rpc::socket_event_fanout::SocketEventSinkActor::new(
            write,
            4096,
            30_000,
            core.blocked.clone(),
            |error| panic!("{error}"),
        ),
    );
    tokio::io::BufReader::new(read)
}

async fn next(reader: &mut tokio::io::BufReader<tokio::io::DuplexStream>) -> Value {
    use tokio::io::AsyncBufReadExt;
    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        reader.read_line(&mut line),
    )
    .await
    .expect("a record within the bound")
    .expect("the connection stays open");
    serde_json::from_str(&line).expect("a JSONL record")
}

async fn reply_to(reader: &mut tokio::io::BufReader<tokio::io::DuplexStream>, id: &str) -> Value {
    loop {
        let record = next(reader).await;
        if record["id"] == id {
            return record;
        }
    }
}

/// The `user` texts of the transcript at `path`, read back from disk: what a successor would reopen.
fn user_texts(path: &std::path::Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut texts = Vec::new();
    for line in raw.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let message = &record["message"];
        if message["role"] != "user" {
            continue;
        }
        match &message["content"] {
            Value::String(text) => texts.push(text.clone()),
            Value::Array(blocks) => {
                for block in blocks {
                    if let Some(text) = block["text"].as_str() {
                        texts.push(text.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    texts
}

async fn open_session(
    core: &Arc<HostCore>,
    reader: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    path: &std::path::Path,
) -> String {
    let cwd = path
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default();
    core.handle(
        Some("c"),
        &json!({
            "id": "o",
            "type": "open_session",
            "cwd": cwd,
            "sessionPath": path.to_string_lossy().into_owned(),
        })
        .to_string(),
    )
    .await
    .expect("handle");
    reply_to(reader, "o").await["data"]["sessionId"]
        .as_str()
        .expect("opened")
        .to_owned()
}

/// A UI that answers nothing: the hold below only blocks, it never dialogs.
struct NoopUi;
impl maho_ext_api::ExtensionUi for NoopUi {
    fn select<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn input<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: maho_ext_api::ExtensionUiDialogOptions,
    ) -> maho_ext_api::UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn notify(&self, _: &str, _: maho_ext_api::NotificationType) {}
    fn set_status(&self, _: &str, _: Option<&str>) {}
    fn set_widget(
        &self,
        _: &str,
        _: Option<maho_ext_api::WidgetContent>,
        _: maho_ext_api::ExtensionWidgetOptions,
    ) {
    }
    fn set_header(&self, _: Option<maho_ext_api::ComponentFactory>) {}
    fn set_footer(&self, _: Option<maho_ext_api::ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(
        &self,
        _: maho_ext_api::ComponentFactory,
        _: maho_ext_api::CustomUiOptions,
    ) -> maho_ext_api::ExtensionFuture<'_, Value> {
        Box::pin(async { Ok(Value::Null) })
    }
    fn theme(&self) -> maho_ext_api::Theme {
        Default::default()
    }
}

/// The held preflight: a `before_agent_start` handler that announces `entered` and then waits on `gate` —
/// senpi's `startPreflightHold` HTTP hold, as a native extension.
struct Hold {
    entered: Arc<tokio::sync::Notify>,
    gate: Arc<tokio::sync::Notify>,
}
impl maho_ext_api::Extension for Hold {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        let entered = Arc::clone(&self.entered);
        let gate = Arc::clone(&self.gate);
        api.on(
            maho_ext_api::EventKind::BeforeAgentStart,
            Arc::new(move |_event, _| {
                let entered = Arc::clone(&entered);
                let gate = Arc::clone(&gate);
                Box::pin(async move {
                    entered.notify_one();
                    gate.notified().await;
                    Ok(maho_ext_api::EventResult::None)
                })
            }),
        );
    }
}

/// Installs the held preflight on the session behind `handle`.
async fn install_hold(
    core: &Arc<HostCore>,
    handle: &str,
    extension: Box<dyn maho_ext_api::Extension>,
) {
    let session = {
        let registry = core.registry.lock().await;
        let entry = registry.get(handle).expect("open session");
        let runtime = entry.runtime.as_ref().expect("live runtime");
        runtime.session().clone()
    };
    let context = session.extension_context(Arc::new(NoopUi));
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::from_static(
            vec![extension],
            context,
        ))
        .await;
}

fn hold() -> (
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
    Box<dyn maho_ext_api::Extension>,
) {
    let entered = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    (
        Arc::clone(&entered),
        Arc::clone(&gate),
        Box::new(Hold { entered, gate }) as Box<dyn maho_ext_api::Extension>,
    )
}

/// senpi#8061 (the fail arm): a prompt whose preflight outlives the handoff grace is cancelled before its
/// turn starts, answered `handoff_preflight_expired`, and its session handed over unrecorded.
#[tokio::test]
async fn a_prompt_whose_preflight_outlives_the_grace_is_failed_and_never_started() {
    let temp = tempfile::tempdir().unwrap();
    let (core, _gate, _calls) = gated_core(temp.path());
    let mut client = peer(&core, "c");
    let session_path = temp.path().join("acked.jsonl");
    let session_id = open_session(&core, &mut client, &session_path).await;

    let (entered, hold_gate, hold) = hold();
    install_hold(&core, &session_id, hold).await;

    let core_for_prompt = Arc::clone(&core);
    let session_for_prompt = session_id.clone();
    let prompt = tokio::spawn(async move {
        core_for_prompt
            .handle(
                Some("c"),
                &json!({
                    "id": "prompt",
                    "type": "prompt",
                    "sessionId": session_for_prompt,
                    "message": "held across the handoff",
                })
                .to_string(),
            )
            .await
    });
    // The preflight is registered (and held in its hung step) before the drain starts: the witness is the
    // extension's own entry, subscribed before the prompt was sent.
    tokio::time::timeout(BOUND, entered.notified())
        .await
        .expect("the preflight reached its held step");
    // A zero grace: the drain's first pass already abandons the still-held preflight.
    core.begin_drain_with_grace(0.).await;
    let failure = reply_to(&mut client, "prompt").await;
    assert_eq!(failure["success"], false, "{failure}");
    assert_eq!(
        failure["errorCode"].as_str(),
        Some("handoff_preflight_expired"),
        "{failure}"
    );
    // The prompt itself settled: the abandoned preflight was answered once, and nothing answers it again.
    tokio::time::timeout(BOUND, prompt)
        .await
        .expect("the abandoned prompt settled")
        .expect("join")
        .expect("the abandoned prompt's dispatch ends without a second answer");
    hold_gate.notify_one();

    // The session parks on a later pass, and nothing of the prompt is in the transcript.
    for _ in 0..100 {
        if !loaded(&core, &session_id).await {
            break;
        }
        core.drain_sweep().await;
        tokio::task::yield_now().await;
    }
    assert!(
        !loaded(&core, &session_id).await,
        "the session is handed over"
    );
    assert!(
        user_texts(&session_path)
            .iter()
            .all(|text| text != "held across the handoff"),
        "nothing of the abandoned prompt was recorded"
    );
}

/// senpi#8057 (the land arm): while the acknowledged prompt's preflight is held, the drain keeps the
/// session; once released the prompt runs here as this generation's last turn — its message in the
/// transcript — and only then does the session park.
#[tokio::test]
async fn a_drain_keeps_a_session_whose_acknowledged_prompt_is_still_in_preflight() {
    let temp = tempfile::tempdir().unwrap();
    let (core, gate, _calls) = gated_core(temp.path());
    let mut client = peer(&core, "c");
    let session_path = temp.path().join("prompt.jsonl");
    let session_id = open_session(&core, &mut client, &session_path).await;

    let (entered, hold_gate, hold) = hold();
    install_hold(&core, &session_id, hold).await;

    let core_for_prompt = Arc::clone(&core);
    let session_for_prompt = session_id.clone();
    let prompt = tokio::spawn(async move {
        core_for_prompt
            .handle(
                Some("c"),
                &json!({
                    "id": "p",
                    "type": "prompt",
                    "sessionId": session_for_prompt,
                    "message": "hi",
                })
                .to_string(),
            )
            .await
    });
    tokio::time::timeout(BOUND, entered.notified())
        .await
        .expect("the preflight reached its held step");

    core.begin_drain_with_grace(600_000.).await;
    assert!(
        !core.drain_sweep().await,
        "the drain waits on the open preflight"
    );
    assert!(
        loaded(&core, &session_id).await,
        "the session is still held"
    );
    {
        let registry = core.registry.lock().await;
        assert_eq!(
            registry.get(&session_id).map(|entry| entry.close.state),
            Some(maho_rpc::session_registry::RpcSessionState::Open),
            "an acknowledged, unstarted prompt is never dropped by the park"
        );
    }

    hold_gate.notify_one();
    gate.send(true).unwrap();
    let answer = reply_to(&mut client, "p").await;
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(
        answer["data"]["disposition"].as_str(),
        Some("started"),
        "the released prompt ran here: {answer}"
    );
    tokio::time::timeout(BOUND, prompt)
        .await
        .expect("the released prompt settled")
        .expect("join")
        .expect("handle");
    assert!(
        user_texts(&session_path).iter().any(|text| text == "hi"),
        "the released prompt's message reached the transcript: {:?}",
        user_texts(&session_path)
    );

    for _ in 0..100 {
        if !loaded(&core, &session_id).await {
            break;
        }
        core.drain_sweep().await;
        tokio::task::yield_now().await;
    }
    assert!(
        !loaded(&core, &session_id).await,
        "the settled session parks"
    );
}

/// The abandonment wire shape at the registry the drain drives, without a host (senpi#8061's
/// `PromptPreflights` contract): answered exactly once, with `handoff_preflight_expired`.
#[test]
fn an_abandoned_preflight_answers_once_with_its_error_code() {
    use maho_rpc::prompt_preflights::{
        PreflightCancel, PromptPreflights, preflight_abandoned_response,
    };
    let preflights = Arc::new(PromptPreflights::default());
    let answers = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = Arc::clone(&answers);
    let cancel = Arc::new(PreflightCancel::default());
    let cancellation = Arc::clone(&cancel);
    let ticket = preflights.track(move || {
        cancellation.abort();
        if let Ok(mut locked) = observed.lock() {
            locked.push(preflight_abandoned_response(Some("prompt"), Some("rpc-1")));
        }
    });
    assert_eq!(preflights.open_count(), 1);
    preflights.abandon_all();
    ticket.settle();
    preflights.abandon_all();
    assert!(cancel.signal().aborted(), "the preflight was cancelled");
    let answers = answers.lock().unwrap();
    assert_eq!(
        answers.len(),
        1,
        "an abandoned preflight was answered exactly once"
    );
    assert_eq!(answers[0]["errorCode"], "handoff_preflight_expired");
    assert_eq!(answers[0]["success"], false);
    assert_eq!(answers[0]["id"], "prompt");
    assert_eq!(answers[0]["sessionId"], "rpc-1");
}

/// senpi#8514: `abandon_overdue` stamps each unanswered preflight with the first pass that saw it
/// and abandons only entries whose own age (or retirement deadline) is overdue.
#[test]
fn abandon_overdue_stamps_each_preflight_independently() {
    use maho_rpc::prompt_preflights::PromptPreflights;
    let preflights = Arc::new(PromptPreflights::default());
    let abandoned = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));

    let log1 = Arc::clone(&abandoned);
    let _t1 = preflights.track(move || log1.lock().unwrap().push("first"));
    // First pass at 1_000 stamps t1 at 1_000; grace 1_000 is not overdue yet.
    preflights.abandon_overdue(1_000., |since| 1_000. - since >= 1_000.);
    assert_eq!(preflights.open_count(), 1);

    let log2 = Arc::clone(&abandoned);
    let _t2 = preflights.track(move || log2.lock().unwrap().push("second"));
    // Pass at 1_500 stamps t2 at 1_500; neither is overdue.
    preflights.abandon_overdue(1_500., |since| 1_500. - since >= 1_000.);
    assert_eq!(preflights.open_count(), 2);

    // Pass at 2_000: t1 (age 1_000) is abandoned; t2 (age 500) survives.
    preflights.abandon_overdue(2_000., |since| 2_000. - since >= 1_000.);
    assert_eq!(preflights.open_count(), 1);
    assert_eq!(*abandoned.lock().unwrap(), vec!["first"]);

    // Pass at 2_500: t2 (age 1_000) is abandoned.
    preflights.abandon_overdue(2_500., |since| 2_500. - since >= 1_000.);
    assert_eq!(preflights.open_count(), 0);
    assert_eq!(*abandoned.lock().unwrap(), vec!["first", "second"]);
}

/// senpi#8514 (4a883c8089 + 9ed804e7b4): past the handoff grace, a draining generation refuses
/// new turn input to an idle session before recording it and schedules its park via drain_sweep.
#[tokio::test]
async fn draining_host_past_grace_refuses_late_prompt_on_idle_session_and_parks_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (core, gate, mut calls) = gated_core(dir.path());
    let mut client = peer(&core, "c");
    let session_path = dir.path().join("late-refusal.jsonl");
    let session_id = open_session(&core, &mut client, &session_path).await;

    let session = {
        let registry = core.registry.lock().await;
        registry
            .get(&session_id)
            .and_then(|entry| entry.runtime.as_ref())
            .expect("open runtime")
            .session()
            .clone()
    };
    let (settled_tx, mut settled_rx) = tokio::sync::mpsc::unbounded_channel();
    let _settled_sub = session.subscribe(Arc::new(move |event| {
        if matches!(event, maho_ext_api::AgentSessionEvent::AgentSettled) {
            let _ = settled_tx.send(());
        }
    }));

    let run_core = Arc::clone(&core);
    let run_sid = session_id.clone();
    let first = tokio::spawn(async move {
        run_core
            .handle(
                Some("c"),
                &json!({"id": "p1", "type": "prompt", "sessionId": run_sid, "message": "first"})
                    .to_string(),
            )
            .await
    });
    tokio::time::timeout(BOUND, calls.recv())
        .await
        .expect("first turn reached provider")
        .expect("call signal");

    // Begin drain with 0ms grace while the session is busy so it stays open past grace.
    core.begin_drain_with_grace(0.).await;
    assert!(loaded(&core, &session_id).await, "busy session stays open");

    let _ = gate.send(true);
    let first_reply = reply_to(&mut client, "p1").await;
    assert_eq!(first_reply["success"], true, "{first_reply}");
    tokio::time::timeout(BOUND, first)
        .await
        .expect("first settled")
        .expect("join")
        .expect("handle");
    tokio::time::timeout(BOUND, settled_rx.recv())
        .await
        .expect("first turn settled")
        .expect("settled event");
    tokio::time::timeout(BOUND, session.wait_for_idle())
        .await
        .expect("first turn idle");
    assert!(
        !maho_rpc::handoff_activity::is_handoff_busy(session.activity_snapshot()),
        "session must be handoff-idle after AgentSettled"
    );

    core.handle(
        Some("c"),
        &json!({"id": "p2", "type": "prompt", "sessionId": session_id, "message": "late"})
            .to_string(),
    )
    .await
    .expect("late handle");
    let mut late_reply = None;
    let mut saw_closed = false;
    tokio::time::timeout(BOUND, async {
        while late_reply.is_none() || !saw_closed {
            let record = next(&mut client).await;
            if record["id"] == "p2" {
                late_reply = Some(record);
            } else if record["type"] == "session_closed" && record["sessionId"] == session_id {
                saw_closed = true;
            }
        }
    })
    .await
    .expect("late prompt refused and idle session parked");
    let late_reply = late_reply.expect("late reply");
    assert_eq!(late_reply["success"], false, "{late_reply}");
    assert_eq!(late_reply["errorCode"], "handoff_preflight_expired");
    let texts = user_texts(&session_path);
    assert!(texts.iter().any(|text| text == "first"), "{texts:?}");
    assert!(!texts.iter().any(|text| text == "late"), "{texts:?}");
    assert!(
        !loaded(&core, &session_id).await,
        "refused idle session must park via drain_sweep"
    );
}
