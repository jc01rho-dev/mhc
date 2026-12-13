//! Port of `tools/control/cancel.ts`.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::state::TaskStatus;
use crate::tools::control::caller_session::default_resolve_caller_session_id;
use crate::tools::control::renderers::{
    ControlCallComponent, ControlLinesComponent, ToolRenderResultOptions, render_task_cancel_call,
    render_task_cancel_result,
};
use crate::tools::control::tool_result::tool_result;
use crate::tools::control::types::{
    CallerSessionResolver, CancelManager, CancelOutcome, CancelResultDetails, CancelToolResult,
    SessionIdCarrier,
};
use crate::tools::render::RendererTheme;

pub const TASK_CANCEL_TOOL_NAME: &str = "task_cancel";
pub const TASK_CANCEL_TOOL_LABEL: &str = "Task Cancel";

const MISSING_TARGET_REASON: &str = "Provide task_id or name to identify the child task.";

pub fn with_dropped_steering_notice(message: &str, count: usize) -> String {
    if count == 0 {
        return message.to_string();
    }
    let notice = format!(
        "{count} queued message{} not delivered. Resend {} to a new task.",
        if count == 1 { " was" } else { "s were" },
        if count == 1 { "it" } else { "them" },
    );
    if message.ends_with(&notice) {
        message.to_string()
    } else {
        format!("{message}\n{notice}")
    }
}

pub const TASK_CANCEL_DESCRIPTION: &str = concat!(
    "Cancel a running child task and release its resources; the cancelled status is preserved so task_output can still report the outcome.",
    " ",
    "Cancel is terminal and NOT resumable; cancelling a child that is not running is a no-op that reports its unchanged status.",
    " ",
    "Use this to end work you no longer need.",
);

/// JSON schema equivalent of the TypeBox `TaskCancelParams` definition.
pub fn task_cancel_params_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": {
                "description": "Task id (st_...) of the child to cancel. Pass task_id or name; when both are given, task_id wins and name is ignored.",
                "type": "string"
            },
            "name": {
                "description": "Canonical task name; required if task_id is omitted.",
                "type": "string"
            },
            "reason": {
                "description": "Optional human-readable reason recorded on the cancelled task.",
                "type": "string"
            }
        }
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCancelInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone)]
pub struct TaskCancelDeps {
    pub manager: Arc<dyn CancelManager>,
    pub resolve_caller_session_id: Option<CallerSessionResolver>,
}

/// `task_cancel` from a trusted host call (the RPC bridge, the engine's own tool shell): it names
/// no calling session and reaches every task. A model-facing call goes through `run_task_cancel_as`.
pub fn run_task_cancel(manager: &dyn CancelManager, params: &TaskCancelInput) -> CancelToolResult {
    let Some(id_or_name) = params.task_id.as_deref().or(params.name.as_deref()) else {
        return missing_target_result();
    };
    let outcome = manager.cancel_task(id_or_name, params.reason.as_deref());
    cancel_result(manager, outcome)
}

/// `task_cancel` for the calling session: only that session's own tasks are cancelled (the rule
/// `task_send` uses); a task outside it reads as not found. A call that names no session cancels
/// nothing: there is no session to scope it to.
pub fn run_task_cancel_as(
    manager: &dyn CancelManager,
    params: &TaskCancelInput,
    caller_session_id: Option<&str>,
) -> CancelToolResult {
    let Some(id_or_name) = params.task_id.as_deref().or(params.name.as_deref()) else {
        return missing_target_result();
    };

    // Model-facing cancel is scoped only: a missing or empty session is not an unscoped cancel.
    let outcome = match caller_session_id {
        Some(caller) if !caller.trim().is_empty() => {
            manager.cancel_task_as(caller, id_or_name, params.reason.as_deref())
        }
        _ => CancelOutcome::NotFound {
            reason: format!(
                "Task \"{id_or_name}\" was not cancelled: task_cancel needs the calling session to scope the cancel."
            ),
        },
    };
    cancel_result(manager, outcome)
}

