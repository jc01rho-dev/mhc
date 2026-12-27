//! A hand-over and metadata change made from here, spread to every device they touch (#15221 row 25).
//!
//! Upstream counterpart: `thread/control/ledger-ops.ts` (`handOverThreadOp`, `setThreadMetadataOp`).
//! The change is applied here, then sent to every other device in `places` (`omo.thread.ledger`,
//! `ledger-change.ts`). A device it could not reach, or that refused, is named in `not_recorded`, never
//! dropped.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};

use super::locate::{LocatedControl, RemoteControlLocator, ThreadCall, locate_control};
use super::port::control_identity;
use crate::thread::errors::thread_tool_failure;
use crate::thread::ledger_change::{
    LedgerAnswer, LedgerChange, THREAD_LEDGER_RPC, apply_ledger_change,
};
use crate::thread::remote::far_request::far_extension_request;
use crate::thread::store_extension_session_ops::UNKNOWN_CALLER;
use crate::thread::tools::ThreadToolsOptions;

#[derive(Debug, Clone, Default)]
struct Where {
    thread: String,
    device: Option<String>,
    cwd: Option<String>,
}

/// Where a located thread lives: its id, its device, and the folder its row names there (the folder a far
/// request opens its short-lived session in).
fn where_of(call: &ThreadCall, found: &LocatedControl) -> Where {
    let (thread, device) = match found {
        LocatedControl::Control(control) => control_identity(control.as_ref()),
        LocatedControl::NotLive {
            thread_id, device, ..
        } => (thread_id.clone(), device.clone()),
        LocatedControl::Error(_) => return Where::default(),
    };
    let cwd = title_folder_hint(call, &thread).filter(|cwd| !cwd.is_empty());
    Where {
        thread,
        device,
        cwd,
    }
}

/// The calling session, as this device's address book names it: `None` when no session makes the call (the SDK
/// acting for the account), a refusal when a caller is named but does not resolve to a session here, so an
/// unresolved caller is never taken for the account.
fn resolved_caller(call: &ThreadCall) -> Result<Option<String>, Value> {
    if call.caller_id.is_empty() {
        return Ok(None);
    }
    let found = (call.caller_id != UNKNOWN_CALLER)
        .then(|| {
            call.book
                .iter()
                .find(|entry| entry.durable_id == call.caller_id)
                .map(|entry| entry.durable_id.clone())
        })
        .flatten();
    match found {
        Some(caller) => Ok(Some(caller)),
        None => Err(json!({
            "kind": "error",
            "error": thread_tool_failure(
                "caller_context_missing",
                "The calling session's durable id is not in this device's thread address book, so the change was not made.",
                "Retry from a session that passes its execution context, or from the SDK acting for the account.",
                None,
            ),
        })),
    }
}

fn refusal(answer: &LedgerAnswer, thread: &str) -> Value {
    let (code, message, next) = match answer {
        LedgerAnswer::Ok => (
            "invalid_arguments".to_owned(),
            String::new(),
            "Fix the request and retry.",
        ),
        LedgerAnswer::Refused {
            code,
            message,
            bytes,
            limit,
        } => {
            let next = if code == "metadata_too_large" {
                "Store a value of at most 4096 bytes as JSON; keep the rest in a file the thread can read."
            } else if code == "not_creator" {
                "Only the thread's current opener (its created_by) can hand it over."
            } else {
                "Fix the request and retry."
            };
            let _ = (bytes, limit);
            (code.clone(), message.clone(), next)
        }
    };
    let code = if code == "metadata_too_large" || code == "not_creator" {
        code
    } else {
        "invalid_arguments".to_owned()
    };
    let mut details = serde_json::Map::new();
    details.insert("thread".to_owned(), json!(thread));
    if let LedgerAnswer::Refused {
        bytes: Some(bytes),
        limit: Some(limit),
        ..
    } = answer
    {
        details.insert("bytes".to_owned(), json!(bytes));
        details.insert("limit".to_owned(), json!(limit));
    }
    json!({
        "kind": "error",
        "error": thread_tool_failure(&code, message, next, Some(Value::Object(details))),
    })
}

async fn this_device_id(options: &ThreadToolsOptions) -> Option<String> {
    let surface = options
        .remote
        .as_deref()
        .and_then(RemoteControlLocator::remote_surface)?;
    surface.sessions.this_device().await
}

/// The far devices a change spreads to, each with the folder its session opens in: the first absolute cwd
/// named for that device wins, so a place with no folder hint never blocks a later place that has one.
fn far_places(here: Option<&str>, places: &[Where]) -> BTreeMap<String, Option<String>> {
    let mut far: BTreeMap<String, Option<String>> = BTreeMap::new();
    for place in places {
        let Some(device) = &place.device else {
            continue;
        };
        if here == Some(device.as_str()) {
            continue;
        }
        let cwd = place
            .cwd
            .as_deref()
            .filter(|cwd| Path::new(cwd).is_absolute())
            .map(str::to_owned);
        match far.entry(device.clone()) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(cwd);
            }
            std::collections::btree_map::Entry::Occupied(mut slot)
                if slot.get().is_none() && cwd.is_some() =>
            {
                slot.insert(cwd);
            }
            _ => {}
        }
    }
    far
}

