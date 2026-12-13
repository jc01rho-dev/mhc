//! Port of senpi test/mcp/http-retry.test.ts (senpi#7856, D-34): a transient HTTP failure is retried only where the
//! request provably did not run, because tools/call is not idempotent. Delays come from the pure decision with
//! random() = 1 (factor 1.2), as upstream's injected clock.
use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
use maho_ext_mcp::{
    config_schema::{Auth, McpServerConfig, Transport},
    connection::ServerConnection,
    http_retry::{McpAttemptOutcome, McpRequestClass, classify_mcp_request, mcp_retry_delay},
    log::McpLogger,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

/// 2026-11-30T12:00:00Z
const NOW_MS: i64 = 1_796_040_000_000;

enum Outcome {
    Status(u16),
    RetryAfter(u16, &'static str),
    Connect,
    Reset,
}
impl Outcome {
    fn attempt(&self) -> McpAttemptOutcome {
        match self {
            Self::Status(status) => McpAttemptOutcome::Status {
                status: *status,
                retry_after: None,
            },
            Self::RetryAfter(status, value) => McpAttemptOutcome::Status {
                status: *status,
                retry_after: Some((*value).into()),
            },
            Self::Connect => McpAttemptOutcome::Failure { connect: true },
            Self::Reset => McpAttemptOutcome::Failure { connect: false },
        }
    }
    fn succeeded(&self) -> bool {
        matches!(self, Self::Status(200))
    }
}

/// Upstream `outcome(outcomes, init)`: (attempts, sleeps, whether the last attempt succeeded).
fn run(outcomes: &[Outcome], class: McpRequestClass) -> (usize, Vec<u64>, bool) {
    let mut sleeps = Vec::new();
    let mut attempt = 0;
    loop {
        let outcome = &outcomes[attempt.min(outcomes.len() - 1)];
        if outcome.succeeded() {
            return (attempt + 1, sleeps, true);
        }
        match mcp_retry_delay(class, attempt, &outcome.attempt(), NOW_MS, 1.0) {
            Some(wait) => sleeps.push(wait),
            None => return (attempt + 1, sleeps, false),
        }
        attempt += 1;
    }
}

fn rpc_post(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
}
fn tool_call() -> McpRequestClass {
    classify_mcp_request(None, &rpc_post("tools/call", json!({"name": "write"})))
}
fn continuation() -> McpRequestClass {
    classify_mcp_request(
        None,
        &rpc_post(
            "tools/call",
            json!({"name": "write", "inputResponses": {"a": {"action": "accept"}}}),
        ),
    )
}
fn listing() -> McpRequestClass {
    classify_mcp_request(None, &rpc_post("tools/list", json!({})))
}

// http-retry.test.ts "%s on %#: %i attempt(s) until success".
#[test]
fn retries_only_where_the_request_cannot_have_run() {
    let cases: [(Outcome, McpRequestClass, usize); 16] = [
        (Outcome::Connect, tool_call(), 2),
        (Outcome::Connect, listing(), 2),
        (Outcome::Connect, tool_call(), 2),
        (Outcome::Status(408), tool_call(), 2),
        (Outcome::Status(429), tool_call(), 2),
        (Outcome::Status(503), tool_call(), 2),
        (Outcome::Status(503), listing(), 2),
        (Outcome::Status(503), continuation(), 1),
        (Outcome::Status(429), continuation(), 1),
        (Outcome::Status(500), tool_call(), 1),
        (Outcome::Status(502), tool_call(), 1),
        (Outcome::Status(504), tool_call(), 1),
        (Outcome::Status(502), listing(), 2),
        (Outcome::Reset, tool_call(), 1),
        (Outcome::Reset, listing(), 2),
        (Outcome::Status(400), listing(), 1),
    ];
    for (index, (failure, class, attempts)) in cases.into_iter().enumerate() {
        let (seen, _, _) = run(&[failure, Outcome::Status(200)], class);
        assert_eq!(seen, attempts, "case {index}");
    }
}

// http-retry.test.ts "reads the method from the modern Mcp-Method header".
#[test]
fn reads_the_method_from_the_modern_mcp_method_header() {
    let class = classify_mcp_request(Some("tools/list"), &json!({"jsonrpc": "2.0", "id": 1}));
    assert_eq!(class, McpRequestClass::ReadOnly);
    assert_eq!(
        run(&[Outcome::Status(502), Outcome::Status(200)], class),
        (2, vec![300], true)
    );
}

// http-retry.test.ts "stops after two retries, waiting 300 ms then 1200 ms".
#[test]
fn stops_after_two_retries_waiting_300_ms_then_1200_ms() {
    assert_eq!(
        run(
            &[
                Outcome::Status(503),
                Outcome::Status(503),
                Outcome::Status(503),
                Outcome::Status(200)
            ],
            listing()
        ),
        (3, vec![300, 1_200], false)
    );
}

// http-retry.test.ts "waits as long as a short Retry-After asks".
#[test]
fn waits_as_long_as_a_short_retry_after_asks() {
    assert_eq!(
        run(
            &[Outcome::RetryAfter(429, "2"), Outcome::Status(200)],
            tool_call()
        ),
        (2, vec![2_000], true)
    );
}

// http-retry.test.ts "honours a Retry-After HTTP date".
#[test]
fn honours_a_retry_after_http_date() {
    let (_, sleeps, _) = run(
        &[
            Outcome::RetryAfter(503, "Mon, 30 Nov 2026 12:00:05 GMT"),
            Outcome::Status(200),
        ],
        listing(),
    );
    assert_eq!(sleeps, vec![5_000]);
}

// http-retry.test.ts "returns the answer without retrying when Retry-After is longer than 10 s".
#[test]
fn returns_the_answer_without_retrying_when_retry_after_is_longer_than_10_s() {
    assert_eq!(
        run(
            &[Outcome::RetryAfter(429, "60"), Outcome::Status(200)],
            listing()
        ),
        (1, vec![], false)
    );
}

/// A legacy HTTP peer that answers the first `fail_method` POST with `fail_status`, then normally.
async fn legacy_peer(
    fail_method: &'static str,
    fail_status: u16,
) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = methods.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |Json(request): Json<Value>| {
            let seen = seen.clone();
            async move {
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let first = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(method.clone());
                    seen.iter().filter(|entry| **entry == method).count() == 1
                };
                if method == fail_method && first {
                    return StatusCode::from_u16(fail_status)
                        .unwrap()
                        .into_response();
                }
                if request.get("id").is_none() {
                    return StatusCode::ACCEPTED.into_response();
                }
                let id = request["id"].clone();
                let result = match method.as_str() {
                    "server/discover" => {
                        return Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}))
                            .into_response();
                    }
                    "initialize" => {
                        json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"retry","version":"1"}})
                    }
                    "tools/list" => json!({"tools": [{"name": "tool_1", "inputSchema": {"type": "object"}}]}),
                    "tools/call" => json!({"content": [{"type": "text", "text": "ran"}]}),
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

