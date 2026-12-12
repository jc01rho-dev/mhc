//! Port of senpi mcp/http-retry.ts (senpi#7856, D-34): an MCP POST is resent only where the request provably did
//! not run. `tools/call`, task mutations and continuations are not idempotent, so once the request may have
//! reached the server they are never resent; read-only methods are.
use serde_json::Value;

/// Upstream `RETRY_DELAYS_MS`: at most two retries.
pub const MCP_RETRY_DELAYS_MS: [u64; 2] = [250, 1_000];
/// A longer `Retry-After` is not waited for: the answer is returned as it is.
pub const MCP_MAX_RETRY_AFTER_MS: u64 = 10_000;
const READ_ONLY_METHODS: [&str; 11] = [
    "tools/list",
    "resources/list",
    "resources/templates/list",
    "prompts/list",
    "resources/read",
    "prompts/get",
    "server/discover",
    "ping",
    "completion/complete",
    "tasks/get",
    "tasks/list",
];
/// The server refused before running the request.
const NOT_YET_RUN_STATUSES: [u16; 3] = [408, 429, 503];
/// The request may have run.
const MAYBE_RAN_STATUSES: [u16; 3] = [500, 502, 504];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpRequestClass {
    ReadOnly,
    Mutation,
    Continuation,
}

/// The class of one JSON-RPC POST body; `method_header` is the modern `Mcp-Method` header when present.
pub fn classify_mcp_request(method_header: Option<&str>, body: &Value) -> McpRequestClass {
    let Some(object) = body.as_object() else {
        return McpRequestClass::Mutation;
    };
    let Some(method) = method_header.or_else(|| object.get("method").and_then(Value::as_str))
    else {
        return McpRequestClass::Mutation;
    };
    let continuation = object
        .get("params")
        .and_then(Value::as_object)
        .is_some_and(|params| {
            params.contains_key("inputResponses") || params.contains_key("requestState")
        });
    if continuation {
        McpRequestClass::Continuation
    } else if READ_ONLY_METHODS.contains(&method) {
        McpRequestClass::ReadOnly
    } else {
        McpRequestClass::Mutation
    }
}

/// What one attempt ended with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpAttemptOutcome {
    /// An HTTP answer with its `Retry-After` header.
    Status {
        status: u16,
        retry_after: Option<String>,
    },
    /// No answer; `connect` when the connection was never made (the request cannot have run).
    Failure { connect: bool },
}

/// How long to wait before resending after attempt `attempt` (0-based), or `None` to return the outcome as it is.
/// `random` is in [0, 1) and jitters the delay by 0.8..1.2.
pub fn mcp_retry_delay(
    class: McpRequestClass,
    attempt: usize,
    outcome: &McpAttemptOutcome,
    now_ms: i64,
    random: f64,
) -> Option<u64> {
    let delay = *MCP_RETRY_DELAYS_MS.get(attempt)?;
    let jittered = (delay as f64 * (0.8 + 0.4 * random)).round() as u64;
    match outcome {
        McpAttemptOutcome::Failure { connect } => {
            (*connect || class == McpRequestClass::ReadOnly).then_some(jittered)
        }
        McpAttemptOutcome::Status {
            status,
            retry_after,
        } => {
            let retries = if NOT_YET_RUN_STATUSES.contains(status) {
                class != McpRequestClass::Continuation
            } else {
                MAYBE_RAN_STATUSES.contains(status) && class == McpRequestClass::ReadOnly
            };
            if !retries {
                return None;
            }
            match retry_after
                .as_deref()
                .and_then(|value| parse_retry_after(value, now_ms))
            {
                Some(wait) if wait > MCP_MAX_RETRY_AFTER_MS => None,
                Some(wait) => Some(wait),
                None => Some(jittered),
            }
        }
    }
}

/// Upstream `parseRetryAfter`: delay seconds or an HTTP date.
pub fn parse_retry_after(value: &str, now_ms: i64) -> Option<u64> {
    let trimmed = value.trim();
    if !trimmed.is_empty() && trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        // A digit string past u64 is not a delay a retry can honour: it parses to nothing, and one that overflows
        // the millisecond product saturates, so either way it lands above `MCP_MAX_RETRY_AFTER_MS`.
        return Some(
            trimmed
                .parse::<u64>()
                .map_or(u64::MAX, |seconds| seconds.saturating_mul(1_000)),
        );
    }
    let at = chrono::DateTime::parse_from_rfc2822(trimmed).ok()?;
    Some(u64::try_from(at.timestamp_millis().saturating_sub(now_ms).max(0)).unwrap_or(0))
}

/// A uniform value in [0, 1) for the jitter.
pub fn mcp_retry_random() -> f64 {
    let mut bytes = [0u8; 4];
    if getrandom::fill(&mut bytes).is_err() {
        return 0.5;
    }
    f64::from(u32::from_le_bytes(bytes)) / (f64::from(u32::MAX) + 1.0)
}

/// Sends `builder`, resending it after the upstream delays while [`mcp_retry_delay`] allows (`class` `None`: never).
/// A body that cannot be cloned is sent once.
pub async fn send_with_mcp_retry(
    builder: reqwest::RequestBuilder,
    class: Option<McpRequestClass>,
) -> Result<reqwest::Response, reqwest::Error> {
    let Some(class) = class else {
        return builder.send().await;
    };
    let mut attempt = 0;
    loop {
        let Some(next) = builder.try_clone() else {
            return builder.send().await;
        };
        let sent = next.send().await;
        let outcome = match &sent {
            Ok(response) => McpAttemptOutcome::Status {
                status: response.status().as_u16(),
                retry_after: response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned),
            },
            Err(error) => McpAttemptOutcome::Failure {
                connect: error.is_connect(),
            },
        };
        let Some(wait) = mcp_retry_delay(
            class,
            attempt,
            &outcome,
            chrono::Utc::now().timestamp_millis(),
            mcp_retry_random(),
        ) else {
            return sent;
        };
        drop(sent);
        tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
        attempt += 1;
    }
}