fn missing_target_result() -> CancelToolResult {
    tool_result(
        MISSING_TARGET_REASON,
        CancelResultDetails::InvalidArguments {
            reason: MISSING_TARGET_REASON.to_string(),
        },
    )
}

fn cancel_result(manager: &dyn CancelManager, outcome: CancelOutcome) -> CancelToolResult {
    match outcome {
        CancelOutcome::Cancelled {
            task_id,
            previous_status,
        } => {
            let status = manager
                .get_status(&task_id)
                .or_else(|| TaskStatus::parse("cancelled"))
                .unwrap_or(previous_status);
            let message = format!(
                "Cancelled {task_id} (was {}, now {}).",
                previous_status.as_str(),
                status.as_str()
            );
            tool_result(
                &message,
                CancelResultDetails::Cancelled {
                    task_id,
                    previous_status,
                    status,
                },
            )
        }
        CancelOutcome::CancelPending {
            task_id,
            previous_status,
            reason,
        } => tool_result(
            &format!(
                "Cancel requested for {task_id}, but the child is unreachable: its connection to the task host dropped. It is stopped on its host before it runs anything else once reachable, or ends when the connection does not come back; its lane is released then. task_output shows the pending cancel."
            ),
            CancelResultDetails::CancelPending {
                task_id,
                previous_status,
                reason,
            },
        ),
        CancelOutcome::Noop {
            task_id,
            status,
            reason,
        } => tool_result(
            &format!("{reason} No change."),
            CancelResultDetails::Noop {
                task_id,
                status,
                reason,
            },
        ),
        CancelOutcome::Stale {
            task_id,
            status,
            run_epoch,
            reason,
        } => tool_result(
            &reason,
            CancelResultDetails::Stale {
                task_id,
                status,
                run_epoch,
                reason: reason.clone(),
            },
        ),
        CancelOutcome::NotFound { reason } => tool_result(
            &reason,
            CancelResultDetails::NotFound {
                reason: reason.clone(),
            },
        ),
    }
}

/// Minimal model of the `task_cancel` `ToolDefinition`.
pub struct TaskCancelTool {
    pub name: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub parameters: Value,
    deps: TaskCancelDeps,
    pub resolve_caller: CallerSessionResolver,
}

impl TaskCancelTool {
    pub fn execute(
        &self,
        _tool_call_id: &str,
        params: &TaskCancelInput,
        ctx: &dyn SessionIdCarrier,
    ) -> CancelToolResult {
        let caller_session_id = (self.resolve_caller)(ctx);
        run_task_cancel_as(
            self.deps.manager.as_ref(),
            params,
            caller_session_id.as_deref(),
        )
    }

    pub fn render_call<'a>(
        &self,
        args: &TaskCancelInput,
        theme: &'a dyn RendererTheme,
    ) -> ControlCallComponent<'a> {
        render_task_cancel_call(args, theme)
    }

    pub fn render_result(
        &self,
        result: &CancelToolResult,
        options: &ToolRenderResultOptions,
        theme: &dyn RendererTheme,
    ) -> ControlLinesComponent {
        render_task_cancel_result(result, options, theme)
    }
}

pub fn create_task_cancel_tool(deps: TaskCancelDeps) -> TaskCancelTool {
    let resolve_caller = deps
        .resolve_caller_session_id
        .clone()
        .unwrap_or_else(default_caller_resolver);
    TaskCancelTool {
        name: TASK_CANCEL_TOOL_NAME,
        label: TASK_CANCEL_TOOL_LABEL,
        description: TASK_CANCEL_DESCRIPTION,
        parameters: task_cancel_params_schema(),
        deps,
        resolve_caller,
    }
}

fn default_caller_resolver() -> CallerSessionResolver {
    Arc::new(default_resolve_caller_session_id)
}
