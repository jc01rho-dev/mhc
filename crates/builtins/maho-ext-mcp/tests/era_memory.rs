//! Port of senpi test/mcp/era-protocol-setting.test.ts, era-memory.test.ts and the D-35 silent-probe case
//! (senpi#7857): the `protocol` setting pins the revision, a connection remembers its server's era across renewals,
//! and a legacy stdio server that stops answering after the probe is restarted once without it.
use crate::support;
use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
use maho_ext_mcp::modern::era_memory::{McpEra, McpEraMemory, track_legacy_initialize};
use maho_ext_mcp::{
    config::validate_raw,
    config_schema::{Auth, McpServerConfig, ProtocolSetting, Transport},
    connection::{ServerConnection, ServerConnectionState},
    log::McpLogger,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

/// What the HTTP peer answers: `LEGACY` has no discovery, `MODERN` answers it, `TRANSIENT` answers discovery with a
/// 503 (`Retry-After: 0`) and everything else normally, `CHALLENGE` answers every POST with 401.
const LEGACY: u8 = 0;
const MODERN: u8 = 1;
const TRANSIENT: u8 = 2;
const CHALLENGE: u8 = 3;

/// An HTTP peer recording every method; `modern` answers discovery, else discovery is method-not-found (legacy).
async fn peer(modern: bool) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    peer_switch(Arc::new(AtomicU8::new(if modern {
        MODERN
    } else {
        LEGACY
    })))
    .await
}

/// The same peer whose behaviour the test switches while connections are open (`LEGACY`, `MODERN`, ...).
async fn peer_switch(
    behaviour: Arc<AtomicU8>,
) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = methods.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |Json(request): Json<Value>| {
            let seen = seen.clone();
            let behaviour = behaviour.clone();
            async move {
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                seen.lock().unwrap().push(method.clone());
                let behaviour = behaviour.load(Ordering::SeqCst);
                if behaviour == CHALLENGE {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                if request.get("id").is_none() {
                    return StatusCode::ACCEPTED.into_response();
                }
                let id = request["id"].clone();
                let result = match method.as_str() {
                    "server/discover" if behaviour == TRANSIENT => {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            [("Retry-After", "0")],
                            "unavailable",
                        )
                            .into_response();
                    }
                    "server/discover" if behaviour == MODERN => json!({
                        "resultType": "complete",
                        "supportedVersions": ["2026-07-28"],
                        "capabilities": {"tools": {}},
                    }),
                    "server/discover" => {
                        return Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}))
                            .into_response();
                    }
                    "initialize" => {
                        json!({"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"era","version":"1"}})
                    }
                    _ => json!({}),
                };
                Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}/mcp"), methods, task)
}

fn http_connection(
    url: String,
    protocol: Option<ProtocolSetting>,
    root: &std::path::Path,
) -> Arc<ServerConnection> {
    ServerConnection::new(
        "era",
        McpServerConfig {
            enabled: Some(true),
            transport: Some(Transport::Http),
            url: Some(url),
            auth: Some(Auth::Disabled(false)),
            protocol,
            connect_timeout_ms: Some(5000.0),
            ..Default::default()
        },
        None,
        Arc::new(Mutex::new(McpLogger::new("era", root, None).unwrap())),
    )
}

fn count(methods: &Mutex<Vec<String>>, method: &str) -> usize {
    methods
        .lock()
        .unwrap()
        .iter()
        .filter(|entry| *entry == method)
        .count()
}

// era-protocol-setting.test.ts: the config accepts `protocol: "auto" | "legacy" | "2026-07-28"` and nothing else.
#[test]
fn the_protocol_setting_is_validated() {
    for (value, expected) in [
        ("auto", ProtocolSetting::Auto),
        ("legacy", ProtocolSetting::Legacy),
        ("2026-07-28", ProtocolSetting::Modern),
    ] {
        let raw =
            validate_raw(json!({"mcpServers":{"x":{"command":"node","protocol":value}}})).unwrap();
        assert_eq!(raw.mcp_servers.unwrap()["x"].protocol, Some(expected));
    }
    assert!(
        validate_raw(json!({"mcpServers":{"x":{"command":"node","protocol":"2025-06-18"}}}))
            .is_err()
    );
}

