//! `thread_restart` (#15901): moves a live thread onto the newest engine installed on the device that holds it.
//!
//! Upstream counterpart: `thread/control/restart.ts`. A thread in use (a turn, a compaction, messages queued in its
//! engine, background work) is refused `turn_active` unless `interrupt` aborts that work first, which is
//! `thread_interrupt`'s (`interrupt.rs`), read again by the one in-use rule (`in_use.rs`) after the abort. The restart
//! unloads the session without recording a close on request and without retiring it (`close_for_restart`), so the
//! messages this device's gateway holds for it stay queued and the reopened session drains them once, as any start-up
//! does (#16079). The reopen is `thread_create`'s (`create.rs`); the answer reads the engine back, and a reopen that
//! came back on the old engine (its host could not be handed over) is `not_applied`.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::thread::contracts_results::{
    ThreadInterruptBackground, ThreadRestartOk, ThreadRestartReason,
};
use crate::thread::control_tools::thread_call;
use crate::thread::create_tool::create_body;
use crate::thread::engine_outdated::{engine_current, engine_outdated};
use crate::thread::errors::{ThreadToolFailure, is_thread_error_code, thread_tool_failure};
use crate::thread::tools::ThreadToolsOptions;
use crate::thread::types::GatewayEndpointKind;

use super::in_use::ThreadInUse;
use super::locate::{LocatedControl, ThreadCall, locate_control};
use super::operations::{error_json, not_live, ok_json};
use super::port::{CloseOutcome, ControlError, ControlResult, SessionControl};

/// A `thread_restart` call's arguments (`ThreadRestartInput`, `contracts/param-types.ts`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadRestartInput {
    pub thread: String,
    pub interrupt: bool,
    pub all_scope: bool,
    pub idempotency_key: Option<String>,
}

/// How a thread in use reads in the refusal: `Thread {thread} {text}, so it was not restarted.`
fn in_use_text(in_use: ThreadInUse) -> &'static str {
    match in_use {
        ThreadInUse::Turn => "is running a turn",
        ThreadInUse::Compacting => "is compacting its context",
        ThreadInUse::QueuedMessages => "has messages queued in its engine",
        ThreadInUse::BackgroundWork => "has background jobs or children still running",
    }
}

/// The `thread` and `device` a control's refusal details name (`controlIdentity`).
fn identity_of(control: &dyn SessionControl) -> Map<String, Value> {
    let mut details = Map::new();
    details.insert("thread".into(), json!(control.thread_id()));
    if let Some(device) = control.device() {
        details.insert("device".into(), json!(device));
    }
    details
}

/// #15901 `thread_restart`: moves a live thread onto the newest engine installed on the device that holds it, keeping
/// its id and transcript. A terminal owns its process (omo#14313), so a terminal-held thread is refused naming it; a
/// thread in use (a turn, a compaction, messages queued in its engine, background work) is refused `turn_active`
/// (`reason: "busy"`, `in_use`) unless `interrupt` aborts that work first (`stop_if_in_use`); a thread on this device
/// already on the installed engine answers `restarted: false`. Every refusal is data; `Err` is the leg's own transport
/// failure (`control_tools::finish` maps it).
pub async fn restart_thread(
    options: &Arc<ThreadToolsOptions>,
    current: &ThreadCall,
    value: &ThreadRestartInput,
    operation_id: &str,
) -> ControlResult<Value> {
    match restart_inner(options, current, value, operation_id).await {
        Err(ControlError::Refused(failure)) => Ok(error_json(*failure)),
        other => other,
    }
}

