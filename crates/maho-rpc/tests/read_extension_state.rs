//! senpi#7879 (ledger row 50, senpi#7107): `read_extension_state`, a session-less observing read of extension state,
//! ported from `test/suite/regressions/7107-read-extension-state.test.ts`. A classic binding answers it for its one
//! session; the multi-session host hands it to a loaded session's runner without attaching, loading or reopening
//! anything, and refuses it as `extension_runtime_unavailable` when no loaded session can answer.
//!
//! The probe extension registers four observable handlers and one plain one. Every answer names its handler and the
//! number of the session that gave it (the order the host built its runtimes in).

use maho_core::{
    agent_session::AgentSession,
    model_runtime::{CreateModelRuntimeOptions, ModelRuntime},
    sdk::{CreateAgentSessionOptions, NoToolsMode, create_agent_session},
    session_manager::SessionManager,
    settings_manager::{InMemorySettingsStorage, SettingsManager},
};
use maho_ext_api::{ExtensionFailure, ExtensionRpcObserveScope, ExtensionRpcRequestHandler};
use maho_ext_host::loader::NativeAsyncExtensionFactory;
use maho_rpc::multi_session_host::{HostCore, HostCoreOptions, HostRuntimeFactory};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

const BOUND: std::time::Duration = std::time::Duration::from_secs(10);

fn answers(label: &'static str, ordinal: usize) -> ExtensionRpcRequestHandler {
    Arc::new(move |data: Value| {
        Box::pin(async move { Ok(json!({"handler": label, "session": ordinal, "data": data})) })
    })
}

/// The probe extension of session number `ordinal`. `own_session` is where a test puts the session itself, so the
/// `probe.reenter` handler can use it while it answers.
fn probe_factory(
    ordinal: usize,
    own_session: Arc<OnceLock<AgentSession>>,
) -> NativeAsyncExtensionFactory {
    NativeAsyncExtensionFactory {
        path: "<test:observable-probe>".into(),
        source_info: Default::default(),
        factory: Arc::new(move |api| {
            let own_session = Arc::clone(&own_session);
            Box::pin(async move {
                api.rpc_handle_with_observe(
                    "probe.device",
                    answers("device", ordinal),
                    Some(ExtensionRpcObserveScope::Device),
                )
                .expect("probe.device registers");
                api.rpc_handle_with_observe(
                    "probe.session",
                    answers("session", ordinal),
                    Some(ExtensionRpcObserveScope::Session),
                )
                .expect("probe.session registers");
                api.rpc_handle("probe.write", answers("write", ordinal))
                    .expect("probe.write registers");
                api.rpc_handle_with_observe(
                    "probe.fail",
                    Arc::new(|_| Box::pin(async { Err(ExtensionFailure::new("boom")) })),
                    Some(ExtensionRpcObserveScope::Device),
                )
                .expect("probe.fail registers");
                api.rpc_handle_with_observe(
                    "probe.reenter",
                    Arc::new(move |_| {
                        let own_session = Arc::clone(&own_session);
                        Box::pin(async move {
                            let session = own_session
                                .get()
                                .expect("the test installs the session before it reads")
                                .clone();
                            Ok(Value::Bool(
                                session
                                    .extension_runner_has_rpc_handler("probe.write")
                                    .await,
                            ))
                        })
                    }),
                    Some(ExtensionRpcObserveScope::Device),
                )
                .expect("probe.reenter registers");
                Ok(())
            })
        }),
    }
}

async fn classic_session(
    root: &std::path::Path,
    extensions: Vec<NativeAsyncExtensionFactory>,
) -> AgentSession {
    let cwd = root.to_string_lossy().into_owned();
    let agent_dir = root.join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent directory");
    let provider =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let model = provider.get_model(Some("faux-1")).expect("faux model");
    let runtime = ModelRuntime::create_sync(CreateModelRuntimeOptions {
        providers: Some(vec![provider.provider]),
        ..Default::default()
    })
    .expect("valid model runtime");
    create_agent_session(CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(agent_dir.to_string_lossy().into_owned()),
        model_runtime: Some(runtime),
        model: Some(model),
        session_manager: Some(SessionManager::in_memory(&cwd, None, None)),
        settings_manager: Some(SettingsManager::from_storage(
            Box::new(InMemorySettingsStorage::default()),
            false,
        )),
        extension_factories: extensions,
        no_tools: Some(NoToolsMode::All),
        auto_title_sessions: Some(false),
        ..Default::default()
    })
    .await
    .expect("create native agent session")
    .session
}

