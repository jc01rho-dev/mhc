//! Port of senpi test/mcp/request-timeout-progress.test.ts (senpi#7856, D-29), legacy and modern eras: a tool call's
//! request timeout restarts on each progress report, a silent call is cancelled at the request timeout, and a call
//! that reports progress forever ends at ten times the request timeout. Time is the behaviour under test; the request
//! timeout is scaled down from the 60 s default so the margins stay wide: a reporting call uses a timeout five times
//! its report interval.
//!
//! Also the call path's own retry: a gateway status the server answered with is left to the HTTP retry layer, so a
//! `tools/call` is not replayed on top of it.
use axum::{
    Json, Router,
    body::Body,
    http::{StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
    routing::post,
};
use maho_ext_mcp::{
    catalog::McpToolCatalogEntry,
    config_schema::{Auth, McpServerConfig, Transport},
    connection::ServerConnection,
    expose::call::call_mcp_tool,
    log::McpLogger,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const REQUEST_TIMEOUT: Duration = Duration::from_millis(300);
/// A reporting call: reports every 200 ms against a 1 s timeout, and 11 reports outlast two timeouts.
const STEADY_REQUEST_TIMEOUT: Duration = Duration::from_millis(1000);
const STEADY_REPORT_EVERY: Duration = Duration::from_millis(200);
const STEADY_REPORTS: u64 = 11;

fn progress_event(token: &Value, progress: u64) -> String {
    format!(
        "data: {}\n\n",
        json!({"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":token,"progress":progress}})
    )
}

/// The tool named in the call decides its pace: `steady` reports every 200 ms and answers after 11 reports, `silent`
/// never writes, `forever` reports every 50 ms and never answers. A modern result names its `resultType`.
fn tool_call_stream(name: &str, id: Value, token: Value, modern: bool) -> Response {
    let (every, reports) = match name {
        "steady" => (STEADY_REPORT_EVERY, Some(STEADY_REPORTS)),
        "forever" => (Duration::from_millis(50), None),
        _ => (Duration::from_secs(3600), None),
    };
    let stream = futures::stream::unfold(0u64, move |sent| {
        let (id, token) = (id.clone(), token.clone());
        async move {
            if reports == Some(sent) {
                return None;
            }
            tokio::time::sleep(every).await;
            let chunk = if reports == Some(sent + 1) {
                format!(
                    "{}data: {}\n\n",
                    progress_event(&token, sent + 1),
                    if modern {
                        json!({"jsonrpc":"2.0","id":id,"result":{"resultType":"complete","content":[{"type":"text","text":"done"}]}})
                    } else {
                        json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"done"}]}})
                    }
                )
            } else {
                progress_event(&token, sent + 1)
            };
            Some((Ok::<_, std::io::Error>(chunk), sent + 1))
        }
    });
    Response::builder()
        .header(CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

async fn serve(modern: bool) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = methods.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |Json(request): Json<Value>| {
            let seen = seen.clone();
            async move {
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                seen.lock().unwrap().push(method.clone());
                if request.get("id").is_none() {
                    return StatusCode::ACCEPTED.into_response();
                }
                let id = request["id"].clone();
                let result = match method.as_str() {
                    "server/discover" if modern => {
                        json!({
                            "resultType": "complete",
                            "supportedVersions": ["2026-07-28"],
                            "capabilities": {"tools": {}},
                            "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "pace", "version": "1"}},
                        })
                    }
                    "server/discover" => {
                        return Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}))
                            .into_response();
                    }
                    "initialize" => {
                        json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"pace","version":"1"}})
                    }
                    "tools/call" => {
                        let name = request["params"]["name"].as_str().unwrap_or_default();
                        let token = request["params"]["_meta"]["progressToken"].clone();
                        return match name {
                            // A gateway status the server answered with: the HTTP layer alone decides on a resend.
                            "bad_gateway" => (StatusCode::BAD_GATEWAY, "bad gateway").into_response(),
                            "unavailable" => Response::builder()
                                .status(StatusCode::SERVICE_UNAVAILABLE)
                                .header("Retry-After", "0")
                                .body(Body::from("unavailable"))
                                .unwrap(),
                            _ => tool_call_stream(name, id, token, modern),
                        };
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

fn pace_config(url: String) -> McpServerConfig {
    McpServerConfig {
        enabled: Some(true),
        transport: Some(Transport::Http),
        url: Some(url),
        auth: Some(Auth::Disabled(false)),
        connect_timeout_ms: Some(5000.0),
        ..Default::default()
    }
}

async fn entry(
    url: String,
    root: &std::path::Path,
    tool: &str,
    request_timeout: Duration,
) -> McpToolCatalogEntry {
    let connection = ServerConnection::new(
        "pace",
        pace_config(url),
        None,
        Arc::new(Mutex::new(McpLogger::new("pace", root, None).unwrap())),
    );
    connection.connect().await.unwrap();
    entry_for_connection(connection, tool, request_timeout)
}

fn entry_for_connection(
    connection: Arc<ServerConnection>,
    tool: &str,
    request_timeout: Duration,
) -> McpToolCatalogEntry {
    McpToolCatalogEntry {
        server: "pace".into(),
        tool: tool.into(),
        schema: json!({"type":"object"}),
        output_schema: None,
        modern: false,
        description: None,
        annotations: None,
        request_timeout,
        client: None,
        runtime: None,
        connection: Some(connection),
        ensure_connected: None,
        ensure_fresh: None,
        agent_dir: None,
        artifacts: None,
        output_guard: None,
        request_origin: None,
        invocation: None,
    }
}

/// An entry with its runtime (connection, lifecycle, health), the shape a registered tool has: the call path then wraps
/// the send in its connection-failure retry.
async fn entry_with_runtime(
    url: String,
    root: &std::path::Path,
    tool: &str,
) -> McpToolCatalogEntry {
    let config = pace_config(url);
    let connection = ServerConnection::new(
        "pace",
        config.clone(),
        None,
        Arc::new(Mutex::new(McpLogger::new("pace", root, None).unwrap())),
    );
    connection.connect().await.unwrap();
    let lifecycle =
        maho_ext_mcp::idle::McpConnectionLifecycle::configure(connection.clone(), config);
    let mut entry = entry_for_connection(connection.clone(), tool, REQUEST_TIMEOUT);
    entry.runtime = Some(Arc::new(maho_ext_mcp::catalog::McpCatalogRuntime {
        connection,
        lifecycle,
        health: Default::default(),
    }));
    entry
}

// request-timeout-progress.test.ts "lets a call that reports progress every 20 s finish after 70 s with default
// settings": each report restarts the request timeout.
#[tokio::test]
async fn a_call_that_reports_progress_outlives_its_request_timeout() {
    let (url, methods, server) = serve(false).await;
    let root = tempfile::tempdir().unwrap();
    let entry = entry(url, root.path(), "steady", STEADY_REQUEST_TIMEOUT).await;
    let started = Instant::now();
    let result = call_mcp_tool(
        &entry,
        json!({}),
        "call",
        &maho_ext_api::AbortSignal::default(),
        None,
    )
    .await
    .expect("the reporting call finishes");
    assert!(started.elapsed() > STEADY_REQUEST_TIMEOUT * 2);
    assert_eq!(result["content"][0]["text"], "done");
    assert!(
        !methods
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "notifications/cancelled")
    );
    server.abort();
}

