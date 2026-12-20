use futures::executor::block_on;
use serde_json::{Value, json};

use maho_omo_gateway::thread::errors::ThreadToolFailure;
use maho_omo_gateway::thread::local_entry_page::{LocalEntryPageOutcome, local_entry_page};
use maho_omo_gateway::thread::local_read_failure::local_read_failure;
use maho_omo_gateway::thread::paged_reader::{EntryPageOutcome, EntryRead};

fn reason(failure: &ThreadToolFailure) -> &str {
    failure
        .details
        .as_ref()
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn entry(id: &str, parent_id: Option<&str>) -> Value {
    json!({
        "id": id,
        "parentId": parent_id,
        "type": "message",
        "message": { "role": "user", "content": id, "timestamp": 1 }
    })
}

async fn fetch_entry_page(request: Value) -> Result<Value, String> {
    let before = request
        .get("before")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let entries = if before.is_none() {
        vec![entry("last", Some("first")), entry("other", Some("first"))]
    } else {
        vec![entry("first", None)]
    };
    Ok(json!({
        "entries": entries,
        "leafId": "last",
        "hasMore": before.is_none()
    }))
}

#[test]
fn a_sparse_history_stops_after_eight_pages_even_when_the_leaf_remains_out_of_range() {
    let mut calls = 0u32;
    let outcome = block_on(local_entry_page(
        |request: Value| {
            let expected = if calls == 0 {
                None
            } else {
                Some(calls.to_string())
            };
            assert_eq!(
                request.get("before").and_then(Value::as_str),
                expected.as_deref()
            );
            calls += 1;
            let id = calls.to_string();
            async move {
                Ok::<Value, String>(json!({
                    "entries": [{ "id": id, "type": "custom" }],
                    "leafId": "remote-leaf",
                    "hasMore": true
                }))
            }
        },
        &EntryRead {
            window: Some(1),
            ..EntryRead::default()
        },
    ))
    .expect("local entry page");
    assert_eq!(calls, 8);
    match outcome {
        LocalEntryPageOutcome::Page(EntryPageOutcome::Error(error)) => {
            assert_eq!(error.code.as_str(), "message_too_large");
            assert_eq!(reason(&error), "transcript_too_large");
        }
        other => panic!("expected transcript_too_large, got {other:?}"),
    }
}

#[test]
fn a_single_oversized_entry_cannot_bypass_the_aggregate_byte_limit() {
    let outcome = block_on(local_entry_page(
        |_request: Value| async {
            Ok::<Value, String>(json!({
                "entries": [{
                    "id": "last",
                    "type": "message",
                    "message": { "role": "user", "content": "x".repeat(4 * 1024 * 1024) }
                }],
                "leafId": "last",
                "hasMore": false
            }))
        },
        &EntryRead {
            window: Some(1),
            ..EntryRead::default()
        },
    ))
    .expect("local entry page");
    match outcome {
        LocalEntryPageOutcome::Page(EntryPageOutcome::Error(error)) => {
            assert_eq!(error.code.as_str(), "message_too_large");
        }
        other => panic!("expected transcript_too_large, got {other:?}"),
    }
}

#[test]
fn a_multi_page_read_follows_the_active_branch_and_keeps_its_window_on_continuation() {
    let first = block_on(local_entry_page(
        fetch_entry_page,
        &EntryRead {
            window: Some(2),
            max_bytes: Some(1),
            ..EntryRead::default()
        },
    ))
    .expect("first page");
    let cursor = match first {
        LocalEntryPageOutcome::Page(EntryPageOutcome::Ok {
            messages,
            truncated,
            next_cursor,
        }) => {
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0]["content"], json!("last"));
            assert!(truncated);
            next_cursor.expect("missing continuation")
        }
        other => panic!("expected ok page, got {other:?}"),
    };
    let second = block_on(local_entry_page(
        fetch_entry_page,
        &EntryRead {
            cursor: Some(cursor),
            ..EntryRead::default()
        },
    ))
    .expect("continuation");
    match second {
        LocalEntryPageOutcome::Page(EntryPageOutcome::Ok {
            messages,
            truncated,
            next_cursor,
        }) => {
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0]["content"], json!("first"));
            assert!(!truncated);
            assert_eq!(next_cursor, None);
        }
        other => panic!("expected ok page, got {other:?}"),
    }
}

#[test]
fn local_read_timeouts_and_socket_drops_retain_their_reason() {
    let timeout = local_read_failure(None, "thread RPC request timed out");
    assert_eq!(reason(&timeout), "request_timeout");
    let closed = local_read_failure(
        None,
        "thread RPC connection closed before the response arrived",
    );
    assert_eq!(reason(&closed), "connection_closed");
}

#[test]
fn a_retirement_refusal_on_the_wire_matches_a_retired_seat_and_socket_codes_remain_classified() {
    let retired = local_read_failure(Some("session_retired"), "");
    assert_eq!(retired.code.as_str(), "target_retired");
    let reset = local_read_failure(Some("ECONNRESET"), "");
    assert_eq!(reason(&reset), "ECONNRESET");
}
