//! Creates and removes a thread's worktree on another device (omo `thread/worktree/remote-worktree.ts`).

use serde_json::{Map, Value, json};

use super::failures::folder_failure;
use super::thread_worktree::{ThreadWorktree, WorktreeOutcome, WorktreeRequest};
use super::worktree_rpc::THREAD_WORKTREE_RPC;
use crate::thread::errors::{ThreadToolFailure, is_thread_error_code, thread_tool_failure};
use crate::thread::remote::far_request::far_extension_request;
use crate::thread::remote::ports::RemoteThreadSurface;

fn unsupported(device: &str, message: impl Into<String>, next: &str) -> ThreadToolFailure {
    thread_tool_failure(
        "unsupported",
        message,
        next,
        Some(json!({ "device": device })),
    )
}

fn far_outcome(data: &Map<String, Value>, device: &str) -> WorktreeOutcome {
    if data.get("kind").and_then(Value::as_str) == Some("ok")
        && let Some(Value::Object(wt)) = data.get("worktree")
    {
        let text = |key: &str| wt.get(key).and_then(Value::as_str).map(str::to_owned);
        if let (Some(path), Some(branch), Some(base), Some(repository)) = (
            text("path"),
            text("branch"),
            text("base"),
            text("repository"),
        ) {
            return Ok(ThreadWorktree {
                path,
                branch,
                base,
                repository,
                setup_session_left_open: None,
            });
        }
    }
    if data.get("kind").and_then(Value::as_str) == Some("error")
        && let Some(Value::Object(error)) = data.get("error")
        && let Some(code) = error.get("code").and_then(Value::as_str)
        && is_thread_error_code(code)
    {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let next_action = error
            .get("next_action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut details = error
            .get("details")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        details.insert("device".to_owned(), json!(device));
        return Err(Box::new(thread_tool_failure(
            code,
            message,
            next_action,
            Some(Value::Object(details)),
        )));
    }
    Err(Box::new(unsupported(
        device,
        format!("Device {device} answered the worktree request with an unexpected reply."),
        "Update omo on that device.",
    )))
}

/// One worktree request to another device's omo (`far_extension_request`, `omo.thread.worktree`,
/// `worktree_rpc.rs`).
async fn far_worktree_request(
    remote: &RemoteThreadSurface,
    device: &str,
    cwd: &str,
    request: Value,
) -> Result<crate::thread::remote::far_request::FarAnswered, Box<ThreadToolFailure>> {
    far_extension_request(
        remote,
        device,
        cwd,
        THREAD_WORKTREE_RPC,
        request,
        (
            &format!("omo on device {device} cannot create worktrees yet."),
            "Update omo on that device, then retry.",
        ),
    )
    .await
}

/// Creates a thread's worktree on another device (`far_worktree_request`).
pub async fn prepare_remote_worktree(
    remote: &RemoteThreadSurface,
    device: &str,
    cwd: &str,
    request: &WorktreeRequest,
) -> WorktreeOutcome {
    let mut payload = Map::new();
    payload.insert("cwd".to_owned(), json!(cwd));
    if let Some(branch) = &request.branch {
        payload.insert("branch".to_owned(), json!(branch));
    }
    if let Some(base) = &request.base {
        payload.insert("base".to_owned(), json!(base));
    }
    let answered = far_worktree_request(remote, device, cwd, Value::Object(payload)).await?;
    let mut worktree = far_outcome(&answered.data, device)?;
    worktree.setup_session_left_open = answered.left_open;
    Ok(worktree)
}

/// Removes the worktree `prepare_remote_worktree` made on `device` for a thread whose open then failed (#13450 review).
pub async fn remove_remote_worktree(
    remote: &RemoteThreadSurface,
    device: &str,
    worktree: &ThreadWorktree,
) -> Option<ThreadToolFailure> {
    let request = json!({ "remove": { "path": worktree.path, "branch": worktree.branch } });
    let answered = far_worktree_request(remote, device, &worktree.repository, request).await;
    if let Ok(ref ans) = answered
        && ans.data.get("kind").and_then(Value::as_str) == Some("removed")
    {
        return None;
    }
    let cause_code = match answered {
        Ok(ans) => far_outcome(&ans.data, device)
            .err()
            .map(|e| e.code.as_str().to_owned()),
        Err(err) => Some(err.code.as_str().to_owned()),
    };
    let mut details = Map::new();
    details.insert("device".to_owned(), json!(device));
    details.insert("path".to_owned(), json!(worktree.path));
    details.insert("branch".to_owned(), json!(worktree.branch));
    details.insert("repository".to_owned(), json!(worktree.repository));
    if let Some(code) = cause_code {
        details.insert("cause".to_owned(), json!(code));
    }
    Some(folder_failure(
        "worktree_left_behind",
        format!("The worktree made on device {device} could not be removed."),
        Some(Value::Object(details)),
    ))
}
