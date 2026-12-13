//! `tools/control/cancel.test.ts`

use std::sync::Arc;

use pretty_assertions::assert_eq;

use crate::manager::manager_tests::fakes::{Harness, base_spec, default_manager, started};
use crate::manager::types::ManagerStartSpec;
use crate::state::TaskStatus;
use crate::tools::control::cancel::{
    TaskCancelDeps, TaskCancelInput, TaskCancelTool, create_task_cancel_tool, run_task_cancel,
    run_task_cancel_as, with_dropped_steering_notice,
};
use crate::tools::control::send::run_task_send;
use crate::tools::control::send_schema::{TaskSendInput, TaskSendMessage};
use crate::tools::control::types::{
    CancelManager, CancelOutcome, CancelResultDetails, SendResultDetails, SessionIdCarrier,
    SessionIdSource,
};

fn start_running(harness: &Harness) -> String {
    let spec = ManagerStartSpec {
        parent_session_id: "p1".to_string(),
        ..base_spec()
    };
    let task = started(harness.manager.start(&spec));
    harness.in_process.wait_handle(&task.task_id);
    task.task_id
}

fn status_str(harness: &Harness, task_id: &str) -> Option<&'static str> {
    harness
        .manager
        .get(task_id)
        .map(|record| record.status.as_str())
}

fn cancel_by_id(
    harness: &Harness,
    task_id: &str,
) -> crate::tools::control::types::CancelToolResult {
    run_task_cancel(
        &harness.manager,
        &TaskCancelInput {
            task_id: Some(task_id.to_string()),
            ..TaskCancelInput::default()
        },
    )
}

#[test]
fn given_the_task_cancel_tool_when_created_then_it_exposes_custom_call_and_result_renderers() {
    let harness = default_manager();

    let tool = create_task_cancel_tool(TaskCancelDeps {
        manager: Arc::new(harness.manager.clone()) as Arc<dyn CancelManager>,
        resolve_caller_session_id: None,
    });

    // Rust analogue of `typeof tool.renderCall === "function"`: the methods exist and resolve.
    let _render_call = TaskCancelTool::render_call;
    let _render_result = TaskCancelTool::render_result;
    assert_eq!(tool.name, "task_cancel");
}

#[test]
fn given_a_running_child_when_cancelled_with_a_reason_then_the_exact_post_state_is_reported() {
    let harness = default_manager();
    let task_id = start_running(&harness);

    let result = run_task_cancel(
        &harness.manager,
        &TaskCancelInput {
            task_id: Some(task_id.clone()),
            reason: Some("no longer needed".to_string()),
            ..TaskCancelInput::default()
        },
    );

    assert_eq!(result.details.kind(), "cancelled");
    let CancelResultDetails::Cancelled {
        previous_status,
        status,
        ..
    } = &result.details
    else {
        panic!("expected cancelled");
    };
    assert_eq!(previous_status.as_str(), "running");
    assert_eq!(status.as_str(), "cancelled");
    assert_eq!(status_str(&harness, &task_id), Some("cancelled"));
}

#[test]
fn given_a_cancelled_child_when_task_send_follows_up_then_the_child_is_not_continuable() {
    let harness = default_manager();
    let task_id = start_running(&harness);
    let cancelled = cancel_by_id(&harness, &task_id);
    assert_eq!(cancelled.details.kind(), "cancelled");

    let result = run_task_send(
        &harness.manager,
        &TaskSendInput {
            to: task_id.clone(),
            message: Some(TaskSendMessage::Plain("continue anyway".to_string())),
            team_run_id: None,
            summary: None,
            all_scope: None,
        },
        Some("p1"),
        None,
    )
    .expect("send succeeds");

    assert_eq!(result.details.kind(), "not_continuable");
    assert!(matches!(
        result.details,
        SendResultDetails::NotContinuable { .. }
    ));
    assert_eq!(status_str(&harness, &task_id), Some("cancelled"));
}

