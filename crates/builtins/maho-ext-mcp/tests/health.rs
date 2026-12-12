use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
use maho_ext_mcp::{
    config_schema::*,
    connection::{ServerConnection, ServerConnectionState},
    health::{MCP_PING_STALE_MS, MCP_PING_TIMEOUT_MS, McpHealthState},
    log::McpLogger,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

async fn health_fixture() -> (
    String,
    Arc<AtomicUsize>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let pings = Arc::new(AtomicUsize::new(0));
    let observed = pings.clone();
    let app=Router::new().route("/mcp",post(move|Json(request):Json<Value>|{let observed=observed.clone();async move {
        if request.get("id").is_none(){return StatusCode::ACCEPTED.into_response();}
        let method=request["method"].as_str().unwrap_or_default();if method=="ping"{observed.fetch_add(1,Ordering::SeqCst);}
        // A legacy server does not know modern discovery: a generic JSON-RPC error selects the legacy era.
        if method=="server/discover"{return Json(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"Method not found"}})).into_response();}
        let result=match method {"initialize"=>json!({"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"health","version":"1"}}),_=>json!({})};
        Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result})).into_response()
    }}));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("health listener");
    let address = listener.local_addr().expect("listener address");
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .expect("health server");
    });
    (format!("http://{address}/mcp"), pings, stop, task)
}

fn connection(url: String, root: &std::path::Path) -> Arc<ServerConnection> {
    ServerConnection::new(
        "health",
        McpServerConfig {
            enabled: Some(true),
            transport: Some(Transport::Http),
            url: Some(url),
            auth: Some(Auth::Disabled(false)),
            connect_timeout_ms: Some(2000.0),
            ..Default::default()
        },
        None,
        Arc::new(Mutex::new(
            McpLogger::new("health", root, None).expect("health logger"),
        )),
    )
}

#[tokio::test]
async fn successful_ping_is_cached_within_health_window() {
    let (url, pings, stop, server) = health_fixture().await;
    let root = tempfile::tempdir().unwrap();
    let connection = connection(url, root.path());
    let health = McpHealthState::default();
    health.ensure_connection(&connection).await.unwrap();
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    assert_eq!(pings.load(Ordering::SeqCst), 1);
    health.ensure_connection(&connection).await.unwrap();
    assert_eq!(pings.load(Ordering::SeqCst), 1);
    connection.dispose().await.unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn stale_successful_ping_window_triggers_one_revalidation() {
    let (url, pings, stop, server) = health_fixture().await;
    let root = tempfile::tempdir().unwrap();
    let connection = connection(url, root.path());
    let health = McpHealthState::default();
    health.ensure_connection(&connection).await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(MCP_PING_STALE_MS + 1)).await;
    tokio::time::resume();
    health.ensure_connection(&connection).await.unwrap();
    assert_eq!(pings.load(Ordering::SeqCst), 2);
    connection.dispose().await.unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn degraded_connection_is_reconnected_by_health_check() {
    let (url, _, stop, server) = health_fixture().await;
    let root = tempfile::tempdir().unwrap();
    let connection = connection(url, root.path());
    let health = McpHealthState::default();
    health.ensure_connection(&connection).await.unwrap();
    connection.mark_failure(ServerConnectionState::Degraded, None);
    health.ensure_connection(&connection).await.unwrap();
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    assert_eq!(connection.generation(), 1);
    connection.dispose().await.unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn native_health_stdio_peer() {
    if std::env::var("MHC_HEALTH_STDIO_PEER").as_deref() != Ok("1") {
        return;
    }
    use std::io::{BufRead, Write};
    let mut output = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        if request.get("id").is_none() {
            continue;
        }
        if request["method"] == "server/discover" {
            writeln!(output,"{}",json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"Method not found"}})).unwrap();
            output.flush().unwrap();
            continue;
        }
        let result = if request["method"] == "initialize" {
            json!({"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"health-stdio","version":"1"}})
        } else {
            json!({})
        };
        writeln!(
            output,
            "{}",
            json!({"jsonrpc":"2.0","id":request["id"],"result":result})
        )
        .unwrap();
        output.flush().unwrap();
    }
}