// era-protocol-setting.test.ts "legacy starts with initialize, as pi does": no discovery probe is sent.
#[tokio::test]
async fn protocol_legacy_starts_with_initialize() {
    let (url, methods, server) = peer(false).await;
    let root = tempfile::tempdir().unwrap();
    let connection = http_connection(url, Some(ProtocolSetting::Legacy), root.path());
    connection.connect().await.unwrap();
    assert_eq!(count(&methods, "server/discover"), 0);
    assert_eq!(
        methods.lock().unwrap().first().map(String::as_str),
        Some("initialize")
    );
    connection.dispose().await.unwrap();
    server.abort();
}

// era-protocol-setting.test.ts "2026-07-28 refuses a legacy server instead of falling back".
#[tokio::test]
async fn protocol_2026_07_28_refuses_a_legacy_server() {
    let (url, methods, server) = peer(false).await;
    let root = tempfile::tempdir().unwrap();
    let connection = http_connection(url, Some(ProtocolSetting::Modern), root.path());
    let Err(error) = connection.connect().await else {
        panic!("a legacy server fails");
    };
    assert!(
        error.message.contains("requires the 2026-07-28 revision"),
        "{}",
        error.message
    );
    assert_eq!(count(&methods, "initialize"), 0);
    connection.dispose().await.unwrap();
    server.abort();
}

// era-memory.test.ts "reconnects to a legacy server skip the discovery probe" (D-36).
#[tokio::test]
async fn a_renewed_connection_to_a_legacy_server_skips_the_probe() {
    let (url, methods, server) = peer(false).await;
    let root = tempfile::tempdir().unwrap();
    let connection = http_connection(url, None, root.path());
    connection.connect().await.unwrap();
    assert_eq!(count(&methods, "server/discover"), 1);
    connection.renew().await.unwrap();
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    assert_eq!(count(&methods, "server/discover"), 1);
    assert_eq!(count(&methods, "initialize"), 2);
    connection.dispose().await.unwrap();
    server.abort();
}

// era-memory.test.ts: a remembered modern server is still spoken to in the modern revision after a renewal.
#[tokio::test]
async fn a_renewed_connection_to_a_modern_server_stays_modern() {
    let (url, methods, server) = peer(true).await;
    let root = tempfile::tempdir().unwrap();
    let connection = http_connection(url, None, root.path());
    connection.connect().await.unwrap();
    connection.renew().await.unwrap();
    assert!(maho_ext_mcp::modern::request::is_modern_mcp_client(
        &connection.client().unwrap()
    ));
    assert_eq!(count(&methods, "initialize"), 0);
    connection.dispose().await.unwrap();
    server.abort();
}

/// A stdio peer as a node script: it counts its own starts through the marker file and appends `<start>:<method>` for
/// every request it receives. `PEER` picks the behaviour: `legacy` answers like a legacy server (no discovery),
/// `silent-once` never answers on its first start, `modern-then-silent` answers discovery as a modern server on its
/// first start and ignores discovery from then on while answering `initialize` like a legacy server.
const STDIO_PEER: &str = r#"
const fs = require('node:fs');
const readline = require('node:readline');
const marker = process.env.MARKER;
const peer = process.env.PEER;
const start = (fs.existsSync(marker) ? fs.readFileSync(marker, 'utf8').split('\n').filter(l => l.startsWith('start')).length : 0) + 1;
fs.appendFileSync(marker, 'start\n');
const send = x => process.stdout.write(JSON.stringify(x) + '\n');
readline.createInterface({ input: process.stdin }).on('line', line => {
  const x = JSON.parse(line);
  if (x.id === undefined) return;
  fs.appendFileSync(marker, start + ':' + x.method + '\n');
  const legacy = () => {
    if (x.method === 'initialize') send({ jsonrpc: '2.0', id: x.id, result: { protocolVersion: '2025-11-25', capabilities: {}, serverInfo: { name: 'peer', version: '1' } } });
    else if (x.method === 'server/discover') send({ jsonrpc: '2.0', id: x.id, error: { code: -32601, message: 'Method not found' } });
    else send({ jsonrpc: '2.0', id: x.id, result: {} });
  };
  if (peer === 'legacy') return legacy();
  if (peer === 'silent-once') return start === 1 ? undefined : legacy();
  if (start === 1) {
    if (x.method === 'server/discover') send({ jsonrpc: '2.0', id: x.id, result: { resultType: 'complete', supportedVersions: ['2026-07-28'], capabilities: {}, _meta: { 'io.modelcontextprotocol/serverInfo': { name: 'peer', version: '1' } } } });
    else send({ jsonrpc: '2.0', id: x.id, result: {} });
    return;
  }
  if (x.method === 'server/discover') return;
  legacy();
});
"#;