// request-timeout-progress.test.ts "cancels a call that stays silent at the 60 s default" and "rejects a timed-out
// call without sending it a second time".
#[tokio::test]
async fn a_silent_call_is_cancelled_at_its_request_timeout_and_never_resent() {
    let (url, methods, server) = serve(false).await;
    let root = tempfile::tempdir().unwrap();
    let entry = entry(url, root.path(), "silent", REQUEST_TIMEOUT).await;
    let started = Instant::now();
    let error = call_mcp_tool(
        &entry,
        json!({}),
        "call",
        &maho_ext_api::AbortSignal::default(),
        None,
    )
    .await
    .expect_err("the silent call times out");
    let elapsed = started.elapsed();
    assert!(elapsed >= REQUEST_TIMEOUT, "{elapsed:?}");
    assert!(elapsed < REQUEST_TIMEOUT * 10, "{elapsed:?}");
    assert!(error.to_string().contains("timed out"), "{error}");
    let methods = methods.lock().unwrap().clone();
    assert_eq!(
        methods
            .iter()
            .filter(|method| *method == "tools/call")
            .count(),
        1
    );
    assert!(
        methods
            .iter()
            .any(|method| method == "notifications/cancelled")
    );
    server.abort();
}

// request-timeout-progress.test.ts "cancels a call that reports progress forever at the 600 s total cap".
#[tokio::test]
async fn a_call_that_reports_progress_forever_ends_at_ten_request_timeouts() {
    let (url, _methods, server) = serve(false).await;
    let root = tempfile::tempdir().unwrap();
    let entry = entry(url, root.path(), "forever", REQUEST_TIMEOUT).await;
    let started = Instant::now();
    let error = call_mcp_tool(
        &entry,
        json!({}),
        "call",
        &maho_ext_api::AbortSignal::default(),
        None,
    )
    .await
    .expect_err("the total cap ends the call");
    assert!(started.elapsed() >= REQUEST_TIMEOUT * 10);
    assert!(error.to_string().contains("timed out"), "{error}");
    server.abort();
}