#[tokio::test]
async fn killed_native_process_is_observed_and_renewed() {
    let root = tempfile::tempdir().unwrap();
    let connection = ServerConnection::new(
        "health-stdio",
        McpServerConfig {
            enabled: Some(true),
            transport: Some(Transport::Stdio),
            command: Some(
                std::env::current_exe()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            ),
            args: Some(vec![
                "--exact".into(),
                "health::native_health_stdio_peer".into(),
                "--nocapture".into(),
            ]),
            env: Some(std::collections::BTreeMap::from([(
                "MHC_HEALTH_STDIO_PEER".into(),
                "1".into(),
            )])),
            connect_timeout_ms: Some(2000.0),
            ..Default::default()
        },
        None,
        Arc::new(Mutex::new(
            McpLogger::new("health-stdio", root.path(), None).unwrap(),
        )),
    );
    let health = McpHealthState::default();
    health.ensure_connection(&connection).await.unwrap();
    let first = connection.get_root_pid().unwrap();
    let mut states = connection.on_state_change();
    #[cfg(unix)]
    assert!(
        std::process::Command::new("kill")
            .args(["-KILL", "--", &first.to_string()])
            .status()
            .unwrap()
            .success()
    );
    #[cfg(windows)]
    assert!(
        std::process::Command::new("taskkill")
            .args(["/F", "/PID", &first.to_string()])
            .status()
            .unwrap()
            .success()
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if states.recv().await.unwrap().state == ServerConnectionState::Degraded {
                break;
            }
        }
    })
    .await
    .unwrap();
    health.ensure_connection(&connection).await.unwrap();
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    assert_ne!(connection.get_root_pid().unwrap(), first);
    assert_eq!(connection.generation(), 1);
    connection.dispose().await.unwrap();
}