async fn spread(
    options: &ThreadToolsOptions,
    change: &LedgerChange,
    places: &[Where],
) -> (Vec<String>, Vec<Value>) {
    let here = this_device_id(options).await;
    let far = far_places(here.as_deref(), places);
    let mut recorded_on = vec![here.unwrap_or_else(|| "here".to_owned())];
    let mut not_recorded: Vec<Value> = Vec::new();
    let Some(surface) = options
        .remote
        .as_deref()
        .and_then(RemoteControlLocator::remote_surface_arc)
    else {
        for device in far.keys() {
            not_recorded.push(json!({
                "device": device,
                "code": "folder_unknown",
                "message": format!("No folder on device {device} is known to open the request in."),
            }));
        }
        return (recorded_on, not_recorded);
    };
    let payload = match change {
        LedgerChange::HandOver {
            created,
            from,
            to,
            to_device,
        } => {
            let mut payload =
                json!({ "op": "hand_over", "created": created, "from": from, "to": to });
            if let Some(device) = to_device {
                payload["to_device"] = json!(device);
            }
            payload
        }
        LedgerChange::SetMetadata {
            thread,
            value,
            updated_by,
        } => {
            let mut payload = json!({ "op": "set_metadata", "thread": thread, "value": value });
            if let Some(by) = updated_by {
                payload["updated_by"] = json!(by);
            }
            payload
        }
    };
    for (device, cwd) in &far {
        let Some(cwd) = cwd else {
            not_recorded.push(json!({
                "device": device,
                "code": "folder_unknown",
                "message": format!("No folder on device {device} is known to open the request in."),
            }));
            continue;
        };
        let answered = far_extension_request(
            surface.as_ref(),
            device,
            cwd,
            THREAD_LEDGER_RPC,
            payload.clone(),
            (
                &format!("omo on device {device} cannot record hand-overs or metadata yet."),
                "Update omo on that device, then retry; the change is already recorded here.",
            ),
        )
        .await;
        match answered {
            Ok(answered) if answered.data.get("kind").and_then(Value::as_str) == Some("ok") => {
                recorded_on.push(device.clone());
                // The record landed, but the short-lived session that carried it may still be open on that
                // device (a close that failed): name it among the follow-ups instead of dropping it.
                if let Some(left_open) = &answered.left_open {
                    not_recorded.push(json!({
                        "device": device,
                        "code": "session_left_open",
                        "message": format!("The ledger change was recorded on {device}, but its session was left open: {left_open}"),
                        "session": left_open,
                    }));
                }
            }
            Ok(answered) => {
                let code = answered
                    .data
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("unexpected_reply")
                    .to_owned();
                let message = answered
                    .data
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                not_recorded.push(json!({ "device": device, "code": code, "message": message }));
            }
            Err(failure) => {
                not_recorded.push(json!({
                    "device": device,
                    "code": failure.code.as_str(),
                    "message": failure.message,
                }));
            }
        }
    }
    (recorded_on, not_recorded)
}

/// Hands `thread` to `to` (#15221 row 25): recorded on the old opener's device, the new opener's and the
/// child's. A caller with a session must be the current opener; the CLI acts for the account.
pub async fn hand_over_thread_op(
    options: &ThreadToolsOptions,
    call: &ThreadCall,
    thread: &str,
    to: &str,
    all_scope: bool,
) -> Value {
    let caller = match resolved_caller(call) {
        Ok(caller) => caller,
        Err(refused) => return refused,
    };
    let child = match locate_control(call, thread, all_scope).await {
        LocatedControl::Error(failure) => return error_value(failure),
        other => other,
    };
    let heir = match locate_control(call, to, true).await {
        LocatedControl::Error(failure) => return error_value(failure),
        other => other,
    };
    let created = where_of(call, &child);
    let next = where_of(call, &heir);
    if created.thread == next.thread {
        return json!({
            "kind": "error",
            "error": thread_tool_failure(
                "invalid_arguments",
                "A thread cannot be handed to itself.",
                "Name another thread as to.",
                Some(json!({ "thread": created.thread })),
            ),
        });
    }
    let opener = match options.store.thread_opener(&created.thread) {
        Ok(Some(opener)) => opener,
        Ok(None) => {
            return json!({
                "kind": "error",
                "error": thread_tool_failure(
                    "not_found",
                    format!("This device has no record of who opened {}.", created.thread),
                    "Run the hand-over on the device of its opener or of the thread itself (tool.thread_list() in an eval cell shows created_by).",
                    Some(json!({ "thread": created.thread })),
                ),
            });
        }
        Err(error) => {
            return json!({
                "kind": "error",
                "error": thread_tool_failure(
                    "device_unavailable",
                    format!(
                        "A hand-over needs this device's record of who opened {}, and it could not be read: {}",
                        created.thread,
                        error.message()
                    ),
                    "Retry the hand-over once the gateway store answers; nothing was changed.",
                    Some(json!({ "thread": created.thread })),
                ),
            });
        }
    };
    if let Some(caller) = &caller
        && *caller != opener.creator_durable_id
    {
        return refusal(
            &LedgerAnswer::Refused {
                code: "not_creator".to_owned(),
                message: format!("{caller} did not open {}.", created.thread),
                bytes: None,
                limit: None,
            },
            &created.thread,
        );
    }
    let to_device = match &next.device {
        Some(device) => Some(device.clone()),
        None => this_device_id(options).await,
    };
    let change = LedgerChange::HandOver {
        created: created.thread.clone(),
        from: opener.creator_durable_id.clone(),
        to: next.thread.clone(),
        to_device: to_device.clone(),
    };
    let local = apply_ledger_change(options.store.as_ref(), &change);
    if local != LedgerAnswer::Ok {
        return refusal(&local, &created.thread);
    }
    let mut previous = Where {
        device: opener.creator_device.clone(),
        ..Where::default()
    };
    if let Some(previous_device) = &previous.device
        && Some(previous_device.as_str()) != created.device.as_deref()
        && Some(previous_device.as_str()) != next.device.as_deref()
        && let LocatedControl::NotLive { .. } | LocatedControl::Control(_) =
            locate_control(call, &opener.creator_durable_id, true).await
    {
        previous.cwd = title_folder_hint(call, &opener.creator_durable_id);
    }
    let (recorded_on, not_recorded) =
        spread(options, &change, &[created.clone(), next.clone(), previous]).await;
    let mut created_by = json!({ "thread": next.thread });
    if let Some(device) = &to_device {
        created_by["device"] = json!(device);
    }
    json!({
        "kind": "ok",
        "thread": created.thread,
        "created_by": created_by,
        "handed_over_from": opener.creator_durable_id,
        "recorded_on": recorded_on,
        "not_recorded": not_recorded,
    })
}

