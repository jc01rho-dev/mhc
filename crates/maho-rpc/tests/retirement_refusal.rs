//! senpi#7626 (Fixes #7622): a retirement refusal names its store or marker relative to the agent dir, and a close
//! whose last attachment ended answers the typed fault as `errorData` instead of raw error text.
//!
//! The host log keeps the absolute path; no answer may carry it, because an RPC client may run on another machine.
use std::sync::Arc;

use maho_core::agent_session_runtime::AgentSessionRuntime;
use maho_rpc::multi_session_host::{HostCore, HostCoreOptions, HostRuntimeFactory};
use maho_rpc::session_event_writer::SessionWriterActor;
use maho_rpc::session_registry::RpcSessionLaunchProfile;
use serde_json::{Value, json};

/// A host that really opens one persistent session, so a close's retirement has a transcript to record against.
fn persistent_core(agent_dir: &std::path::Path) -> Arc<HostCore> {
    let runtime_agent_dir = agent_dir.to_path_buf();
    let create_runtime: HostRuntimeFactory = Arc::new(
        move |profile: RpcSessionLaunchProfile| -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<AgentSessionRuntime, String>> + Send>,
        > {
            let agent_dir = runtime_agent_dir.clone();
            Box::pin(async move {
                use maho_core::{
                    model_runtime::{CreateModelRuntimeOptions, ModelRuntime},
                    sdk::{CreateAgentSessionOptions, NoToolsMode, create_agent_session},
                    session_manager::SessionManager,
                    settings_manager::{InMemorySettingsStorage, SettingsManager},
                };
                let cwd = profile.runtime.cwd.clone();
                let provider = maho_ai::providers::faux::faux_provider(Default::default())
                    .map_err(|error| error.to_string())?;
                let model = provider
                    .get_model(Some("faux-1"))
                    .ok_or_else(|| "the faux provider registers faux-1".to_owned())?;
                let model_runtime = ModelRuntime::create_sync(CreateModelRuntimeOptions {
                    providers: Some(vec![provider.provider]),
                    ..Default::default()
                })
                .map_err(|error| error.to_string())?;
                // A real session directory: the transcript is what a retirement records against.
                let sessions = agent_dir.join("sessions");
                std::fs::create_dir_all(&sessions).map_err(|error| error.to_string())?;
                let manager =
                    SessionManager::create(&cwd, Some(sessions.to_string_lossy().as_ref()), None);
                let session = create_agent_session(CreateAgentSessionOptions {
                    cwd: Some(cwd.clone()),
                    agent_dir: Some(cwd.clone()),
                    model_runtime: Some(model_runtime),
                    model: Some(model),
                    session_manager: Some(manager),
                    settings_manager: Some(SettingsManager::from_storage(
                        Box::new(InMemorySettingsStorage::default()),
                        false,
                    )),
                    no_tools: Some(NoToolsMode::All),
                    auto_title_sessions: Some(false),
                    ..Default::default()
                })
                .await
                .map_err(|error| error.to_string())?
                .session;
                let models = session.model_registry().clone();
                let services = maho_core::agent_session_services::AgentSessionServices {
                    cwd: cwd.clone(),
                    agent_dir: cwd.clone(),
                    auth_storage: Arc::clone(&models.auth_storage),
                    model_registry: models,
                    settings_manager: SettingsManager::from_storage(
                        Box::new(InMemorySettingsStorage::default()),
                        false,
                    ),
                    diagnostics: vec![],
                };
                Ok(AgentSessionRuntime::new(
                    session,
                    services,
                    vec![],
                    None,
                    None,
                ))
            })
        },
    );
    let writer = Arc::new(SessionWriterActor::new(tokio::io::sink()));
    Arc::new(HostCore::new(
        HostCoreOptions {
            agent_dir: agent_dir.to_path_buf(),
            cwd: agent_dir.to_string_lossy().into_owned(),
            create_runtime,
            capabilities: Vec::new(),
            close_grace_ms: 10_000,
            on_telemetry_containment_lost: None,
        },
        writer,
    ))
}

/// One client connection on a duplex: the answers this host writes for it arrive here.
fn peer(core: &HostCore, id: &str) -> tokio::io::BufReader<tokio::io::DuplexStream> {
    let (write, read) = tokio::io::duplex(64 * 1024);
    core.register_connection(
        id,
        maho_rpc::socket_event_fanout::SocketEventSinkActor::new(
            write,
            maho_rpc::socket_event_fanout::DEFAULT_QUEUE_BYTES,
            maho_rpc::socket_event_fanout::DEFAULT_STALL_MS,
            std::sync::Arc::clone(&core.blocked),
            |error| panic!("{error}"),
        ),
    );
    tokio::io::BufReader::new(read)
}

/// The answer carrying `id`, whatever records the host routed before it.
async fn reply_to(reader: &mut tokio::io::BufReader<tokio::io::DuplexStream>, id: &str) -> Value {
    use tokio::io::AsyncBufReadExt;
    loop {
        let mut line = String::new();
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            reader.read_line(&mut line),
        )
        .await
        .expect("the host answers within the bound")
        .expect("the connection stays readable");
        assert!(read > 0, "the connection ended before the answer to {id}");
        let record: Value = serde_json::from_str(&line).expect("a JSON record");
        if record["id"] == id {
            return record;
        }
    }
}

