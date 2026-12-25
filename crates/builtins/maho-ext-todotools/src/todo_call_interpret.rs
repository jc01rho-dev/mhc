//! senpi `todo-call-interpret.ts`: infers the operation and dispatches to the list/target interpreters.
use crate::todo_call_command::{
    RecoveryCall, TodoCommand, TodoDecision, refuse_decision, run_decision,
};
use crate::todo_call_interpret_list::{interpret_append, interpret_init};
use crate::todo_call_interpret_targets::{
    StatusOp, interpret_rm, interpret_start, interpret_status,
};
use crate::todo_call_read::{TodoCallRead, TodoReadField, texts_of_field};
use crate::todo_call_targets::unique_preserving_order;
use crate::todo_near_match::{MatchOptions, TaskMatch, match_task};
use crate::todo_types::{TodoOperation, TodoPhase};

fn has_any_task(current: &[TodoPhase]) -> bool {
    current.iter().any(|phase| !phase.tasks.is_empty())
}

fn infer_operation(
    read: &TodoCallRead,
    current: &[TodoPhase],
    notes: &mut Vec<String>,
) -> Result<TodoOperation, TodoDecision> {
    if let Some(op) = read.op {
        return Ok(op);
    }
    if let Some(issue) = &read.alias_issue {
        return Err(refuse_decision(
            format!("Missing \"op\" and {issue}"),
            vec![RecoveryCall::View],
        ));
    }
    match &read.list {
        TodoReadField::Phases { .. } => {
            notes.push("**OP OMITTED: READ AS init. PASS op.**".to_owned());
            return Ok(TodoOperation::Init);
        }
        // SAFETY-DIVERGENCE(senpi `todo-call-interpret.ts`): upstream reads a list without tasks as init too,
        // which drops the current list. An empty `list` is serializer padding here, so the other fields decide.
        TodoReadField::Taskless => {
            return Err(refuse_decision(
                "Missing \"op\" and \"list\" has no tasks. Pass \"op\" explicitly.",
                vec![RecoveryCall::View],
            ));
        }
        TodoReadField::Invalid { reason } => {
            return Err(refuse_decision(reason.clone(), vec![RecoveryCall::View]));
        }
        _ => {}
    }
    if matches!(&read.items, TodoReadField::Phases { .. }) {
        return Err(refuse_decision(
            "Missing \"op\": phased \"items\" can be an init list or phases to append; pass \"op\" explicitly.",
            vec![RecoveryCall::View],
        ));
    }
    if let Some(alias) = &read.alias {
        notes.push(format!(
            "**OP OMITTED: READ AS {}. PASS op.**",
            alias.name.as_str()
        ));
        return Ok(alias.name.operation());
    }
    if let TodoReadField::Invalid { reason } = &read.task {
        return Err(refuse_decision(reason.clone(), vec![RecoveryCall::View]));
    }
    if let TodoReadField::Invalid { reason } = &read.items {
        return Err(refuse_decision(reason.clone(), vec![RecoveryCall::View]));
    }
    let mut combined: Vec<String> = texts_of_field(&read.task);
    combined.extend(texts_of_field(&read.items));
    let texts = unique_preserving_order(&combined);
    if !texts.is_empty() {
        if read.phase.is_some() || read.phase_issue.is_some() {
            notes.push("**OP OMITTED: READ AS append. PASS op.**".to_owned());
            return Ok(TodoOperation::Append);
        }
        if !has_any_task(current) {
            notes.push("**OP OMITTED: READ AS init. PASS op.**".to_owned());
            return Ok(TodoOperation::Init);
        }
        let mut existing_content: Option<String> = None;
        for text in &texts {
            let found = match match_task(
                current,
                text,
                MatchOptions {
                    near: true,
                    near_open_only: false,
                },
            ) {
                TaskMatch::Exact { content } | TaskMatch::Near { content } => Some(content),
                TaskMatch::AmbiguousExact { content, .. } => Some(content),
                TaskMatch::AmbiguousNear { candidates } => candidates.first().cloned(),
                TaskMatch::Missing { .. } => None,
            };
            if existing_content.is_none()
                && let Some(content) = found
            {
                existing_content = Some(content);
            }
        }
        if let Some(content) = existing_content {
            return Err(refuse_decision(
                "Missing \"op\": the task texts name existing tasks, so start, done and drop differ. Pass \"op\" explicitly.",
                vec![
                    RecoveryCall::Done {
                        task: content.clone(),
                    },
                    RecoveryCall::Start { task: content },
                    RecoveryCall::View,
                ],
            ));
        }
        notes.push("**OP OMITTED: READ AS append. PASS op.**".to_owned());
        return Ok(TodoOperation::Append);
    }
    if read.phase.is_some() {
        return Err(refuse_decision(
            "Missing \"op\": a \"phase\" target needs an explicit op (start, done, drop or rm).",
            vec![RecoveryCall::View],
        ));
    }
    if let Some(issue) = &read.phase_issue {
        return Err(refuse_decision(issue.clone(), vec![RecoveryCall::View]));
    }
    notes.push("**OP OMITTED: READ AS view. PASS op.**".to_owned());
    Ok(TodoOperation::View)
}

pub fn interpret_todo_call(read: &TodoCallRead, current: &[TodoPhase]) -> TodoDecision {
    if let Some(issue) = &read.argument_issue {
        return refuse_decision(issue.clone(), vec![RecoveryCall::View]);
    }
    if let Some(issue) = &read.op_issue {
        return refuse_decision(issue.clone(), vec![RecoveryCall::View]);
    }
    let mut notes = read.notes.clone();
    let op = match infer_operation(read, current, &mut notes) {
        Ok(op) => op,
        Err(decision) => return decision,
    };
    match op {
        TodoOperation::View => run_decision(TodoCommand::View, notes),
        TodoOperation::Init => interpret_init(read, current, &mut notes),
        TodoOperation::Append => interpret_append(read, current, &mut notes),
        TodoOperation::Start => interpret_start(read, current, &mut notes),
        TodoOperation::Rm => interpret_rm(read, current, &mut notes),
        TodoOperation::Done => interpret_status(StatusOp::Done, read, current, &mut notes),
        TodoOperation::Drop => interpret_status(StatusOp::Drop, read, current, &mut notes),
    }
}