fn stdio_connection(
    peer: &str,
    protocol: Option<ProtocolSetting>,
    root: &std::path::Path,
    marker: &std::path::Path,
) -> Arc<ServerConnection> {
    ServerConnection::new(
        "stdio-era",
        McpServerConfig {
            enabled: Some(true),
            transport: Some(Transport::Stdio),
            command: Some(support::node()),
            args: Some(vec!["-e".into(), STDIO_PEER.into()]),
            env: Some(std::collections::BTreeMap::from([
                ("MARKER".into(), marker.to_string_lossy().into_owned()),
                ("PEER".into(), peer.into()),
            ])),
            protocol,
            connect_timeout_ms: Some(8000.0),
            ..Default::default()
        },
        None,
        Arc::new(Mutex::new(McpLogger::new("stdio-era", root, None).unwrap())),
    )
}

fn marker_lines(marker: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(marker)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

// D-35 (era-protocol-setting.test.ts "a legacy stdio server that stops answering after the discovery probe is
// restarted once without the probe"): the first child received the probe and then `initialize` (the silent path, not
// the restart for a child that wrote non-JSON), and the restarted child answers `initialize` with no probe.
#[tokio::test]
async fn a_silent_legacy_stdio_server_is_restarted_once_without_the_probe() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("starts.log");
    let connection = stdio_connection("silent-once", None, root.path(), &marker);
    let started = Instant::now();
    connection
        .connect()
        .await
        .expect("the restarted child answers");
    assert!(started.elapsed() < Duration::from_secs(8));
    let lines = marker_lines(&marker);
    assert_eq!(lines.iter().filter(|line| *line == "start").count(), 2);
    assert!(lines.contains(&"1:server/discover".to_owned()), "{lines:?}");
    assert!(lines.contains(&"1:initialize".to_owned()), "{lines:?}");
    assert!(lines.contains(&"2:initialize".to_owned()), "{lines:?}");
    assert!(
        !lines.contains(&"2:server/discover".to_owned()),
        "{lines:?}"
    );
    connection.dispose().await.unwrap();
}

// era-protocol-setting.test.ts "legacy starts with initialize": a stdio server under `protocol: legacy` is not probed.
#[tokio::test]
async fn stdio_protocol_legacy_skips_the_probe() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("starts.log");
    let connection = stdio_connection(
        "legacy",
        Some(ProtocolSetting::Legacy),
        root.path(),
        &marker,
    );
    connection.connect().await.unwrap();
    let lines = marker_lines(&marker);
    assert!(lines.contains(&"1:initialize".to_owned()), "{lines:?}");
    assert!(
        !lines.iter().any(|line| line.ends_with(":server/discover")),
        "{lines:?}"
    );
    connection.dispose().await.unwrap();
}

// era-protocol-setting.test.ts "2026-07-28 refuses a legacy server" over stdio: no `initialize` is sent.
#[tokio::test]
async fn stdio_protocol_2026_07_28_refuses_a_legacy_server() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("starts.log");
    let connection = stdio_connection(
        "legacy",
        Some(ProtocolSetting::Modern),
        root.path(),
        &marker,
    );
    let Err(error) = connection.connect().await else {
        panic!("a legacy stdio server fails under protocol 2026-07-28");
    };
    assert!(
        error.message.contains("requires the 2026-07-28 revision"),
        "{}",
        error.message
    );
    let lines = marker_lines(&marker);
    assert!(
        !lines.iter().any(|line| line.ends_with(":initialize")),
        "{lines:?}"
    );
    connection.dispose().await.unwrap();
}

// era-memory.test.ts (D-36): a remembered modern stdio server that does not answer discovery in time on a renewal
// (a cold start) is not refused; its memory is dropped and it takes the `auto` silent path, so the renewal succeeds.
#[tokio::test]
async fn a_remembered_modern_stdio_server_that_goes_silent_is_not_refused() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("starts.log");
    let connection = stdio_connection("modern-then-silent", None, root.path(), &marker);
    connection.connect().await.unwrap();
    assert!(maho_ext_mcp::modern::request::is_modern_mcp_client(
        &connection.client().unwrap()
    ));
    connection
        .renew()
        .await
        .expect("a silent child is not refused by a remembered era");
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    assert!(!maho_ext_mcp::modern::request::is_modern_mcp_client(
        &connection.client().unwrap()
    ));
    let lines = marker_lines(&marker);
    assert!(lines.contains(&"2:initialize".to_owned()), "{lines:?}");
    connection.dispose().await.unwrap();
}

