//! One request to another device's omo (`thread/remote/far-request.ts`).
//!
//! The relay carries only engine records, so the device's own omo does the work: a short-lived session
//! opens in `cwd` there, its `extension_request` named `name` runs, and the session is closed again. A
//! device whose omo does not handle `name` answers `unsupported` with the caller's missing text; a folder
//! that is not there answers `folder_missing`.

use serde_json::{Map, Value, json};

use super::ports::{
    RemoteCommandOutcome, RemoteLocateOutcome, RemoteThreadSurface, SessionCommandOptions,
};
use super::remote_ops::{not_signed_in_failure, reply_data};
use crate::thread::control::close_ladder::{RecordAnswer, SESSION_GONE, close_ladder};
use crate::thread::control::open_reply::{open_refusal, opened_engine_id};
use crate::thread::control::port::{CloseOptions, CloseOutcome, ControlError};
use crate::thread::errors::ThreadToolFailure;
use crate::thread::remote::outcome::relay_outcome_failure;

fn unsupported(device: &str, message: impl Into<String>, next: &str) -> ThreadToolFailure {
    crate::thread::errors::thread_tool_failure(
        "unsupported",
        message,
        next,
        Some(json!({ "device": device })),
    )
}

/// One far request answered, with the short-lived session's fate when it would not close.
#[derive(Debug, Clone)]
pub struct FarAnswered {
    pub data: Map<String, Value>,
    pub left_open: Option<String>,
}

/// One request to another device's omo: open a short-lived session in `cwd`, run the `extension_request`
/// named `name` there, close the session again.
pub async fn far_extension_request(
    remote: &RemoteThreadSurface,
    device: &str,
    cwd: &str,
    name: &str,
    request: Value,
    missing: (&str, &str),
) -> Result<FarAnswered, Box<ThreadToolFailure>> {
    let opened = remote
        .sessions
        .endpoint_command(
            device.to_owned(),
            json!({ "type": "open_session", "retain_on_disconnect": true, "cwd": cwd }),
        )
        .await;
    let (response, located_hint) = match &opened {
        RemoteCommandOutcome::Ok {
            response, located, ..
        } => (response, located.clone()),
        _ => {
            return Err(Box::new(open_refusal(
                &opened,
                device,
                Some(cwd),
                None,
                None,
            )));
        }
    };
    let data = reply_data(response);
    let state = data
        .get("state")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(engine_id) = opened_engine_id(&data, &state) else {
        return Err(Box::new(unsupported(
            device,
            format!("Device {device} opened no session for the {name} request."),
            "Update omo on that device.",
        )));
    };
    let key = match located_hint {
        Some(key) => key,
        None => match remote.sessions.locate(device.to_owned(), engine_id).await {
            RemoteLocateOutcome::Located { session_id } => session_id,
            RemoteLocateOutcome::Refused { reason } => {
                return Err(not_signed_in_failure(&reason, device).unwrap_or_else(|| {
                    Box::new(unsupported(
                        device,
                        format!("Device {device} could not address its {name} session ({reason})."),
                        "Update omo on that device.",
                    ))
                }));
            }
        },
    };
    let answered = remote
        .sessions
        .session_command(
            device.to_owned(),
            key.clone(),
            json!({ "type": "extension_request", "sessionId": key, "name": name, "data": request }),
            SessionCommandOptions::default(),
        )
        .await;
    let result: Result<Map<String, Value>, Box<ThreadToolFailure>> = match &answered {
        RemoteCommandOutcome::Ok { response, .. } => Ok(reply_data(response)),
        RemoteCommandOutcome::Refused { reason, .. } if reason.contains(name) => {
            Err(Box::new(unsupported(device, missing.0, missing.1)))
        }
        other => Err(relay_outcome_failure(other, device)),
    };
    let closed = close_ladder(
        &key,
        |rpc, _wait_ms| {
            let key = key.clone();
            async move {
                let outcome = remote
                    .sessions
                    .session_command(
                        device.to_owned(),
                        key,
                        rpc,
                        SessionCommandOptions::default(),
                    )
                    .await;
                match outcome {
                    RemoteCommandOutcome::Ok { response, .. } => {
                        Ok(RecordAnswer::Ok(reply_data(&response)))
                    }
                    RemoteCommandOutcome::Refused { reason, .. }
                        if SESSION_GONE.contains(&reason.as_str()) =>
                    {
                        Ok(RecordAnswer::Gone(reason))
                    }
                    other => Err(ControlError::Refused(relay_outcome_failure(&other, device))),
                }
            }
        },
        CloseOptions::default(),
        None,
    )
    .await;
    let data = result?;
    let left_open = match closed {
        Ok(answer) if matches!(answer.outcome, CloseOutcome::Closed | CloseOutcome::NotLive) => {
            None
        }
        Ok(_) => Some(format!("{key} (held_elsewhere)")),
        Err(ControlError::Refused(failure)) => Some(format!("{key} ({})", failure.code.as_str())),
        Err(ControlError::Transport(message)) => Some(format!("{key} ({message})")),
    };
    Ok(FarAnswered { data, left_open })
}
