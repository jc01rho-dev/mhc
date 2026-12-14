//! Unit ports for senpi mcp/modern/inputs.ts (`parseInputs`) and mcp/modern/diagnostics.ts
//! (`sanitizeModernMessage`). Upstream exercises both through the MRTR adapter (test/mcp/modern-mrtr.test.ts) and
//! the modern transports (modern/transport.test.ts, test/mcp/modern-mrtr-transport.test.ts); each test below ports
//! the case's input and the part of its assertion these two functions own.
use maho_ext_mcp::modern::{
    diagnostics::sanitize_modern_message,
    errors::McpMrtrErrorCode,
    inputs::{McpMrtrInput, parse_inputs},
};
use serde_json::{Map, Value, json};

/// Upstream fixture `formInput` (test/mcp/fixtures/mrtr-2026-server.ts).
fn form_input(message: &str) -> Value {
    json!({
        "method": "elicitation/create",
        "params": {"message": message, "requestedSchema": {"type": "object", "properties": {"value": {"type": "string"}}}},
    })
}
/// Upstream fixture `inputResult(state, inputs)`.
fn input_result(state: &str, inputs: Value) -> Map<String, Value> {
    json!({"resultType": "input_required", "requestState": state, "inputRequests": inputs})
        .as_object()
        .unwrap()
        .clone()
}
/// Upstream fixture `inputResult()` with its defaults.
fn default_input_result() -> Map<String, Value> {
    input_result(
        " opaque \u{2603} state ",
        json!({"question": form_input("synthetic question")}),
    )
}
fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}
fn parse_error(result: &Map<String, Value>) -> McpMrtrErrorCode {
    parse_inputs(result)
        .expect_err("input must be rejected")
        .code
}

/// modern-mrtr.test.ts "tools/call waits for input_required then returns only complete content": the default
/// `inputResult()` parses into one form input keyed `question`.
#[test]
fn input_required_parses_the_form_input_request() {
    let inputs = parse_inputs(&default_input_result()).unwrap().unwrap();
    assert_eq!(inputs.len(), 1);
    let (
        key,
        McpMrtrInput {
            message,
            requested_schema,
            ..
        },
    ) = &inputs[0];
    assert_eq!(key, "question");
    assert_eq!(message, "synthetic question");
    assert_eq!(
        requested_schema,
        &json!({"type": "object", "properties": {"value": {"type": "string"}}})
    );
}

/// modern-mrtr.test.ts "server input keys cannot mutate object prototypes".
#[test]
fn server_input_keys_cannot_mutate_object_prototypes() {
    let form = json!({
        "method": "elicitation/create",
        "params": {"message": "question", "requestedSchema": {"type": "object", "properties": {}}},
    });
    let mut requests = Map::new();
    for key in ["__proto__", "constructor", "toString"] {
        requests.insert(key.into(), form.clone());
    }
    let inputs = parse_inputs(&input_result("state", Value::Object(requests)))
        .unwrap()
        .unwrap();
    assert_eq!(
        inputs
            .iter()
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>(),
        ["__proto__", "constructor", "toString"]
    );
}

/// modern-mrtr.test.ts "each round replaces state and responses instead of merging": an empty `inputRequests`
/// batch yields an empty (present) input set, and a result with only `requestState` (even "") yields none.
#[test]
fn each_round_replaces_state_and_responses_instead_of_merging() {
    let empty = object(json!({"resultType": "input_required", "inputRequests": {}}));
    assert_eq!(parse_inputs(&empty).unwrap(), Some(vec![]));
    let state_only = object(json!({"resultType": "input_required", "requestState": ""}));
    assert_eq!(parse_inputs(&state_only).unwrap(), None);
}

/// modern-mrtr.test.ts "malformed input is rejected before UI (%j)" with `{ resultType: "input_required" }`.
#[test]
fn malformed_input_is_rejected_before_ui_without_state_or_requests() {
    let result = object(json!({"resultType": "input_required"}));
    assert_eq!(parse_error(&result), McpMrtrErrorCode::InvalidInput);
}

/// modern-mrtr.test.ts "malformed input is rejected before UI (%j)" with a numeric `requestState`.
#[test]
fn malformed_input_is_rejected_before_ui_with_a_numeric_request_state() {
    let result = object(json!({"resultType": "input_required", "requestState": 1}));
    assert_eq!(parse_error(&result), McpMrtrErrorCode::InvalidInput);
}

/// modern-mrtr.test.ts "malformed input is rejected before UI (%j)" with an array `inputRequests`.
#[test]
fn malformed_input_is_rejected_before_ui_with_array_input_requests() {
    let result = object(json!({"resultType": "input_required", "inputRequests": []}));
    assert_eq!(parse_error(&result), McpMrtrErrorCode::InvalidInput);
}

/// modern-mrtr.test.ts "undeclared %s stops locally without fabricated results" for `roots/list` and
/// `sampling/createMessage`.
#[test]
fn undeclared_capability_inputs_stop_locally_without_fabricated_results() {
    for method in ["roots/list", "sampling/createMessage"] {
        let result = input_result("state", json!({"input": {"method": method, "params": {}}}));
        assert_eq!(
            parse_error(&result),
            McpMrtrErrorCode::UnsupportedInput,
            "{method}"
        );
    }
}