#[tokio::test]
async fn a_damaged_marker_is_named_relative_to_the_agent_dir_in_a_failed_close() {
    let temp = tempfile::tempdir().unwrap();
    let agent_dir = temp.path().to_path_buf();
    let core = persistent_core(&agent_dir);
    let mut client = peer(&core, "c");
    let cwd = agent_dir.to_string_lossy().into_owned();

    core.handle(
        Some("c"),
        &json!({"id":"o","type":"open_session","cwd":cwd}).to_string(),
    )
    .await
    .unwrap();
    let opened = reply_to(&mut client, "o").await;
    assert_eq!(opened["success"], true, "{opened}");
    let session_id = opened["data"]["sessionId"]
        .as_str()
        .expect("a routing id")
        .to_owned();
    let durable = opened["data"]["durableSessionId"]
        .as_str()
        .expect("a durable id")
        .to_owned();

    // A marker that cannot be read: every retirement answer this host gives names it relative to the agent dir.
    let store = agent_dir.join("retired-sessions");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join(format!("{durable}.json")), "{").unwrap();

    core.handle(
        Some("c"),
        &json!({"id":"l","type":"list_sessions"}).to_string(),
    )
    .await
    .unwrap();
    let listed = reply_to(&mut client, "l").await;
    assert_eq!(listed["success"], false, "{listed}");
    assert_eq!(listed["errorCode"], "retirement_marker_unavailable");
    assert_eq!(
        listed["errorData"],
        json!({
            "marker": format!("retired-sessions/{durable}.json"),
            "action": "repair_retirement_marker",
        })
    );

    core.handle(
        Some("c"),
        &json!({"id":"c","type":"close_session","sessionId":session_id,"retire":true}).to_string(),
    )
    .await
    .unwrap();
    let closed = reply_to(&mut client, "c").await;
    assert_eq!(closed["success"], false, "{closed}");
    assert_eq!(closed["errorCode"], "retirement_failed");
    assert_eq!(
        closed["errorData"],
        json!({
            "detail": "retirement_marker_unavailable",
            "marker": format!("retired-sessions/{durable}.json"),
            "action": "repair_retirement_marker",
        })
    );

    // senpi#7626: the close itself completed before the refusal (upstream answers the fault only after
    // `finalizeClose`), so the session is gone: a retry of `retire: true` finds nothing to close, and the failure
    // names the store to repair instead. The refused retirement wrote no marker.
    core.handle(
        Some("c"),
        &json!({"id":"s","type":"list_sessions"}).to_string(),
    )
    .await
    .unwrap();
    let after = reply_to(&mut client, "s").await;
    assert_eq!(
        after["success"], false,
        "the damaged marker is still there, so the listing still refuses: {after}"
    );
    assert_eq!(
        std::fs::read_to_string(store.join(format!("{durable}.json"))).unwrap(),
        "{",
        "a failed retirement leaves the operator's marker as it was"
    );

    // No retirement answer carries this host's absolute agent directory; only the host log keeps the path.
    let agent_path = agent_dir.to_string_lossy().into_owned();
    for answer in [&listed, &closed, &after] {
        assert!(
            !answer.to_string().contains(&agent_path),
            "an answer named the host path: {answer}"
        );
    }
}

