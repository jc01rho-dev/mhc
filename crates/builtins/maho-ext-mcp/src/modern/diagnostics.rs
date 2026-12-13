//! Port of senpi mcp/modern/diagnostics.ts.
use super::errors::{McpMrtrError, McpMrtrErrorCode};
use serde_json::{Map, Value, json};

pub const SERVER_ERROR_TEXT_LIMIT: usize = 500;
/// The server's log-message text bound (senpi#7883).
pub const SERVER_LOG_TEXT_LIMIT: usize = 2000;
/// The server's log-message logger-name bound (senpi#7883).
pub const SERVER_LOGGER_TEXT_LIMIT: usize = 100;
/// The MCP logging levels a server log message may name (senpi#7883).
pub const LOG_LEVELS: [&str; 8] = [
    "debug",
    "info",
    "notice",
    "warning",
    "error",
    "critical",
    "alert",
    "emergency",
];
/// The key of the local `error.data` the sanitizer puts on a server JSON-RPC error; the server's own `data` never
/// survives, so only the sanitizer can set it.
const SERVER_ERROR_KEY: &str = "senpiModernServerError";

/// The server's code and bounded text when `error` came from a server JSON-RPC error reply that went through the
/// sanitizer (not a local timeout or close). The text is surfaced only by an operation that sent no private answer.
/// The code is the server's integer, or a string holding one; any other code (a server may send a symbolic one)
/// is none, and the reply is still a server error.
pub fn read_modern_server_error(
    error: &crate::errors::McpError,
) -> Option<(Option<i64>, Option<String>)> {
    let cause = error.cause.as_deref()?;
    let local = cause.get("data")?.get(SERVER_ERROR_KEY)?;
    let code = cause.get("code").and_then(|code| {
        code.as_i64()
            .or_else(|| code.as_str().and_then(|text| text.trim().parse().ok()))
    });
    Some((
        code,
        local.get("text").and_then(Value::as_str).map(str::to_owned),
    ))
}

/// Control characters become spaces; empty text is none; the rest is cut to `limit` characters and redacted.
pub fn bound_server_text(text: &str, limit: usize) -> Option<String> {
    let mut printable = String::with_capacity(text.len());
    let mut in_control = false;
    for character in text.chars() {
        if character.is_control() {
            if !in_control {
                printable.push(' ');
            }
            in_control = true;
        } else {
            printable.push(character);
            in_control = false;
        }
    }
    let printable = printable.trim();
    if printable.is_empty() {
        return None;
    }
    let bounded: String = printable.chars().take(limit).collect();
    Some(
        maho_core::config_reference_redaction::redact_resolved_reference_values(
            &bounded,
            "<redacted>",
        ),
    )
}

/// The suppressed form of a server log message.
fn suppressed_message(method: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": {"level": "info", "data": "MCP server diagnostic suppressed."},
    })
}

/// Serializes structured log data, cutting the text at `limit` characters so a hostile payload is never copied whole
/// before the bound applies. A payload that cannot be serialized is nothing to show.
fn bounded_json_text(value: &Value, limit: usize) -> String {
    match serde_json::to_string(value) {
        Ok(serialized) => serialized.chars().take(limit.saturating_mul(2)).collect(),
        Err(_) => String::new(),
    }
}

/// The params key the MRTR engine sets on a request of an operation that already sent a private answer
/// (`inputResponses`); the transports remove it before the request is serialized (upstream
/// `modernOperationPrivacy`, a symbol that is never serialized).
pub const MODERN_PRIVACY_KEY: &str = "senpiModernOperationPrivate";

/// Removes the privacy mark from an outgoing message and reports whether its operation is private.
pub fn take_modern_privacy(message: &mut Value) -> bool {
    message
        .get_mut("params")
        .and_then(Value::as_object_mut)
        .and_then(|params| params.remove(MODERN_PRIVACY_KEY))
        .is_some_and(|private| private == Value::Bool(true))
}