async fn restart_inner(
    options: &Arc<ThreadToolsOptions>,
    current: &ThreadCall,
    value: &ThreadRestartInput,
    operation_id: &str,
) -> ControlResult<Value> {
    let control = match locate_control(current, &value.thread, value.all_scope).await {
        LocatedControl::Error(failure) => return Ok(error_json(failure)),
        LocatedControl::NotLive { .. } => return Ok(error_json(not_live())),
        LocatedControl::Control(control) => control,
    };
    let thread = control.thread_id().to_owned();
    let device = control.device().map(str::to_owned);
    let session = if device.is_none() {
        current.view.target_session(&thread).cloned()
    } else {
        None
    };
    if let Some(session) = &session
        && session.endpoint_kind == GatewayEndpointKind::Tui
    {
        return Ok(error_json(thread_tool_failure(
            "unsupported",
            format!(
                "Thread {thread} runs in an interactive terminal, which owns its process; a restart cannot move it."
            ),
            format!(
                "Quit omo in the terminal running \"{}\" and start it again there; the thread resumes on the installed engine.",
                control.title()
            ),
            Some(
                json!({ "thread": thread, "reason": "terminal_held", "terminal": control.title() }),
            ),
        )));
    }
    let before = session
        .as_ref()
        .and_then(|session| session.engine_version.clone())
        .or_else(|| control.engine_version());
    // Only this device knows what it has installed; another device's thread is restarted without that comparison.
    let installed = if device.is_none() {
        options.installed_engine()
    } else {
        None
    };
    if let (Some(before), Some(installed)) = (before.as_deref(), installed.as_deref())
        && engine_current(Some(before), Some(installed))
    {
        return Ok(ok_json(&ThreadRestartOk {
            thread,
            device,
            restarted: false,
            reason: Some(ThreadRestartReason::AlreadyCurrent),
            engine_version: Some(before.to_owned()),
            previous_engine_version: None,
            installed_version: Some(installed.to_owned()),
        }));
    }
    if let Some(busy) = stop_if_in_use(control.as_ref(), value.interrupt).await? {
        return Ok(busy);
    }
    let closed = control.close_for_restart().await?;
    if closed.outcome == CloseOutcome::HeldElsewhere {
        return Ok(error_json(thread_tool_failure(
            "foreign_live_owner",
            format!(
                "Another client still holds thread {thread}, so its process kept running and nothing was restarted."
            ),
            "Detach that client (or close the thread there), then restart it again.",
            Some(Value::Object(identity_of(control.as_ref()))),
        )));
    }
    let reopen_target = match device.as_deref() {
        Some(device) => format!("{device}/{thread}"),
        None => thread.clone(),
    };
    let reopen_id = format!("{operation_id}:restart-reopen");
    let reopened = create_body(
        options.clone(),
        reopen_id.clone(),
        json!({ "thread": reopen_target, "idempotency_key": reopen_id }),
        None,
    )
    .await;
    if let Some(failure) = reopened_failure(&thread, device.as_deref(), &reopened) {
        return Ok(error_json(failure));
    }
    let after = match engine_now(options, &thread, device.as_deref()).await {
        Ok(after) => after,
        Err(answer) => return Ok(answer),
    };
    let ok = ThreadRestartOk {
        thread: thread.clone(),
        device,
        restarted: true,
        reason: None,
        engine_version: after.clone(),
        previous_engine_version: before,
        installed_version: installed.clone(),
    };
    if let (Some(after), Some(installed)) = (after.as_deref(), installed.as_deref())
        && engine_outdated(&thread, Some(after), Some(installed)).is_some()
    {
        let mut details = serde_json::to_value(&ok).unwrap_or(Value::Null);
        if let Some(fields) = details.as_object_mut() {
            fields.insert("reason".into(), json!("host_not_handed_over"));
        }
        return Ok(error_json(thread_tool_failure(
            "not_applied",
            format!(
                "Thread {thread} was reopened, but its host still runs engine {after}, older than the {installed} installed here."
            ),
            "Hand the host over to the installed build with `omo host handoff` once its other threads are idle, then restart the thread again.",
            Some(details),
        )));
    }
    Ok(ok_json(&ok))
}

/// The engine version the holder of `thread` reports now: this device's listing, or the other device's account row.
/// A view that cannot be read is answered as the call's answer, as `thread_call` built it.
async fn engine_now(
    options: &Arc<ThreadToolsOptions>,
    thread: &str,
    device: Option<&str>,
) -> Result<Option<String>, Value> {
    let call = thread_call(options).await?;
    let Some(device) = device else {
        return Ok(call
            .view
            .target_session(thread)
            .and_then(|session| session.engine_version.clone()));
    };
    let target = format!("{device}/{thread}");
    match locate_control(&call, &target, true).await {
        LocatedControl::Control(control) => Ok(control.engine_version()),
        _ => Ok(None),
    }
}