// era-memory.test.ts: `trackLegacyInitialize` remembers a successful legacy initialize and forgets the era when
// `initialize` is refused: with any error reply (senpi#4377: one exit on a slow start marks a server as legacy, and a
// modern one must be able to lose that mark), or with HTTP 404/405. A failure without a reply leaves the memory as it was.
#[test]
fn a_legacy_initialize_refused_with_a_reply_forgets_the_era() {
    let memory = McpEraMemory::default();
    track_legacy_initialize(&memory, None, true);
    assert_eq!(memory.era(), Some(McpEra::Legacy));
    for cause in [json!({"status": 500}), json!({"message": "closed"})] {
        track_legacy_initialize(&memory, Some(&cause), false);
        assert_eq!(memory.era(), Some(McpEra::Legacy), "{cause}");
    }
    track_legacy_initialize(&memory, None, false);
    assert_eq!(memory.era(), Some(McpEra::Legacy));
    for cause in [
        json!({"code": -32601}),
        json!({"code": -32602}),
        json!({"code": -32020, "data": {"supported": ["2026-07-28"]}}),
        json!({"status": 404}),
        json!({"status": 405}),
    ] {
        memory.remember(McpEra::Legacy);
        track_legacy_initialize(&memory, Some(&cause), false);
        assert_eq!(memory.era(), None, "{cause}");
    }
}

// era-memory.test.ts: a remembered modern server that turns legacy is refused once, which drops the memory, and the
// next connect probes again and recovers on the legacy wire.
#[tokio::test]
async fn a_remembered_modern_server_that_turned_legacy_is_refused_once_then_recovered() {
    let behaviour = Arc::new(AtomicU8::new(MODERN));
    let (url, methods, server) = peer_switch(behaviour.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let connection = http_connection(url, None, root.path());
    connection.connect().await.unwrap();
    behaviour.store(LEGACY, Ordering::SeqCst);
    let Err(error) = connection.renew().await else {
        panic!("the renewal is refused");
    };
    assert!(
        error
            .message
            .contains("stopped speaking the modern revision"),
        "{}",
        error.message
    );
    assert_eq!(count(&methods, "initialize"), 0);
    connection
        .renew()
        .await
        .expect("the next connect probes and recovers");
    assert_eq!(count(&methods, "initialize"), 1);
    connection.dispose().await.unwrap();
    server.abort();
}

// era-memory.test.ts: a remembered era is a hint. Discovery that fails for a transient reason (here a 503) does not
// turn the renewal into a modern-required failure: it proceeds as `auto` and the hint is dropped.
#[tokio::test]
async fn a_remembered_modern_era_does_not_fail_a_renewal_on_a_transient_discovery_failure() {
    let behaviour = Arc::new(AtomicU8::new(MODERN));
    let (url, methods, server) = peer_switch(behaviour.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let connection = http_connection(url, None, root.path());
    connection.connect().await.unwrap();
    behaviour.store(TRANSIENT, Ordering::SeqCst);
    connection
        .renew()
        .await
        .expect("a transient discovery failure is not a modern-required failure");
    assert_eq!(count(&methods, "initialize"), 1);
    connection.dispose().await.unwrap();
    server.abort();
}

// An auth challenge on discovery is an authentication problem, not a modern-required one, whether the modern era is
// pinned by the setting or only remembered: the connect proceeds to `initialize`, which meets the same challenge.
#[tokio::test]
async fn an_auth_challenge_on_discovery_is_not_reported_as_modern_required() {
    for protocol in [Some(ProtocolSetting::Modern), None] {
        let behaviour = Arc::new(AtomicU8::new(CHALLENGE));
        let (url, methods, server) = peer_switch(behaviour.clone()).await;
        let root = tempfile::tempdir().unwrap();
        let connection = http_connection(url, protocol, root.path());
        let Err(error) = connection.connect().await else {
            panic!("a 401 fails the connect");
        };
        assert!(
            !error.message.contains("requires the 2026-07-28 revision")
                && !error
                    .message
                    .contains("stopped speaking the modern revision"),
            "{}",
            error.message
        );
        assert!(count(&methods, "initialize") >= 1, "{protocol:?}");
        connection.dispose().await.unwrap();
        server.abort();
    }
}