// The modern engine applies the same two rules per attempt: a progress report restarts the request timeout, and the
// operation deadline (ten request timeouts) still ends a call that never answers.
#[tokio::test]
async fn a_modern_call_that_reports_progress_outlives_its_request_timeout() {
    let (url, _methods, server) = serve(true).await;
    let root = tempfile::tempdir().unwrap();
    let entry = entry(url, root.path(), "steady", STEADY_REQUEST_TIMEOUT).await;
    let started = Instant::now();
    let result = call_mcp_tool(
        &entry,
        json!({}),
        "call",
        &maho_ext_api::AbortSignal::default(),
        None,
    )
    .await
    .expect("the reporting modern call finishes");
    assert!(started.elapsed() > STEADY_REQUEST_TIMEOUT * 2);
    assert_eq!(result["content"][0]["text"], "done");
    server.abort();
}

#[tokio::test]
async fn a_modern_call_that_reports_progress_forever_ends_at_its_operation_deadline() {
    let (url, _methods, server) = serve(true).await;
    let root = tempfile::tempdir().unwrap();
    let entry = entry(url, root.path(), "forever", REQUEST_TIMEOUT).await;
    let started = Instant::now();
    let error = call_mcp_tool(
        &entry,
        json!({}),
        "call",
        &maho_ext_api::AbortSignal::default(),
        None,
    )
    .await
    .expect_err("the total cap ends the call");
    let elapsed = started.elapsed();
    assert!(elapsed >= REQUEST_TIMEOUT * 10, "{elapsed:?}");
    assert!(elapsed < REQUEST_TIMEOUT * 30, "{elapsed:?}");
    assert!(error.to_string().contains("operation deadline"), "{error}");
    server.abort();
}

fn count_calls(methods: &Arc<Mutex<Vec<String>>>) -> usize {
    methods
        .lock()
        .unwrap()
        .iter()
        .filter(|method| *method == "tools/call")
        .count()
}

// http-retry.test.ts: a `tools/call` answered with 502 may have run, so the call path does not replay it after a
// connection renewal either (the outer retry covers a failed connection, not a gateway status).
#[tokio::test]
async fn the_call_path_does_not_replay_a_tools_call_answered_with_502() {
    let (url, methods, server) = serve(false).await;
    let root = tempfile::tempdir().unwrap();
    let entry = entry_with_runtime(url, root.path(), "bad_gateway").await;
    call_mcp_tool(
        &entry,
        json!({}),
        "call",
        &maho_ext_api::AbortSignal::default(),
        None,
    )
    .await
    .expect_err("a 502 fails the call");
    assert_eq!(count_calls(&methods), 1);
    server.abort();
}

// A 503 refused the request before it ran, so the HTTP layer resends it (two resends, `Retry-After: 0`); the call
// path adds no replay of its own, so the sends do not multiply.
#[tokio::test]
async fn the_call_path_adds_no_replay_to_the_http_layers_resends_of_a_503() {
    let (url, methods, server) = serve(false).await;
    let root = tempfile::tempdir().unwrap();
    let entry = entry_with_runtime(url, root.path(), "unavailable").await;
    call_mcp_tool(
        &entry,
        json!({}),
        "call",
        &maho_ext_api::AbortSignal::default(),
        None,
    )
    .await
    .expect_err("a persistent 503 fails the call");
    assert_eq!(count_calls(&methods), 3);
    server.abort();
}

// config.test.ts: the default request timeout is 60 seconds.
#[test]
fn the_default_request_timeout_is_60_seconds() {
    let config = maho_ext_mcp::config::normalize_server(McpServerConfig::default());
    assert_eq!(config.request_timeout_ms, Some(60_000.0));
}
