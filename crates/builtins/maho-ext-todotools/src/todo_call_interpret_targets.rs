//! senpi `todo-call-interpret-targets.ts`: interprets `start`, `done`, `drop` and `rm` calls.
use crate::todo_call_command::{
    RecoveryCall, TodoCommand, TodoDecision, refuse_decision, run_decision,
};
use crate::todo_call_decode::json_quote;
use crate::todo_call_read::{TodoCallRead, TodoReadField};
use crate::todo_call_targets::{
    AllTargets, PhaseOp, TargetOp, collect_targets, field_has_data, resolve_all_texts,
    resolve_phase_name, resolve_task_text, taskless_field,
};
use crate::todo_near_match::{MatchOptions, TaskMatch, match_task};
use crate::todo_query::next_actionable_task;
use crate::todo_types::TodoPhase;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusOp {
    Done,
    Drop,
}

impl StatusOp {
    fn target(self) -> TargetOp {
        match self {
            StatusOp::Done => TargetOp::Done,
            StatusOp::Drop => TargetOp::Drop,
        }
    }
    fn phase(self) -> PhaseOp {
        match self {
            StatusOp::Done => PhaseOp::Done,
            StatusOp::Drop => PhaseOp::Drop,
        }
    }
    fn as_str(self) -> &'static str {
        self.target().as_str()
    }
    fn command_targets(self, targets: Vec<String>) -> TodoCommand {
        match self {
            StatusOp::Done => TodoCommand::Done { targets },
            StatusOp::Drop => TodoCommand::Drop { targets },
        }
    }
    fn command_phase(self, phase: String) -> TodoCommand {
        match self {
            StatusOp::Done => TodoCommand::DonePhase { phase },
            StatusOp::Drop => TodoCommand::DropPhase { phase },
        }
    }
}

/// Why a target the call did send cannot be read.
///
/// SAFETY-DIVERGENCE(senpi `todo-call-interpret-targets.ts`): upstream reads such a call as one without a target,
/// so `rm` clears the list and `done`/`drop` close the current task.
fn unreadable_target(read: &TodoCallRead, texts: &[String]) -> Option<String> {
    let invalid = |field: &TodoReadField| match field {
        TodoReadField::Invalid { reason } => Some(reason.clone()),
        _ => None,
    };
    if let Some(reason) = invalid(&read.task) {
        return Some(reason);
    }
    if !texts.is_empty() {
        return None;
    }
    invalid(&read.items)
        .or_else(|| invalid(&read.list))
        .or_else(|| read.alias.as_ref().and_then(|alias| invalid(&alias.value)))
        .or_else(|| {
            let issue = read.alias_issue.as_ref()?;
            Some(format!("the call names no target: {issue}"))
        })
}

pub fn interpret_start(
    read: &TodoCallRead,
    current: &[TodoPhase],
    notes: &mut Vec<String>,
) -> TodoDecision {
    let collected = collect_targets(read, notes, "start");
    if let Some(reason) = unreadable_target(read, &collected.texts) {
        return refuse_decision(reason, vec![RecoveryCall::View]);
    }
    if collected.texts.is_empty() {
        let reason = if read.phase.is_some() || read.phase_issue.is_some() {
            "start takes one task; \"phase\" alone cannot start a task. Pass the task text in \"task\"."
        } else {
            "start needs one task text in \"task\"."
        };
        return refuse_decision(reason, vec![RecoveryCall::View]);
    }
    if collected.texts.len() > 1 {
        let first = match_task(
            current,
            &collected.texts[0],
            MatchOptions {
                near: false,
                near_open_only: false,
            },
        );
        let recovery = match first {
            TaskMatch::Exact { content } => RecoveryCall::Start { task: content },
            _ => RecoveryCall::View,
        };
        return refuse_decision(
            format!(
                "start takes exactly one task; the call names {} tasks.",
                collected.texts.len()
            ),
            vec![recovery],
        );
    }
    let resolution = resolve_task_text(current, &collected.texts[0], TargetOp::Start, true, notes);
    if resolution.failure.is_some() || resolution.content.is_none() {
        let failure = resolution
            .failure
            .unwrap_or_else(|| "start needs one task text in \"task\".".to_owned());
        let recovery = resolution.recovery.unwrap_or(RecoveryCall::View);
        return refuse_decision(failure, vec![recovery]);
    }
    let task = resolution.content.unwrap_or_default();
    run_decision(TodoCommand::Start { task }, notes.clone())
}