/// A scripted HTTP peer recording every method. `modern` answers discovery (and refuses `ping`, which 2026-07-28
/// removed); `gate` holds each `tools/call` until it is notified; `drop_ping` never answers `ping`.
#[derive(Clone, Default)]
struct Peer {
    modern: bool,
    drop_ping: bool,
    methods: Arc<Mutex<Vec<String>>>,
    gate: Arc<tokio::sync::Notify>,
    hold_calls: bool,
    /// Once set, a modern `server/discover` answers with a JSON-RPC error.
    discover_fails: Arc<std::sync::atomic::AtomicBool>,
    call_seen: Arc<tokio::sync::Notify>,
    ping_seen: Arc<tokio::sync::Notify>,
}
impl Peer {
    fn count(&self, method: &str) -> usize {
        self.methods
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| *entry == method)
            .count()
    }
    async fn serve(&self) -> (String, tokio::task::JoinHandle<()>) {
        let peer = self.clone();
        let app = Router::new().route(
            "/mcp",
            post(move |Json(request): Json<Value>| {
                let peer = peer.clone();
                async move {
                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                    peer.methods.lock().unwrap().push(method.clone());
                    if request.get("id").is_none() {
                        return StatusCode::ACCEPTED.into_response();
                    }
                    let id = request["id"].clone();
                    let error = |code: i64| {
                        Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":"Method not found"}}))
                            .into_response()
                    };
                    let result = match method.as_str() {
                        "server/discover"
                            if peer.modern && peer.discover_fails.load(Ordering::SeqCst) =>
                        {
                            return error(-32603);
                        }
                        "server/discover" if peer.modern => json!({
                            "resultType": "complete",
                            "supportedVersions": ["2026-07-28"],
                            "capabilities": {"tools": {}},
                        }),
                        "server/discover" => return error(-32601),
                        "ping" if peer.modern => return error(-32601),
                        "ping" if peer.drop_ping => {
                            peer.ping_seen.notify_one();
                            std::future::pending::<()>().await;
                            json!({})
                        }
                        "initialize" => json!({"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"health","version":"1"}}),
                        "tools/call" => {
                            if peer.hold_calls {
                                peer.call_seen.notify_one();
                                peer.gate.notified().await;
                            }
                            json!({"content": []})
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
        (format!("http://{address}/mcp"), task)
    }
}

/// No state change was published since `changes` subscribed.
fn assert_no_state_change(
    changes: &mut tokio::sync::broadcast::Receiver<
        maho_ext_mcp::connection_types::ServerConnectionStateChangedEvent,
    >,
) {
    assert!(matches!(
        changes.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
}

// modern-health-no-ping.test.ts "skips the pre-call staleness probe and keeps the connection" (MCP conformance
// D-23): 2026-07-28 removed ping, so no pre-call probe is sent on a modern connection, however long it was quiet.
#[tokio::test]
async fn modern_connection_skips_the_pre_call_staleness_probe() {
    let peer = Peer {
        modern: true,
        ..Default::default()
    };
    let (url, server) = peer.serve().await;
    let root = tempfile::tempdir().unwrap();
    let connection = connection(url, root.path());
    let health = McpHealthState::default();
    health.ensure_connection(&connection).await.unwrap();
    let mut states = connection.on_state_change();
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(MCP_PING_STALE_MS + 1_000)).await;
    tokio::time::resume();
    health.ensure_connection(&connection).await.unwrap();
    assert_eq!(peer.count("ping"), 0);
    assert_eq!(peer.count("server/discover"), 1);
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    assert_no_state_change(&mut states);
    connection.dispose().await.unwrap();
    server.abort();
}

// modern-health-no-ping.test.ts "probes a keep-alive connection with server/discover and stays connected": the
// keep-alive probe of a modern connection is `server/discover`, never `ping`.
#[tokio::test]
async fn modern_liveness_probe_asks_server_discover() {
    let peer = Peer {
        modern: true,
        ..Default::default()
    };
    let (url, server) = peer.serve().await;
    let root = tempfile::tempdir().unwrap();
    let connection = connection(url, root.path());
    connection.connect().await.unwrap();
    for _ in 0..3 {
        maho_ext_mcp::health::probe_mcp_liveness(&connection, Duration::from_secs(2))
            .await
            .unwrap();
    }
    assert_eq!(peer.count("ping"), 0);
    assert_eq!(peer.count("server/discover"), 4);
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    connection.dispose().await.unwrap();
    server.abort();
}

// modern-health-no-ping.test.ts: any JSON-RPC answer to `server/discover`, even an error, proves the server alive.
#[tokio::test]
async fn a_discover_error_still_proves_a_modern_server_alive() {
    let peer = Peer {
        modern: true,
        ..Default::default()
    };
    let (url, server) = peer.serve().await;
    let root = tempfile::tempdir().unwrap();
    let connection = connection(url, root.path());
    connection.connect().await.unwrap();
    peer.discover_fails.store(true, Ordering::SeqCst);
    maho_ext_mcp::health::probe_mcp_liveness(&connection, Duration::from_secs(2))
        .await
        .expect("a JSON-RPC error answer is a live server");
    assert_eq!(peer.count("server/discover"), 2);
    assert_eq!(peer.count("ping"), 0);
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    connection.dispose().await.unwrap();
    server.abort();
}

// health-busy-connection.test.ts "keeps a long call on a serial server alive when a second call arrives after the
// ping window" (D-33): a request on the wire is the liveness evidence, so no probe is sent and nothing renews.
// The connect handshake runs on the real clock (a paused clock auto-advances past its 2 s budget while the socket
// is still pending); the clock is paused once the connection is up: the stale window is advanced explicitly, and
// the long call's own 10 s budget (on the same clock) cannot expire while it is gated — real time must not decide
// the rest of this test.
#[tokio::test]
async fn a_call_on_the_wire_keeps_a_busy_legacy_connection_without_a_probe() {
    let peer = Peer {
        hold_calls: true,
        ..Default::default()
    };
    let (url, server) = peer.serve().await;
    let root = tempfile::tempdir().unwrap();
    let connection = connection(url, root.path());
    let health = Arc::new(McpHealthState::default());
    health.ensure_connection(&connection).await.unwrap();
    let pings = peer.count("ping");
    let mut states = connection.on_state_change();
    let client = connection.client().unwrap();
    let call_seen = peer.call_seen.notified();
    let first = tokio::spawn({
        let health = health.clone();
        async move {
            health
                .track_mcp_request(client.request(
                    "tools/call",
                    json!({"name": "tool_1"}),
                    // Longer than the stale window the clock is advanced by below, so the gated call's own budget
                    // (on the same clock) cannot expire before the test releases it.
                    Duration::from_millis(MCP_PING_STALE_MS + 60_000),
                ))
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), call_seen)
        .await
        .expect("the long call reached the server");
    // The clock is paused only around the explicit advance: the socket I/O before it and the gated call's release
    // after it run on real time, so no auto-advance can end a request budget while a read is still pending.
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(MCP_PING_STALE_MS + 1_000)).await;
    health.ensure_connection(&connection).await.unwrap();
    tokio::time::resume();
    peer.gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .unwrap()
        .unwrap()
        .expect("the long call completes");
    assert_eq!(peer.count("ping"), pings);
    assert_eq!(peer.count("tools/call"), 1);
    assert_eq!(connection.generation(), 0);
    assert_no_state_change(&mut states);
    connection.dispose().await.unwrap();
    server.abort();
}

// health-busy-connection.test.ts "sends the call when an idle server leaves the probe unanswered" (D-33): an
// unanswered probe proves nothing while the transport is open, so the connection is neither degraded nor renewed.
#[tokio::test]
async fn an_unanswered_probe_leaves_an_open_legacy_connection_alone() {
    let peer = Peer {
        drop_ping: true,
        ..Default::default()
    };
    let (url, server) = peer.serve().await;
    let root = tempfile::tempdir().unwrap();
    let connection = connection(url, root.path());
    connection.connect().await.unwrap();
    let mut states = connection.on_state_change();
    let health = Arc::new(McpHealthState::default());
    let ping_seen = peer.ping_seen.notified();
    let probe = tokio::spawn({
        let (health, connection) = (health.clone(), connection.clone());
        async move { health.ensure_connection(&connection).await }
    });
    tokio::time::timeout(Duration::from_secs(5), ping_seen)
        .await
        .expect("the probe reached the server");
    // Exactly the probe's own deadline passes on the virtual clock.
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(MCP_PING_TIMEOUT_MS)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(5), probe)
        .await
        .unwrap()
        .unwrap()
        .expect("the call goes ahead");
    assert_eq!(peer.count("ping"), 1);
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    assert_eq!(connection.generation(), 0);
    assert_no_state_change(&mut states);
    connection.dispose().await.unwrap();
    server.abort();
}