async fn classic_read(session: &AgentSession, name: &str, data: Option<Value>) -> Value {
    let mut request =
        json!({"id": "read", "type": "read_extension_state", "name": name, "observe": true});
    if let Some(data) = data {
        request["data"] = data;
    }
    let line = maho_rpc::connection_handler::handle_input_line(session, &request.to_string())
        .await
        .expect("RPC dispatch")
        .expect("RPC response");
    serde_json::from_str(&line).expect("JSON response")
}

/// An in-process host whose sessions run the probe extension (`with_probe`) or no extension at all. Its `n`th
/// runtime is built as session number `n`, so an answer names the session that gave it.
fn host(dir: &std::path::Path, with_probe: bool) -> Arc<HostCore> {
    let cwd = dir.to_string_lossy().into_owned();
    let factory_cwd = cwd.clone();
    let built = Arc::new(AtomicUsize::new(0));
    let create_runtime: HostRuntimeFactory = Arc::new(
        move |profile: maho_rpc::session_registry::RpcSessionLaunchProfile| {
            let cwd = factory_cwd.clone();
            let session_path = profile.session_path;
            let ordinal = built.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider};
                let provider = faux_provider(RegisterFauxProviderOptions {
                    api: Some("faux".to_owned()),
                    ..Default::default()
                })
                .map_err(|error| error.to_string())?;
                let model = provider
                    .get_model(Some("faux-1"))
                    .ok_or("the faux provider registers faux-1")?;
                let credentials =
                    maho_core::auth_storage::AuthStorage::in_memory(Default::default());
                credentials.set(
                    &model.provider,
                    Some(json!({"type":"api_key","key":"faux-test"})),
                )?;
                let dir = std::path::PathBuf::from(&cwd);
                let mut models = ModelRuntime::create_sync(CreateModelRuntimeOptions {
                    models_path: Some(dir.join("models.json")),
                    auth_path: Some(dir.join("auth.json")),
                    credentials: Some(Arc::new(credentials)),
                    providers: Some(vec![provider.provider.clone()]),
                    ..Default::default()
                })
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
                let session = create_agent_session(CreateAgentSessionOptions {
                    cwd: Some(cwd.clone()),
                    agent_dir: Some(cwd.clone()),
                    model_runtime: Some(models),
                    model: Some(model),
                    session_manager: Some(match session_path.as_deref() {
                        Some(path) => SessionManager::open(path, None, Some(cwd.as_str()), None)?,
                        None => SessionManager::in_memory(&cwd, None, None),
                    }),
                    settings_manager: Some(SettingsManager::from_storage(
                        Box::new(InMemorySettingsStorage::default()),
                        false,
                    )),
                    extension_factories: if with_probe {
                        vec![probe_factory(ordinal, Arc::new(OnceLock::new()))]
                    } else {
                        Vec::new()
                    },
                    no_tools: Some(NoToolsMode::All),
                    auto_title_sessions: Some(false),
                    ..Default::default()
                })
                .await
                .map_err(|error| error.to_string())?
                .session;
                let registry = session.model_registry().clone();
                let services = maho_core::agent_session_services::AgentSessionServices {
                    cwd: cwd.clone(),
                    agent_dir: cwd,
                    auth_storage: Arc::clone(&registry.auth_storage),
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
    let writer = Arc::new(maho_rpc::session_event_writer::SessionWriterActor::new(
        tokio::io::sink(),
    ));
    Arc::new(HostCore::new(
        HostCoreOptions {
            agent_dir: dir.to_path_buf(),
            cwd,
            create_runtime,
            capabilities: Vec::new(),
            close_grace_ms: 10_000,
            on_telemetry_containment_lost: None,
        },
        writer,
    ))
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
    tokio::time::timeout(BOUND, reader.read_line(&mut line))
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

/// Opens a session persisted at `path` for the `owner` connection and answers its handle.
async fn open_session(
    core: &Arc<HostCore>,
    owner: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    path: &std::path::Path,
) -> String {
    let cwd = path
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default();
    core.handle(
        Some("owner"),
        &json!({
            "id": "open",
            "type": "open_session",
            "cwd": cwd,
            "sessionPath": path.to_string_lossy().into_owned(),
        })
        .to_string(),
    )
    .await
    .expect("handle");
    reply_to(owner, "open").await["data"]["sessionId"]
        .as_str()
        .expect("opened")
        .to_owned()
}

/// One `read_extension_state` from the `observer` connection, which never opens or attaches to a session.
async fn host_read(
    core: &Arc<HostCore>,
    observer: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    name: &str,
    session_id: Option<&str>,
) -> Value {
    let mut request =
        json!({"id": "read", "type": "read_extension_state", "name": name, "observe": true});
    if let Some(session_id) = session_id {
        request["sessionId"] = json!(session_id);
    }
    core.handle(Some("observer"), &request.to_string())
        .await
        .expect("handle");
    reply_to(observer, "read").await
}

async fn attachments(core: &HostCore, handle: &str) -> i64 {
    core.registry
        .lock()
        .await
        .get(handle)
        .expect("a loaded session")
        .close
        .attachments
}

#[tokio::test]
async fn a_classic_binding_reaches_observable_handlers_and_refuses_the_rest() {
    let root = tempfile::tempdir().expect("temporary cwd");
    let session = classic_session(
        root.path(),
        vec![probe_factory(0, Arc::new(OnceLock::new()))],
    )
    .await;

    let device = classic_read(&session, "probe.device", Some(json!({"n": 1}))).await;
    assert_eq!(device["success"], true, "{device}");
    assert_eq!(
        device["data"],
        json!({"handler": "device", "session": 0, "data": {"n": 1}}),
        "{device}"
    );
    // A classic binding serves one session, so a `session`-scoped handler always has its session named.
    let scoped = classic_read(&session, "probe.session", None).await;
    assert_eq!(scoped["data"]["handler"], "session", "{scoped}");
    // A handler that is not observable is refused exactly like a name nothing registered.
    for name in ["probe.write", "probe.missing"] {
        let refused = classic_read(&session, name, None).await;
        assert_eq!(refused["success"], false, "{name}: {refused}");
        assert_eq!(
            refused["errorCode"], "unknown_observable_request",
            "{name}: {refused}"
        );
    }
    // A handler's own failure keeps its message and carries no code.
    let failed = classic_read(&session, "probe.fail", None).await;
    assert_eq!(failed["success"], false, "{failed}");
    assert_eq!(failed["error"], "boom", "{failed}");
    assert!(failed["errorCode"].is_null(), "{failed}");
    session.dispose().await;
}

/// The read takes the runner out of its lock before the handler runs: a handler that asks its own session about
/// the runner (which takes that lock) would otherwise wait on the read that is waiting on it.
#[tokio::test]
async fn an_observable_handler_can_use_its_session_while_it_answers() {
    let root = tempfile::tempdir().expect("temporary cwd");
    let own_session = Arc::new(OnceLock::new());
    let session = classic_session(
        root.path(),
        vec![probe_factory(0, Arc::clone(&own_session))],
    )
    .await;
    assert!(own_session.set(session.clone()).is_ok());

    let answer = tokio::time::timeout(BOUND, classic_read(&session, "probe.reenter", None))
        .await
        .expect("the read answers without holding the runner lock across the handler");
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(answer["data"], true, "{answer}");
    session.dispose().await;
}

#[tokio::test]
async fn the_host_reads_through_the_oldest_loaded_session_without_attaching_to_it() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let core = host(temp.path(), true);
    let mut owner = peer(&core, "owner");
    let mut observer = peer(&core, "observer");
    let first = open_session(&core, &mut owner, &temp.path().join("first.jsonl")).await;
    let second = open_session(&core, &mut owner, &temp.path().join("second.jsonl")).await;
    let attached = (
        attachments(&core, &first).await,
        attachments(&core, &second).await,
    );

    // No session named: the oldest loaded session answers, and keeps answering.
    for _ in 0..2 {
        let answer = host_read(&core, &mut observer, "probe.device", None).await;
        assert_eq!(answer["success"], true, "{answer}");
        assert_eq!(answer["data"]["session"], 0, "{answer}");
    }
    // A `session`-scoped handler needs the caller to name the session: the host's own choice is refused.
    let unnamed = host_read(&core, &mut observer, "probe.session", None).await;
    assert_eq!(unnamed["success"], false, "{unnamed}");
    assert_eq!(
        unnamed["errorCode"], "ambiguous_observable_request",
        "{unnamed}"
    );
    let named = host_read(&core, &mut observer, "probe.session", Some(second.as_str())).await;
    assert_eq!(named["data"]["session"], 1, "{named}");
    for name in ["probe.write", "probe.missing"] {
        let refused = host_read(&core, &mut observer, name, Some(first.as_str())).await;
        assert_eq!(
            refused["errorCode"], "unknown_observable_request",
            "{name}: {refused}"
        );
    }
    // A handler's own failure is its own error: neither an unavailable runtime nor a coded refusal.
    let failed = host_read(&core, &mut observer, "probe.fail", Some(first.as_str())).await;
    assert_eq!(failed["success"], false, "{failed}");
    assert_eq!(failed["error"], "boom", "{failed}");
    assert!(failed["errorCode"].is_null(), "{failed}");

    // None of it attached the observer to either session.
    assert_eq!(
        (
            attachments(&core, &first).await,
            attachments(&core, &second).await
        ),
        attached
    );
}

#[tokio::test]
async fn an_unloaded_session_is_refused_not_reopened_and_the_next_oldest_answers() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let core = host(temp.path(), true);
    let mut owner = peer(&core, "owner");
    let mut observer = peer(&core, "observer");
    let first = open_session(&core, &mut owner, &temp.path().join("first.jsonl")).await;
    let second = open_session(&core, &mut owner, &temp.path().join("second.jsonl")).await;
    core.handle(
        Some("owner"),
        &json!({"id": "unload", "type": "unload_session", "sessionId": first}).to_string(),
    )
    .await
    .expect("handle");
    let unloaded = reply_to(&mut owner, "unload").await;
    assert_eq!(unloaded["data"]["outcome"], "unloaded", "{unloaded}");
    assert!(core.registry.lock().await.get(&first).is_none());

    let named = host_read(&core, &mut observer, "probe.device", Some(first.as_str())).await;
    assert_eq!(named["success"], false, "{named}");
    assert_eq!(
        named["errorCode"], "extension_runtime_unavailable",
        "{named}"
    );
    assert!(
        core.registry.lock().await.get(&first).is_none(),
        "a read never reopens a session"
    );

    // Without a name the first session no longer counts: the next oldest loaded one answers.
    let unnamed = host_read(&core, &mut observer, "probe.device", None).await;
    assert_eq!(unnamed["data"]["session"], 1, "{unnamed}");
    assert!(core.registry.lock().await.get(&second).is_some());
}

#[tokio::test]
async fn a_host_with_nothing_loaded_refuses_the_read_and_loads_nothing() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let core = host(temp.path(), true);
    let mut observer = peer(&core, "observer");

    for session_id in [None, Some("rpc-404")] {
        let refused = host_read(&core, &mut observer, "probe.device", session_id).await;
        assert_eq!(refused["success"], false, "{refused}");
        assert_eq!(
            refused["errorCode"], "extension_runtime_unavailable",
            "{refused}"
        );
    }
    assert_eq!(core.registry.lock().await.size(), 0);
}

#[tokio::test]
async fn a_loaded_session_with_no_extension_runner_refuses_with_the_typed_code() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let core = host(temp.path(), false);
    let mut owner = peer(&core, "owner");
    let mut observer = peer(&core, "observer");
    let _bare = open_session(&core, &mut owner, &temp.path().join("bare.jsonl")).await;

    let refused = host_read(&core, &mut observer, "probe.device", None).await;
    assert_eq!(refused["success"], false, "{refused}");
    assert_eq!(
        refused["errorCode"], "extension_runtime_unavailable",
        "{refused}"
    );
}