pub fn interpret_status(
    op: StatusOp,
    read: &TodoCallRead,
    current: &[TodoPhase],
    notes: &mut Vec<String>,
) -> TodoDecision {
    let collected = collect_targets(read, notes, op.as_str());
    if let Some(reason) = unreadable_target(read, &collected.texts) {
        return refuse_decision(reason, vec![RecoveryCall::View]);
    }
    if !collected.texts.is_empty() {
        match resolve_all_texts(current, &collected.texts, op.target(), notes) {
            AllTargets::Failed { failure, recovery } => {
                return refuse_decision(failure, vec![recovery]);
            }
            AllTargets::Resolved { targets } => {
                return run_decision(op.command_targets(targets), notes.clone());
            }
        }
    }
    if let Some(field) = taskless_field(read) {
        return refuse_decision(
            format!(
                "{} got a \"{field}\" without tasks; nothing was changed. Name the task or phase in \"task\" or \"phase\".",
                op.as_str()
            ),
            vec![RecoveryCall::View],
        );
    }
    if let Some(issue) = &read.phase_issue {
        return refuse_decision(issue.clone(), vec![RecoveryCall::View]);
    }
    if let Some(phase_name) = &read.phase {
        let resolution = resolve_phase_name(current, phase_name, op.phase(), true, notes);
        if resolution.failure.is_some() || resolution.name.is_none() {
            let failure = resolution
                .failure
                .unwrap_or_else(|| format!("Phase {} not found.", json_quote(phase_name)));
            let recovery = resolution.recovery.unwrap_or(RecoveryCall::View);
            return refuse_decision(failure, vec![recovery]);
        }
        let name = resolution.name.unwrap_or_default();
        return run_decision(op.command_phase(name), notes.clone());
    }
    let Some(active) = next_actionable_task(current) else {
        return refuse_decision(
            format!(
                "No open task for {}: every task is completed, dropped or removed. Pass an exact task in \"task\" or a \"phase\".",
                op.as_str()
            ),
            vec![RecoveryCall::View],
        );
    };
    let target = active.content.clone();
    run_decision(op.command_targets(vec![target]), notes.clone())
}

/// A blank `task`, `phase` or other target field sent alone reads as a target the model failed to fill, not as a
/// request to clear the list: only no target at all, or both `task` and `phase` blank (all-fields serializer
/// padding), clears it.
fn single_blank_target(read: &TodoCallRead) -> Option<&'static str> {
    if read.blank_task && !read.blank_phase && read.phase.is_none() {
        return Some("task");
    }
    if read.blank_phase && !read.blank_task && !field_has_data(&read.task) {
        return Some("phase");
    }
    if read.blank_task && read.blank_phase {
        return None;
    }
    read.blank_field
}

pub fn interpret_rm(
    read: &TodoCallRead,
    current: &[TodoPhase],
    notes: &mut Vec<String>,
) -> TodoDecision {
    let collected = collect_targets(read, notes, "rm");
    if let Some(reason) = unreadable_target(read, &collected.texts) {
        return refuse_decision(reason, vec![RecoveryCall::View]);
    }
    if !collected.texts.is_empty() {
        match resolve_all_texts(current, &collected.texts, TargetOp::Rm, notes) {
            AllTargets::Failed { failure, recovery } => {
                return refuse_decision(failure, vec![recovery]);
            }
            AllTargets::Resolved { targets } => {
                return run_decision(TodoCommand::Rm { targets }, notes.clone());
            }
        }
    }
    if let Some(field) = taskless_field(read) {
        return refuse_decision(
            format!(
                "rm got a \"{field}\" without tasks; nothing was removed. Name the task or phase to remove, or send rm with no target to clear the whole list."
            ),
            vec![RecoveryCall::View, RecoveryCall::RmAll],
        );
    }
    if let Some(issue) = &read.phase_issue {
        return refuse_decision(issue.clone(), vec![RecoveryCall::View]);
    }
    if let Some(phase_name) = &read.phase {
        let resolution = resolve_phase_name(current, phase_name, PhaseOp::Rm, false, notes);
        if resolution.failure.is_some() || resolution.name.is_none() {
            let failure = resolution
                .failure
                .unwrap_or_else(|| format!("Phase {} not found.", json_quote(phase_name)));
            let recovery = resolution.recovery.unwrap_or(RecoveryCall::View);
            return refuse_decision(failure, vec![recovery]);
        }
        let name = resolution.name.unwrap_or_default();
        return run_decision(TodoCommand::RmPhase { phase: name }, notes.clone());
    }
    if let Some(blank_field) = single_blank_target(read) {
        return refuse_decision(
            format!(
                "rm got a blank \"{blank_field}\" and no other target; nothing was removed. Name the task or phase to remove, or send rm with no target to clear the whole list."
            ),
            vec![RecoveryCall::View, RecoveryCall::RmAll],
        );
    }
    run_decision(TodoCommand::RmAll, notes.clone())
}
