//! Port of senpi test/suite/regressions/2553-anthropic-session-affinity-key.test.ts: a gateway that
//! spreads one session over several upstream accounts needs a stable, non-identifying session key on
//! every Anthropic Messages request.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use maho_core::agent_session::AgentSession;
use maho_core::session_manager::SessionManager;
use maho_core::settings_manager::SettingsManager;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PROVIDER: &str = "anthropic-affinity-wire";
const MODEL_ID: &str = "claude-affinity-wire";

#[derive(Clone)]
struct RecordedRequest {
    headers: BTreeMap<String, String>,
    body: Value,
}

impl RecordedRequest {
    fn user_id(&self) -> Option<&str> {
        self.body.pointer("/metadata/user_id")?.as_str()
    }

    /// The request body without `metadata` and without the calendar date the environment context names.
    fn comparable_body(&self) -> String {
        let mut body = self.body.clone();
        body.as_object_mut()
            .expect("body object")
            .remove("metadata");
        body.to_string()
            .split("<current_date>")
            .map(|part| {
                part.split_once("</current_date>")
                    .map_or(part, |(_, rest)| rest)
            })
            .collect()
    }
}

struct Recorder {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Recorder {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let base_url = format!("http://{}", listener.local_addr().expect("address"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut connection, _)) = listener.accept().await {
                let request = read_request(&mut connection).await;
                recorded.lock().expect("requests").push(request);
                let body = reply_text();
                connection
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .expect("response");
            }
        });
        Self {
            base_url,
            requests,
            server,
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("requests").clone()
    }
}

async fn read_request(connection: &mut TcpStream) -> RecordedRequest {
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let count = connection.read(&mut chunk).await.expect("read");
        assert_ne!(count, 0, "request ended early");
        bytes.extend_from_slice(&chunk[..count]);
        let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers: BTreeMap<String, String> = String::from_utf8_lossy(&bytes[..end])
            .lines()
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
            .collect();
        let length = headers["content-length"].parse::<usize>().expect("length");
        if let Some(body) = bytes.get(end + 4..end + 4 + length) {
            let body = serde_json::from_slice(body).expect("wire JSON");
            return RecordedRequest { headers, body };
        }
    }
}