#[test]
fn given_an_already_cancelled_child_when_cancelled_again_then_it_is_a_noop_with_the_cancelled_status()
 {
    let harness = default_manager();
    let task_id = start_running(&harness);
    cancel_by_id(&harness, &task_id);

    let result = cancel_by_id(&harness, &task_id);

    assert_eq!(result.details.kind(), "noop");
    let CancelResultDetails::Noop { status, .. } = &result.details else {
        panic!("expected noop");
    };
    assert_eq!(status.as_str(), "cancelled");
}

#[test]
fn given_an_unknown_id_when_cancelled_then_not_found_is_returned() {
    let harness = default_manager();

    let result = cancel_by_id(&harness, "st_deadbeef");

    assert_eq!(result.details.kind(), "not_found");
}

#[test]
fn given_no_identifier_when_cancelled_then_invalid_arguments_is_returned() {
    let harness = default_manager();

    let result = run_task_cancel(&harness.manager, &TaskCancelInput::default());

    assert_eq!(result.details.kind(), "invalid_arguments");
}

#[test]
fn dropped_steering_notice_formats_singular_plural_and_zero_counts() {
    assert_eq!(
        with_dropped_steering_notice("Cancelled task.", 1),
        "Cancelled task.\n1 queued message was not delivered. Resend it to a new task."
    );
    assert_eq!(
        with_dropped_steering_notice("Cancelled task.", 2),
        "Cancelled task.\n2 queued messages were not delivered. Resend them to a new task."
    );
    assert_eq!(
        with_dropped_steering_notice("Cancelled task.", 0),
        "Cancelled task."
    );
}

#[test]
fn given_the_task_cancel_tool_when_reading_its_description_then_it_names_the_terminal_contract_without_stale_revive_wording()
 {
    let harness = default_manager();

    let description = create_task_cancel_tool(TaskCancelDeps {
        manager: Arc::new(harness.manager.clone()) as Arc<dyn CancelManager>,
        resolve_caller_session_id: None,
    })
    .description;

    assert!(description.contains("NOT resumable"));
    assert!(!description.contains("task_interrupt"));
    assert!(!description.to_lowercase().contains("revive"));
}

#[test]
fn given_a_task_of_another_session_when_the_caller_cancels_it_then_it_reads_as_not_found() {
    let harness = default_manager();
    let task_id = start_running(&harness);
    let by_id = TaskCancelInput {
        task_id: Some(task_id.clone()),
        ..TaskCancelInput::default()
    };

    let foreign = run_task_cancel_as(&harness.manager, &by_id, Some("intruder"));
    assert_eq!(foreign.details.kind(), "not_found");
    assert_eq!(status_str(&harness, &task_id), Some("running"));

    let own = run_task_cancel_as(&harness.manager, &by_id, Some("p1"));
    assert_eq!(own.details.kind(), "cancelled");
    assert_eq!(status_str(&harness, &task_id), Some("cancelled"));
}

#[test]
fn given_a_call_without_a_session_when_it_cancels_then_nothing_is_cancelled() {
    let harness = default_manager();
    let task_id = start_running(&harness);
    let by_id = TaskCancelInput {
        task_id: Some(task_id.clone()),
        ..TaskCancelInput::default()
    };

    let result = run_task_cancel_as(&harness.manager, &by_id, None);

    assert_eq!(result.details.kind(), "not_found");
    assert_eq!(status_str(&harness, &task_id), Some("running"));
}

#[test]
fn given_an_empty_session_when_the_caller_cancels_then_nothing_is_cancelled() {
    let harness = default_manager();
    let task_id = start_running(&harness);
    let by_id = TaskCancelInput {
        task_id: Some(task_id.clone()),
        ..TaskCancelInput::default()
    };

    let result = run_task_cancel_as(&harness.manager, &by_id, Some("  "));

    assert_eq!(result.details.kind(), "not_found");
    assert_eq!(status_str(&harness, &task_id), Some("running"));
}

/// Records which entry point the tool drove and with what session.
#[derive(Default)]
struct RecordingCancelManager {
    calls: std::sync::Mutex<Vec<String>>,
}

