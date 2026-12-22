//! The refusal of a retired thread (#15211).
//!
//! Upstream counterpart: `thread/retired-failure.ts`. A leaf module: the senders that only refuse (the
//! relay transport in the SDK root) take it without the mark store's file code.

use serde_json::{Map, Value};

use super::control::operations::error_json;
use super::errors::ThreadToolFailure;
use super::operation_errors::thread_operation_failure;
use super::remote::ports::iso_from_ms;
use super::wake::session_target::parse_iso_timestamp_ms;

/// A retirement of a thread (#15211): when it was retired, and the role it held and who holds it now,
/// when a takeover says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retirement {
    pub retired_at: i64,
    pub role: Option<String>,
    pub successor: Option<String>,
}

/// The refusal of a delivery, read or wake of a retired thread.
pub fn retired_tool_failure(
    thread: &str,
    retirement: &Retirement,
    device: Option<&str>,
) -> ThreadToolFailure {
    let handed_to = match &retirement.successor {
        None => String::new(),
        Some(successor) => format!(
            " Its {} is held by {successor} now.",
            match &retirement.role {
                None => "role".to_owned(),
                Some(role) => format!("role {role}"),
            }
        ),
    };
    let next_action = match &retirement.successor {
        None => "Send to the session that holds its role now; reopen it with tool.thread_create({ thread }) only if it must run again.".to_owned(),
        Some(successor) => format!("Send to {successor} instead."),
    };
    let mut details = Map::new();
    details.insert("thread".to_owned(), Value::String(thread.to_owned()));
    details.insert(
        "retired_at".to_owned(),
        Value::String(iso_from_ms(retirement.retired_at)),
    );
    if let Some(role) = &retirement.role {
        details.insert("role".to_owned(), Value::String(role.clone()));
    }
    if let Some(successor) = &retirement.successor {
        details.insert("successor".to_owned(), Value::String(successor.clone()));
    }
    if let Some(device) = device {
        details.insert("device".to_owned(), Value::String(device.to_owned()));
    }
    thread_operation_failure(
        "target_retired",
        format!(
            "Thread {thread} was retired at {} and takes no message.{handed_to}",
            iso_from_ms(retirement.retired_at)
        ),
        next_action,
        Some(Value::Object(details)),
    )
}

/// The error branch of a thread tool's result union for a retired thread.
pub fn retired_failure(thread: &str, retirement: &Retirement, device: Option<&str>) -> Value {
    error_json(retired_tool_failure(thread, retirement, device))
}

/// A retirement as senpi records it (`{ retiredAt, reason }`, senpi#7581): its
/// `find_session.found.retirement` and the marker its store keeps. Anything else is no retirement.
pub fn engine_retirement_of(value: &Value) -> Option<Retirement> {
    let retired_at = value.get("retiredAt").and_then(Value::as_str)?;
    let at = parse_iso_timestamp_ms(retired_at)?;
    Some(Retirement {
        retired_at: at,
        role: None,
        successor: None,
    })
}