/// Control/diagnostic payloads are private from admission, not merely after consent starts. A server error keeps its
/// code; its bounded, redacted text is kept only for an operation that never sent a private answer (`private`
/// false), and the server's `error.data` is never kept.
pub fn sanitize_modern_message(
    message: &Value,
    private: bool,
) -> Result<Option<Value>, McpMrtrError> {
    if let Some(error) = message.get("error") {
        let text = error
            .get("message")
            .and_then(Value::as_str)
            .filter(|_| !private)
            .and_then(|text| bound_server_text(text, SERVER_ERROR_TEXT_LIMIT));
        let mut local = Map::new();
        if let Some(text) = &text {
            local.insert("text".into(), text.clone().into());
        }
        return Ok(Some(json!({
            "jsonrpc": "2.0",
            "id": message.get("id").cloned().unwrap_or(Value::Null),
            "error": {
                "code": error.get("code").cloned().unwrap_or(Value::Null),
                "message": text.unwrap_or_else(|| "MCP server request failed.".into()),
                "data": {SERVER_ERROR_KEY: local},
            },
        })));
    }
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return Ok(Some(message.clone()));
    };
    if message.get("id").is_some() {
        return Err(McpMrtrError::new(McpMrtrErrorCode::InvalidResult));
    }
    if method == "notifications/progress" {
        let Some(params) = message.get("params").and_then(Value::as_object) else {
            return Ok(None);
        };
        let finite = |value: &Value| value.as_f64().is_some_and(f64::is_finite);
        if !params.get("progress").is_some_and(finite)
            || params.get("total").is_some_and(|total| !finite(total))
        {
            return Ok(None);
        }
        let mut safe = Map::new();
        // An absent token stays absent, as JSON.stringify drops upstream's undefined `progressToken`.
        if let Some(token) = params.get("progressToken") {
            safe.insert("progressToken".into(), token.clone());
        }
        safe.insert("progress".into(), params["progress"].clone());
        if let Some(total) = params.get("total") {
            safe.insert("total".into(), total.clone());
        }
        return Ok(Some(
            json!({"jsonrpc": "2.0", "method": method, "params": safe}),
        ));
    }
    if method == "notifications/message" {
        // senpi#7883: an open operation keeps the server's own bounded, redacted text, its protocol level and its
        // (bounded) logger name; anything else is suppressed, and structured data is serialized, never forwarded.
        let params = message.get("params").and_then(Value::as_object);
        let text = if private {
            None
        } else {
            // An absent `data` is nothing to show (upstream: `boundServerText(logText(undefined))` is undefined),
            // never the literal text "null".
            let data = params.and_then(|params| params.get("data"));
            let serialized = match data {
                Some(Value::String(text)) => text.clone(),
                // Structured data is serialized, never forwarded as an object; a payload already larger than the
                // bound is cut before it is copied, and the text is redacted by `bound_server_text`.
                Some(structured) => bounded_json_text(structured, SERVER_LOG_TEXT_LIMIT),
                None => return Ok(Some(suppressed_message(method))),
            };
            bound_server_text(&serialized, SERVER_LOG_TEXT_LIMIT)
        };
        let Some(text) = text else {
            return Ok(Some(suppressed_message(method)));
        };
        let mut safe_params = Map::new();
        let level = params
            .and_then(|params| params.get("level"))
            .and_then(Value::as_str)
            .filter(|level| LOG_LEVELS.contains(level))
            .unwrap_or("info");
        safe_params.insert("level".into(), json!(level));
        if let Some(logger) = params
            .and_then(|params| params.get("logger"))
            .and_then(Value::as_str)
            .and_then(|logger| bound_server_text(logger, SERVER_LOGGER_TEXT_LIMIT))
        {
            safe_params.insert("logger".into(), json!(logger));
        }
        safe_params.insert("data".into(), json!(text));
        return Ok(Some(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": safe_params,
        })));
    }
    Ok(Some(message.clone()))
}