impl CancelManager for RecordingCancelManager {
    fn cancel_task(&self, id_or_name: &str, _reason: Option<&str>) -> CancelOutcome {
        self.calls
            .lock()
            .unwrap()
            .push(format!("unscoped:{id_or_name}"));
        CancelOutcome::NotFound {
            reason: "recorded".to_string(),
        }
    }

    fn cancel_task_as(
        &self,
        caller_session_id: &str,
        id_or_name: &str,
        _reason: Option<&str>,
    ) -> CancelOutcome {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{caller_session_id}:{id_or_name}"));
        CancelOutcome::NotFound {
            reason: "recorded".to_string(),
        }
    }

    fn get_status(&self, _task_id: &str) -> Option<TaskStatus> {
        None
    }
}

#[test]
fn given_the_calling_session_when_the_tool_cancels_then_the_scoped_entry_point_gets_that_session() {
    let manager = RecordingCancelManager::default();
    let by_name = TaskCancelInput {
        name: Some("worker".to_string()),
        ..TaskCancelInput::default()
    };

    run_task_cancel_as(&manager, &by_name, Some("ses_caller"));
    run_task_cancel_as(&manager, &by_name, None);

    assert_eq!(*manager.calls.lock().unwrap(), vec!["ses_caller:worker"]);
}

struct P1Session;

impl SessionIdSource for P1Session {
    fn get_session_id(&self) -> String {
        "p1".to_string()
    }
}

struct P1Carrier {
    session: P1Session,
}

impl SessionIdCarrier for P1Carrier {
    fn session_manager(&self) -> &dyn SessionIdSource {
        &self.session
    }
}

/// The model-facing tool takes its caller from the carrier the way `task_send` does: it cancels the
/// caller's own task, and no other session's — never the unscoped path.
#[test]
fn given_the_task_cancel_tool_when_executed_with_a_session_carrier_then_only_the_callers_task_is_cancelled()
 {
    let harness = default_manager();
    let task_id = start_running(&harness);
    let tool = create_task_cancel_tool(TaskCancelDeps {
        manager: Arc::new(harness.manager.clone()) as Arc<dyn CancelManager>,
        resolve_caller_session_id: None,
    });
    let by_id = TaskCancelInput {
        task_id: Some(task_id.clone()),
        ..TaskCancelInput::default()
    };

    let own = tool.execute("call-1", &by_id, &P1Carrier { session: P1Session });
    // p1 owns the task, so this first pass cancels it; a foreign carrier must not.
    assert_eq!(own.details.kind(), "cancelled");
    assert_eq!(status_str(&harness, &task_id), Some("cancelled"));

    let harness = default_manager();
    let task_id = start_running(&harness);
    let tool = create_task_cancel_tool(TaskCancelDeps {
        manager: Arc::new(harness.manager.clone()) as Arc<dyn CancelManager>,
        resolve_caller_session_id: None,
    });
    let by_id = TaskCancelInput {
        task_id: Some(task_id.clone()),
        ..TaskCancelInput::default()
    };

    let denied = tool.execute(
        "call-2",
        &by_id,
        &RecordingCarrier {
            session: RecordingSession("intruder".to_string()),
        },
    );
    assert_eq!(denied.details.kind(), "not_found");
    assert_eq!(status_str(&harness, &task_id), Some("running"));
}

struct RecordingSession(String);

impl SessionIdSource for RecordingSession {
    fn get_session_id(&self) -> String {
        self.0.clone()
    }
}

struct RecordingCarrier {
    session: RecordingSession,
}

impl SessionIdCarrier for RecordingCarrier {
    fn session_manager(&self) -> &dyn SessionIdSource {
        &self.session
    }
}