/// The failure a reopen that did not answer `ok` becomes: the reopen's own failure, with the thread named and the
/// unload and the failed reopen stated, since the thread is unloaded either way.
fn reopened_failure(
    thread: &str,
    device: Option<&str>,
    reopened: &Value,
) -> Option<ThreadToolFailure> {
    if reopened.get("kind").and_then(Value::as_str) == Some("ok") {
        return None;
    }
    let failure = reopened
        .get("error")
        .cloned()
        .and_then(|error| serde_json::from_value::<ThreadToolFailure>(error).ok())
        .unwrap_or_else(|| {
            thread_tool_failure(
                "internal_error",
                "the reopen answered an error the restart could not read".to_owned(),
                format!(
                    "Reopen it with tool.thread_create({{ thread: \"{thread}\" }}) in an eval cell; the messages held for it are kept and it reads them when it starts."
                ),
                None,
            )
        });
    let mut details = match failure.details {
        Some(Value::Object(fields)) => fields,
        _ => Map::new(),
    };
    details.insert("thread".into(), json!(thread));
    if let Some(device) = device {
        details.insert("device".into(), json!(device));
    }
    details.insert("unloaded".into(), json!(true));
    details.insert("reopened".into(), json!(false));
    let code = failure.code.as_str();
    let code = if is_thread_error_code(code) {
        code
    } else {
        "internal_error"
    };
    Some(thread_tool_failure(
        code,
        format!(
            "Thread {thread} was unloaded for the restart, but reopening it failed: {}",
            failure.message
        ),
        format!(
            "Reopen it with tool.thread_create({{ thread: \"{thread}\" }}) in an eval cell; the messages held for it are kept and it reads them when it starts."
        ),
        Some(Value::Object(details)),
    ))
}

/// A thread in use refuses the restart, since unloading it would lose that work, unless the caller asked to abort it
/// first. The abort is `thread_interrupt`'s (turn and background jobs); the engine is then read again, and work that
/// survived it refuses the restart too, so nothing in flight is ever unloaded. `None` when the thread may restart.
async fn stop_if_in_use(
    control: &dyn SessionControl,
    interrupt: bool,
) -> ControlResult<Option<Value>> {
    let Some(in_use) = control.in_use(false).await? else {
        return Ok(None);
    };
    let thread = control.thread_id().to_owned();
    if !interrupt {
        let mut details = identity_of(control);
        details.insert("reason".into(), json!("busy"));
        details.insert("in_use".into(), json!(in_use));
        details.insert("retry_with".into(), json!({ "interrupt": true }));
        return Ok(Some(error_json(thread_tool_failure(
            "turn_active",
            format!(
                "Thread {thread} {}, so it was not restarted.",
                in_use_text(in_use)
            ),
            format!(
                "Restart it once that work ends, or pass interrupt: true to abort it first (tool.thread_restart({{ thread: \"{thread}\", interrupt: true }}) in an eval cell)."
            ),
            Some(Value::Object(details)),
        ))));
    }
    let stopped = control.interrupt(None).await?;
    let failed = match &stopped.background {
        ThreadInterruptBackground::Stopped { failed, .. } => failed.clone(),
        ThreadInterruptBackground::NotSupported => Vec::new(),
    };
    let left = if failed.is_empty() {
        control.in_use(true).await?
    } else {
        Some(ThreadInUse::BackgroundWork)
    };
    let Some(left) = left else {
        return Ok(None);
    };
    let mut details = identity_of(control);
    details.insert("reason".into(), json!("abort_incomplete"));
    details.insert("in_use".into(), json!(left));
    if !failed.is_empty() {
        details.insert(
            "background_failed".into(),
            serde_json::to_value(&failed).unwrap_or(Value::Null),
        );
    }
    Ok(Some(error_json(thread_tool_failure(
        "turn_active",
        format!(
            "Thread {thread} was interrupted but still {}, so it was not restarted.",
            in_use_text(left)
        ),
        format!(
            "Wait for that work to end (tool.thread_read({{ thread: \"{thread}\" }}) shows it), then restart the thread again."
        ),
        Some(Value::Object(details)),
    ))))
}