/// Sets `thread`'s one metadata value, at most 4 KB as JSON, here and on the device that holds the thread.
pub async fn set_thread_metadata_op(
    options: &ThreadToolsOptions,
    call: &ThreadCall,
    thread: &str,
    value: &Value,
    all_scope: bool,
) -> Value {
    let caller = match resolved_caller(call) {
        Ok(caller) => caller,
        Err(refused) => return refused,
    };
    let found = match locate_control(call, thread, all_scope).await {
        LocatedControl::Error(failure) => return error_value(failure),
        other => other,
    };
    let target = where_of(call, &found);
    let change = LedgerChange::SetMetadata {
        thread: target.thread.clone(),
        value: value.clone(),
        updated_by: caller,
    };
    let local = apply_ledger_change(options.store.as_ref(), &change);
    if local != LedgerAnswer::Ok {
        return refusal(&local, &target.thread);
    }
    let (recorded_on, not_recorded) = spread(options, &change, std::slice::from_ref(&target)).await;
    json!({
        "kind": "ok",
        "thread": target.thread,
        "recorded_on": recorded_on,
        "not_recorded": not_recorded,
    })
}

fn error_value(failure: crate::thread::errors::ThreadToolFailure) -> Value {
    json!({ "kind": "error", "error": failure })
}

fn title_folder_hint(call: &ThreadCall, thread_id: &str) -> Option<String> {
    call.book
        .iter()
        .find(|entry| entry.durable_id == thread_id || entry.thread_id == thread_id)
        .map(|entry| entry.cwd.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(device: Option<&str>, cwd: Option<&str>) -> Where {
        Where {
            thread: String::new(),
            device: device.map(str::to_owned),
            cwd: cwd.map(str::to_owned),
        }
    }

    /// An absolute folder name on the platform under test: `/work/app` is not absolute on Windows.
    fn folder(name: &str) -> String {
        std::env::temp_dir()
            .join(name)
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn a_place_without_a_folder_hint_does_not_block_a_later_place_with_one() {
        let (app, here, none) = (folder("work/app"), folder("work/here"), folder("work/none"));
        let far = far_places(
            Some("dev-here"),
            &[
                place(Some("dev-b"), None),
                place(Some("dev-b"), Some(&app)),
                place(Some("dev-here"), Some(&here)),
                place(None, Some(&none)),
            ],
        );
        assert_eq!(
            far.get("dev-b").cloned().flatten().as_deref(),
            Some(app.as_str())
        );
        assert!(!far.contains_key("dev-here"));
    }

    #[test]
    fn the_first_folder_hint_still_wins_and_relative_paths_never_qualify() {
        let (app, first, second) = (
            folder("work/app"),
            folder("work/first"),
            folder("work/second"),
        );
        let far = far_places(
            None,
            &[
                place(Some("dev-b"), Some("relative/path")),
                place(Some("dev-b"), Some(&app)),
                place(Some("dev-c"), Some(&first)),
                place(Some("dev-c"), Some(&second)),
                place(Some("dev-d"), None),
            ],
        );
        assert_eq!(
            far.get("dev-b").cloned().flatten().as_deref(),
            Some(app.as_str())
        );
        assert_eq!(
            far.get("dev-c").cloned().flatten().as_deref(),
            Some(first.as_str())
        );
        assert_eq!(far.get("dev-d"), Some(&None));
    }
}