/// modern-mrtr.test.ts "oversized input is rejected before UI" with a 65537-byte `requestState`.
#[test]
fn oversized_input_is_rejected_before_ui_for_request_state() {
    let result = object(json!({"resultType": "input_required", "requestState": "x".repeat(65537)}));
    assert_eq!(parse_error(&result), McpMrtrErrorCode::InputLimit);
}

/// modern-mrtr.test.ts "oversized input is rejected before UI" with 33 input requests.
#[test]
fn oversized_input_is_rejected_before_ui_for_the_request_count() {
    let mut requests = Map::new();
    for index in 0..33 {
        requests.insert(
            index.to_string(),
            json!({
                "method": "elicitation/create",
                "params": {"message": "test", "requestedSchema": {"type": "object", "properties": {}}},
            }),
        );
    }
    let result = input_result("state", Value::Object(requests));
    assert_eq!(parse_error(&result), McpMrtrErrorCode::InputLimit);
}

/// modern-mrtr.test.ts "oversized input is rejected before UI" with a 16385-byte message.
#[test]
fn oversized_input_is_rejected_before_ui_for_a_string() {
    let result = input_result(
        "state",
        json!({"value": {
            "method": "elicitation/create",
            "params": {"message": "x".repeat(16385), "requestedSchema": {"type": "object", "properties": {}}},
        }}),
    );
    assert_eq!(parse_error(&result), McpMrtrErrorCode::InputLimit);
}

/// elicitation-url.test.ts (senpi#7854): a URL-mode input parses (an older server's elicitationId is ignored);
/// unsafe URLs are rejected before any dialog.
#[test]
fn url_mode_inputs_parse_and_unsafe_urls_are_rejected() {
    use maho_ext_mcp::modern::inputs::McpMrtrInputMode;
    for extra in [json!({}), json!({"elicitationId": "pre-2026 id"})] {
        let mut params = json!({"mode": "url", "message": "Sign in", "url": "https://idp.example.test/authorize?state=1"});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().cloned().unwrap());
        let result = input_result(
            "state",
            json!({"signin": {"method": "elicitation/create", "params": params}}),
        );
        let inputs = parse_inputs(&result).unwrap().unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(
            inputs[0].1.mode,
            McpMrtrInputMode::Url(
                url::Url::parse("https://idp.example.test/authorize?state=1").unwrap()
            )
        );
    }
    for url in [
        "http://example.com/x",
        "https://user:pw@example.com/",
        "ftp://example.com/x",
        &format!("https://e.com/{}", "a".repeat(2050)),
    ] {
        let result = input_result(
            "state",
            json!({"signin": {"method": "elicitation/create", "params": {"mode": "url", "message": "Sign in", "url": url}}}),
        );
        assert_eq!(
            parse_error(&result),
            McpMrtrErrorCode::InvalidInput,
            "{url}"
        );
    }
}

/// Review LOW: every loopback spelling is an allowed elicitation URL; a non-loopback http host is not.
#[test]
fn loopback_elicitation_urls_are_allowed() {
    use maho_ext_mcp::modern::inputs::McpMrtrInputMode;
    for url in [
        "http://localhost/cb",
        "http://127.0.0.1:8123/cb",
        "http://[::1]/cb",
    ] {
        let result = input_result(
            "state",
            json!({"signin": {"method": "elicitation/create", "params": {"mode": "url", "message": "Sign in", "url": url}}}),
        );
        let inputs = parse_inputs(&result).unwrap().unwrap();
        assert_eq!(
            inputs[0].1.mode,
            McpMrtrInputMode::Url(url::Url::parse(url).unwrap()),
            "{url}"
        );
    }
    for url in ["http://192.168.1.10/cb", "http://example.local/cb"] {
        let result = input_result(
            "state",
            json!({"signin": {"method": "elicitation/create", "params": {"mode": "url", "message": "Sign in", "url": url}}}),
        );
        assert_eq!(
            parse_error(&result),
            McpMrtrErrorCode::InvalidInput,
            "{url}"
        );
    }
}

/// modern-mrtr.test.ts "modern diagnostic messages are suppressed before consent reaches the logger": a private
/// operation (it sent an input answer) replaces the server's `notifications/message`, so no canary survives.
#[test]
fn modern_diagnostic_messages_are_suppressed_before_consent_reaches_the_logger() {
    let message = json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {"level": "warning", "data": "PRIVATE_SERVER_LOG_CANARY", "logger": "PRIVATE_LOGGER_CANARY"},
    });
    let safe = sanitize_modern_message(&message, true).unwrap().unwrap();
    assert_eq!(
        safe,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {"level": "info", "data": "MCP server diagnostic suppressed."},
        })
    );
    assert!(!safe.to_string().contains("CANARY"));
}