fn reply_text() -> String {
    let usage = json!({"input_tokens":4,"output_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0});
    [
        json!({"type":"message_start","message":{"id":"msg_affinity","usage":usage}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":usage}),
        json!({"type":"message_stop"}),
    ]
    .iter()
    .map(|event| {
        let name = event["type"].as_str().expect("event type");
        format!("event: {name}\ndata: {event}\n\n")
    })
    .collect()
}

async fn open_session(
    recorder: &Recorder,
    dir: &tempfile::TempDir,
    session_manager: SessionManager,
    settings: Value,
    compat: Option<Value>,
) -> AgentSession {
    maho_ai::api_registry::register_builtin_api_provider(
        "anthropic-messages",
        maho_ai::api::anthropic_messages_lazy::anthropic_messages_api(),
    );
    let mut runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            providers: Some(Vec::new()),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    runtime
        .register_provider(
            PROVIDER,
            maho_core::provider_composer::ProviderConfigInput {
                config: maho_core::model_config_schema::ModelsJsonProvider {
                    api: Some("anthropic-messages".into()),
                    base_url: Some(recorder.base_url.clone()),
                    api_key: Some("mock-anthropic-key".into()),
                    models: Some(vec![maho_core::model_config_schema::ModelsJsonModel {
                        id: MODEL_ID.into(),
                        compat: compat.and_then(|compat| compat.as_object().cloned()),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("provider");
    let model = runtime.get_model(PROVIDER, MODEL_ID).expect("model");
    maho_core::sdk::create_agent_session(maho_core::sdk::CreateAgentSessionOptions {
        cwd: Some(dir.path().to_string_lossy().into_owned()),
        agent_dir: Some(dir.path().join("agent").to_string_lossy().into_owned()),
        model: Some(model),
        model_runtime: Some(runtime),
        settings_manager: Some(SettingsManager::in_memory(
            settings.as_object().expect("settings object").clone(),
            false,
        )),
        session_manager: Some(session_manager),
        tools: Some(Vec::new()),
        ..Default::default()
    })
    .await
    .expect("native SDK")
    .session
}

fn in_memory(dir: &tempfile::TempDir) -> SessionManager {
    SessionManager::in_memory(&dir.path().to_string_lossy(), None, None)
}

async fn prompt(session: &AgentSession, text: &str) {
    tokio::time::timeout(
        Duration::from_secs(10),
        session.prompt(text, Default::default()),
    )
    .await
    .expect("bounded prompt")
    .expect("prompt");
}

/// The hashed key inside a `metadata.user_id` in the shape Claude Code sends.
fn hashed_key(request: &RecordedRequest) -> String {
    let shape = regex::Regex::new(
        "^user_([0-9a-f]{64})_account__session_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$",
    )
    .expect("shape");
    let user_id = request.user_id().expect("metadata.user_id");
    shape.captures(user_id).expect("Claude Code shape")[1].to_owned()
}

#[tokio::test]
async fn one_hashed_key_per_session_survives_resume_and_never_carries_the_session_id() {
    let recorder = Recorder::start().await;
    let dir = tempfile::tempdir().expect("isolated SDK");
    let cwd = dir.path().to_string_lossy().into_owned();
    let session_dir = dir.path().join("sessions").to_string_lossy().into_owned();
    let first = open_session(
        &recorder,
        &dir,
        SessionManager::create(&cwd, Some(&session_dir), None),
        json!({}),
        None,
    )
    .await;
    let raw_session_id = first.session_id();

    prompt(&first, "first turn").await;
    prompt(&first, "second turn").await;
    let session_file = first.session_file().expect("persisted session file");
    first.dispose().await;
    let resumed = open_session(
        &recorder,
        &dir,
        SessionManager::open(&session_file, Some(&session_dir), None, None).expect("reopen"),
        json!({}),
        None,
    )
    .await;
    assert_eq!(resumed.session_id(), raw_session_id);
    prompt(&resumed, "after resume").await;
    resumed.dispose().await;
    let other = open_session(&recorder, &dir, in_memory(&dir), json!({}), None).await;
    prompt(&other, "another session").await;
    other.dispose().await;

    let requests = recorder.requests();
    let keys: Vec<_> = requests.iter().map(hashed_key).collect();
    assert_eq!(keys.len(), 4);
    assert_eq!(keys[1], keys[0]);
    assert_eq!(keys[2], keys[0]);
    assert_ne!(keys[3], keys[0]);
    for request in &requests {
        let wire = format!("{:?}{}", request.headers, request.body);
        assert!(!wire.contains(&raw_session_id));
        assert!(!wire.contains(&raw_session_id.replace('-', "")));
    }
}

#[tokio::test]
async fn the_affinity_header_carries_the_hashed_key() {
    let recorder = Recorder::start().await;
    let dir = tempfile::tempdir().expect("isolated SDK");
    let session = open_session(
        &recorder,
        &dir,
        in_memory(&dir),
        json!({}),
        Some(json!({"sendSessionAffinityHeaders":true})),
    )
    .await;
    prompt(&session, "hello").await;
    session.dispose().await;

    let requests = recorder.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].headers.get("x-session-affinity"),
        Some(&hashed_key(&requests[0]))
    );
}

#[tokio::test]
async fn the_setting_opts_out_and_the_key_leaves_the_rest_of_the_body_unchanged() {
    let recorder = Recorder::start().await;
    let dir = tempfile::tempdir().expect("isolated SDK");
    for settings in [json!({}), json!({"promptCache":{"sessionAffinity":false}})] {
        let session = open_session(&recorder, &dir, in_memory(&dir), settings, None).await;
        prompt(&session, "same prompt").await;
        session.dispose().await;
    }

    let requests = recorder.requests();
    let [keyed, opted_out] = requests.as_slice() else {
        panic!("expected two requests, got {}", requests.len());
    };
    hashed_key(keyed);
    assert!(opted_out.body.get("metadata").is_none());
    assert!(!opted_out.headers.contains_key("x-session-affinity"));
    assert_eq!(keyed.comparable_body(), opted_out.comparable_body());
}

#[tokio::test]
async fn a_model_whose_compat_disables_affinity_gets_no_key() {
    let recorder = Recorder::start().await;
    let dir = tempfile::tempdir().expect("isolated SDK");
    let session = open_session(
        &recorder,
        &dir,
        in_memory(&dir),
        json!({}),
        Some(json!({"sendSessionAffinityHeaders":false})),
    )
    .await;
    prompt(&session, "hello").await;
    session.dispose().await;

    let requests = recorder.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].body.get("metadata").is_none());
    assert!(!requests[0].headers.contains_key("x-session-affinity"));
}