async fn connect(url: String, root: &std::path::Path) -> Arc<ServerConnection> {
    let connection = ServerConnection::new(
        "retry",
        McpServerConfig {
            enabled: Some(true),
            transport: Some(Transport::Http),
            url: Some(url),
            auth: Some(Auth::Disabled(false)),
            connect_timeout_ms: Some(5000.0),
            ..Default::default()
        },
        None,
        Arc::new(Mutex::new(McpLogger::new("retry", root, None).unwrap())),
    );
    connection.connect().await.unwrap();
    connection
}

fn count(methods: &Mutex<Vec<String>>, method: &str) -> usize {
    methods
        .lock()
        .unwrap()
        .iter()
        .filter(|entry| *entry == method)
        .count()
}

// http-retry.test.ts "transient HTTP failures through the legacy transport": "lists tools after one 503".
#[tokio::test]
async fn legacy_transport_lists_tools_after_one_503() {
    let (url, methods, server) = legacy_peer("tools/list", 503).await;
    let root = tempfile::tempdir().unwrap();
    let connection = connect(url, root.path()).await;
    let listed = connection
        .client()
        .unwrap()
        .request("tools/list", json!({}), Duration::from_secs(10))
        .await
        .expect("the retry lists the tools");
    assert_eq!(listed["tools"].as_array().map(Vec::len), Some(1));
    assert_eq!(count(&methods, "tools/list"), 2);
    connection.dispose().await.unwrap();
    server.abort();
}

// "a 429 answers a tools/call before it ran": the call is resent once and runs once.
#[tokio::test]
async fn legacy_transport_resends_a_tools_call_answered_with_429() {
    let (url, methods, server) = legacy_peer("tools/call", 429).await;
    let root = tempfile::tempdir().unwrap();
    let connection = connect(url, root.path()).await;
    connection
        .client()
        .unwrap()
        .request(
            "tools/call",
            json!({"name": "tool_1"}),
            Duration::from_secs(10),
        )
        .await
        .expect("the retried call runs");
    assert_eq!(count(&methods, "tools/call"), 2);
    connection.dispose().await.unwrap();
    server.abort();
}

// http-retry.test.ts "never resends a tools/call answered with 502".
#[tokio::test]
async fn legacy_transport_never_resends_a_tools_call_answered_with_502() {
    let (url, methods, server) = legacy_peer("tools/call", 502).await;
    let root = tempfile::tempdir().unwrap();
    let connection = connect(url, root.path()).await;
    connection
        .client()
        .unwrap()
        .request(
            "tools/call",
            json!({"name": "tool_1"}),
            Duration::from_secs(10),
        )
        .await
        .expect_err("a 502 fails the call");
    assert_eq!(count(&methods, "tools/call"), 1);
    connection.dispose().await.unwrap();
    server.abort();
}

// http-retry.test.ts: a Retry-After past the cap is not waited for. A digit string whose millisecond product does not
// fit saturates above the cap instead of overflowing.
#[test]
fn an_enormous_retry_after_exceeds_the_cap_without_overflowing() {
    use maho_ext_mcp::http_retry::{MCP_MAX_RETRY_AFTER_MS, parse_retry_after};
    for value in ["18446744073709551615", "99999999999999999999999999"] {
        let wait = parse_retry_after(value, NOW_MS).expect("a delay");
        assert!(wait > MCP_MAX_RETRY_AFTER_MS, "{value}");
        let outcome = McpAttemptOutcome::Status {
            status: 503,
            retry_after: Some(value.into()),
        };
        assert_eq!(
            mcp_retry_delay(McpRequestClass::ReadOnly, 0, &outcome, NOW_MS, 1.0),
            None,
            "{value}"
        );
    }
    assert_eq!(parse_retry_after("2", NOW_MS), Some(2_000));
}