/// senpi#7626: a close whose retirement has no transcript to record against answers the cause, never the generic
/// write failure. The close itself still ends the session.
#[tokio::test]
async fn a_close_without_a_transcript_names_the_missing_header_and_still_closes() {
    use maho_core::{
        model_runtime::{CreateModelRuntimeOptions, ModelRuntime},
        sdk::{CreateAgentSessionOptions, NoToolsMode, create_agent_session},
        session_manager::SessionManager,
        settings_manager::{InMemorySettingsStorage, SettingsManager},
    };
    let temp = tempfile::tempdir().unwrap();
    let agent_dir = temp.path().to_path_buf();
    // An in-memory session: no transcript file, so `close_session { retire: true }` has nothing to retire.
    let runtime_agent_dir = agent_dir.clone();
    let create_runtime: HostRuntimeFactory = Arc::new(
        move |profile: RpcSessionLaunchProfile| -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<AgentSessionRuntime, String>> + Send>,
        > {
            let agent_dir = runtime_agent_dir.clone();
            Box::pin(async move {
                let cwd = profile.runtime.cwd.clone();
                let provider = maho_ai::providers::faux::faux_provider(Default::default())
                    .map_err(|error| error.to_string())?;
                let model = provider
                    .get_model(Some("faux-1"))
                    .ok_or_else(|| "the faux provider registers faux-1".to_owned())?;
                let model_runtime = ModelRuntime::create_sync(CreateModelRuntimeOptions {
                    providers: Some(vec![provider.provider]),
                    ..Default::default()
                })
                .map_err(|error| error.to_string())?;
                let session = create_agent_session(CreateAgentSessionOptions {
                    cwd: Some(cwd.clone()),
                    agent_dir: Some(agent_dir.to_string_lossy().into_owned()),
                    model_runtime: Some(model_runtime),
                    model: Some(model),
                    // A path is reserved but its header is never written, so the session HAS a transcript path
                    // with no durable id: the one cause `retirement_transcript_unavailable` names.
                    session_manager: Some(SessionManager::create(&cwd, None, None)),
                    settings_manager: Some(SettingsManager::from_storage(
                        Box::new(InMemorySettingsStorage::default()),
                        false,
                    )),
                    no_tools: Some(NoToolsMode::All),
                    auto_title_sessions: Some(false),
                    ..Default::default()
                })
                .await
                .map_err(|error| error.to_string())?
                .session;
                let models = session.model_registry().clone();
                let services = maho_core::agent_session_services::AgentSessionServices {
                    cwd: cwd.clone(),
                    agent_dir: agent_dir.to_string_lossy().into_owned(),
                    auth_storage: Arc::clone(&models.auth_storage),
                    model_registry: models,
                    settings_manager: SettingsManager::from_storage(
                        Box::new(InMemorySettingsStorage::default()),
                        false,
                    ),
                    diagnostics: vec![],
                };
                Ok(AgentSessionRuntime::new(
                    session,
                    services,
                    vec![],
                    None,
                    None,
                ))
            })
        },
    );
    let core = Arc::new(HostCore::new(
        HostCoreOptions {
            agent_dir: agent_dir.clone(),
            cwd: agent_dir.to_string_lossy().into_owned(),
            create_runtime,
            capabilities: Vec::new(),
            close_grace_ms: 10_000,
            on_telemetry_containment_lost: None,
        },
        Arc::new(SessionWriterActor::new(tokio::io::sink())),
    ));
    let mut client = peer(&core, "c");
    core.handle(
        Some("c"),
        &json!({
            "id":"o",
            "type":"open_session",
            "cwd": agent_dir.to_string_lossy()
        })
        .to_string(),
    )
    .await
    .unwrap();
    let opened = reply_to(&mut client, "o").await;
    assert_eq!(opened["success"], true, "{opened}");
    let session_id = opened["data"]["sessionId"].as_str().unwrap().to_owned();
    // The transcript path exists but names no durable id.
    let path = opened["data"]["state"]["sessionFile"]
        .as_str()
        .expect("a transcript path")
        .to_owned();
    assert!(
        maho_core::session_retirement::session_id_from_file(&path).is_none(),
        "the fixture transcript has no durable header: {path}"
    );
    let _ = std::fs::write(&path, "");

    core.handle(
        Some("c"),
        &json!({"id":"c","type":"close_session","sessionId":session_id,"retire":true}).to_string(),
    )
    .await
    .unwrap();
    let closed = reply_to(&mut client, "c").await;
    assert_eq!(closed["success"], false, "{closed}");
    assert_eq!(closed["errorCode"], "retirement_failed");
    assert_eq!(
        closed["errorData"],
        json!({
            "detail": "retirement_transcript_unavailable",
            "action": "repair_session_header",
        })
    );
    // The close itself still ended the session: only the retirement was refused, and it did not wait on a retry.
    core.handle(
        Some("c"),
        &json!({"id":"s","type":"list_sessions"}).to_string(),
    )
    .await
    .unwrap();
    let after = reply_to(&mut client, "s").await;
    assert_eq!(after["success"], true, "{after}");
    assert_eq!(
        after["data"]["sessions"].as_array().map(Vec::len),
        Some(0),
        "the session was closed despite its retirement: {after}"
    );
}

/// senpi#7626: a transcript whose header id is not a session id never fails a listing or an open for the other
/// sessions. Only the restore refuses that identity, and it refuses just that one park.
#[tokio::test]
async fn a_damaged_header_id_does_not_fail_the_listing_or_another_sessions_open() {
    let temp = tempfile::tempdir().unwrap();
    let agent_dir = temp.path().to_path_buf();
    let core = persistent_core(&agent_dir);
    let mut client = peer(&core, "c");
    let cwd = agent_dir.to_string_lossy().into_owned();

    // A session file of this host whose header id names no marker.
    let sessions = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("broken.jsonl"),
        "{\"type\":\"session\",\"version\":3,\"id\":\"../escape\"}\n",
    )
    .unwrap();

    core.handle(
        Some("c"),
        &json!({"id":"o","type":"open_session","cwd":cwd}).to_string(),
    )
    .await
    .unwrap();
    let opened = reply_to(&mut client, "o").await;
    assert_eq!(
        opened["success"], true,
        "one damaged header must not fail an open: {opened}"
    );

    core.handle(
        Some("c"),
        &json!({"id":"l","type":"list_sessions"}).to_string(),
    )
    .await
    .unwrap();
    let listed = reply_to(&mut client, "l").await;
    assert_eq!(
        listed["success"], true,
        "one damaged header must not fail the whole listing: {listed}"
    );
    assert_eq!(listed["data"]["sessions"].as_array().map(Vec::len), Some(1));
}