/// senpi#7883 (`progress-logging.test.ts`): an open operation keeps the server's log message, its protocol level and
/// its logger name; anything else becomes `info`, and a structured payload is serialized as text.
#[test]
fn open_operations_keep_the_server_log_level_and_text() {
    let message = json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {"level": "warning", "data": "tool finished", "logger": "server.tools"},
    });
    assert_eq!(
        sanitize_modern_message(&message, false).unwrap().unwrap(),
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {"level": "warning", "logger": "server.tools", "data": "tool finished"},
        })
    );
    let unknown_level = json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {"level": "verbose", "data": {"attempt": 3}},
    });
    assert_eq!(
        sanitize_modern_message(&unknown_level, false)
            .unwrap()
            .unwrap(),
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {"level": "info", "data": "{\"attempt\":3}"},
        })
    );
    // Bounded: a hostile payload cannot reach the log unbounded.
    let huge = json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {"level": "error", "data": "x".repeat(5000)},
    });
    let safe = sanitize_modern_message(&huge, false).unwrap().unwrap();
    let text = safe["params"]["data"].as_str().unwrap();
    assert!(text.chars().count() <= 2000, "{}", text.chars().count());
    // A message without `data` has nothing to show: it is suppressed, never logged as the text "null".
    let empty = json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {"level": "error", "logger": "server.tools"},
    });
    assert_eq!(
        sanitize_modern_message(&empty, false).unwrap().unwrap()["params"],
        json!({"level": "info", "data": "MCP server diagnostic suppressed."})
    );
    // The logger name is bounded too.
    let named = json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {"level": "info", "data": "ok", "logger": "l".repeat(500)},
    });
    let safe = sanitize_modern_message(&named, false).unwrap().unwrap();
    let logger = safe["params"]["logger"].as_str().unwrap();
    assert!(logger.chars().count() <= 100, "{}", logger.chars().count());
}

/// modern/transport.test.ts "delivers JSON-RPC errors as messages rather than transport errors (%s)" (MCP
/// conformance D-26): the error keeps its id and code and never the server's `data`; only an open operation keeps
/// the server's message, a private one (it sent an input answer) keeps no server text.
#[test]
fn delivers_json_rpc_errors_as_messages_rather_than_transport_errors() {
    let error = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "error": {"code": -32022, "message": "REMOTE_ERROR_CANARY", "data": {"supported": ["PRIVATE_DATA_CANARY"]}},
    });
    for private in [false, true] {
        let safe = sanitize_modern_message(&error, private).unwrap().unwrap();
        assert_eq!(safe["jsonrpc"], "2.0");
        assert_eq!(safe["id"], 1);
        assert_eq!(safe["error"]["code"], -32022);
        assert!(!safe.to_string().contains("PRIVATE_DATA_CANARY"));
        if private {
            assert!(!safe.to_string().contains("CANARY"));
        } else {
            assert_eq!(safe["error"]["message"], "REMOTE_ERROR_CANARY");
        }
    }
}

/// modern/diagnostics.ts `boundServerText`: control characters become one space, the text is cut to the limit,
/// and blank text is none.
#[test]
fn server_text_is_printable_and_bounded() {
    use maho_ext_mcp::modern::diagnostics::bound_server_text;
    assert_eq!(
        bound_server_text("bad\u{0}\u{1}input\n", 500).as_deref(),
        Some("bad input")
    );
    assert_eq!(bound_server_text(" \u{7} ", 500), None);
    assert_eq!(
        bound_server_text(&"x".repeat(600), 500).map(|text| text.len()),
        Some(500)
    );
}

/// modern/transport.test.ts "consumes chunked SSE with multiline data and delivers the final response": a progress
/// notification without a token and the final response are delivered unchanged.
#[test]
fn consumes_chunked_sse_progress_and_final_response_unchanged() {
    let notification =
        json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1}});
    assert_eq!(
        sanitize_modern_message(&notification, false).unwrap(),
        Some(notification.clone())
    );
    let reply = json!({"jsonrpc": "2.0", "id": 1, "result": {"resultType": "complete", "text": "\u{D55C}\u{AE00}"}});
    assert_eq!(
        sanitize_modern_message(&reply, false).unwrap(),
        Some(reply.clone())
    );
}

/// modern/transport.test.ts "reports HTTP and malformed response failures through onerror and send" (the
/// `notifications/progress` without params case): the malformed progress is dropped, never delivered.
#[test]
fn malformed_progress_notifications_are_dropped() {
    let progress = json!({"jsonrpc": "2.0", "method": "notifications/progress"});
    assert_eq!(sanitize_modern_message(&progress, false).unwrap(), None);
}

/// modern-mrtr-transport.test.ts "stdio cancels only the live round once and drops completed or cancelled replies
/// and progress": a delivered progress notification is exactly `{ progressToken, progress }`.
#[test]
fn delivered_progress_keeps_only_token_and_progress() {
    let progress = json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {"progressToken": 2, "progress": 1},
    });
    assert_eq!(
        sanitize_modern_message(&progress, false).unwrap(),
        Some(progress.clone())
    );
}