/// Name resolution prefers the caller's own task, and the owner's root session may cancel by name.
#[test]
fn given_same_named_tasks_when_the_caller_cancels_by_name_then_the_callers_own_task_is_cancelled() {
    let harness = default_manager();
    let start = |parent: &str| {
        let spec = ManagerStartSpec {
            parent_session_id: parent.to_string(),
            name: Some("worker".to_string()),
            ..base_spec()
        };
        let task = started(harness.manager.start(&spec));
        harness.in_process.wait_handle(&task.task_id);
        task.task_id
    };
    let foreign_id = start("other");
    let own_id = start("p1");

    let result = run_task_cancel_as(
        &harness.manager,
        &TaskCancelInput {
            name: Some("worker".to_string()),
            ..TaskCancelInput::default()
        },
        Some("p1"),
    );

    assert_eq!(result.details.kind(), "cancelled");
    assert_eq!(status_str(&harness, &own_id), Some("cancelled"));
    assert_eq!(status_str(&harness, &foreign_id), Some("running"));
}

#[test]
fn given_a_task_whose_exact_id_is_the_callers_own_name_when_the_caller_cancels_by_id_then_the_own_task_is_cancelled()
 {
    let harness = default_manager();
    let own_spec = ManagerStartSpec {
        parent_session_id: "p1".to_string(),
        ..base_spec()
    };
    let own = started(harness.manager.start(&own_spec));
    harness.in_process.wait_handle(&own.task_id);
    let foreign_spec = ManagerStartSpec {
        parent_session_id: "other".to_string(),
        name: Some(own.task_id.clone()),
        ..base_spec()
    };
    let foreign = started(harness.manager.start(&foreign_spec));
    harness.in_process.wait_handle(&foreign.task_id);

    let result = run_task_cancel_as(
        &harness.manager,
        &TaskCancelInput {
            task_id: Some(own.task_id.clone()),
            ..TaskCancelInput::default()
        },
        Some("p1"),
    );

    assert_eq!(result.details.kind(), "cancelled");
    assert_eq!(status_str(&harness, &own.task_id), Some("cancelled"));
    assert_eq!(status_str(&harness, &foreign.task_id), Some("running"));
}

#[test]
fn given_same_session_owns_the_id_and_a_name_colliding_task_when_the_caller_cancels_by_that_id_then_the_id_owner_is_cancelled()
 {
    // The discriminating case: both tasks belong to the SAME caller, so ordinary scoped name
    // lookup would find either. The caller's own task A carries the exact id X while task B is
    // named X; cancelling "X" must take A (the id reading), not B (the name reading). Without
    // the explicit-id-first branch in `cancel_task_scoped`, the name lookup could return B.
    let harness = default_manager();
    let own_spec = ManagerStartSpec {
        parent_session_id: "p1".to_string(),
        ..base_spec()
    };
    let own = started(harness.manager.start(&own_spec));
    harness.in_process.wait_handle(&own.task_id);
    let named_spec = ManagerStartSpec {
        parent_session_id: "p1".to_string(),
        name: Some(own.task_id.clone()),
        ..base_spec()
    };
    let named = started(harness.manager.start(&named_spec));
    harness.in_process.wait_handle(&named.task_id);
    assert_ne!(own.task_id, named.task_id);

    let result = run_task_cancel_as(
        &harness.manager,
        &TaskCancelInput {
            task_id: Some(own.task_id.clone()),
            ..TaskCancelInput::default()
        },
        Some("p1"),
    );

    assert_eq!(result.details.kind(), "cancelled");
    assert_eq!(status_str(&harness, &own.task_id), Some("cancelled"));
    assert_eq!(status_str(&harness, &named.task_id), Some("running"));
}

#[test]
fn given_a_task_whose_root_session_calls_when_it_cancels_by_id_then_the_child_is_cancelled() {
    let harness = default_manager();
    let mut spec = base_spec();
    spec.parent_session_id = "child-1".to_string();
    spec.root_session_id = Some("root-1".to_string());
    let task = started(harness.manager.start(&spec));
    harness.in_process.wait_handle(&task.task_id);
    let record = harness.manager.get(&task.task_id).expect("record");
    assert_eq!(record.root_session_id, "root-1");

    let result = run_task_cancel_as(
        &harness.manager,
        &TaskCancelInput {
            task_id: Some(task.task_id.clone()),
            ..TaskCancelInput::default()
        },
        Some("root-1"),
    );

    assert_eq!(result.details.kind(), "cancelled");
    assert_eq!(status_str(&harness, &task.task_id), Some("cancelled"));
}
