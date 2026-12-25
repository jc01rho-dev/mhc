//! senpi `todo-call-apply.ts`: applies an interpreted todo command to the current list.
use crate::todo_call_command::TodoCommand;
use crate::todo_query::normalize_in_progress_task;
use crate::todo_types::{TodoItem, TodoPhase, TodoStatus};

fn apply_target_status(phases: &mut [TodoPhase], targets: &[String], status: TodoStatus) {
    for phase in phases {
        for item in &mut phase.tasks {
            if targets
                .iter()
                .any(|target| target.as_str() == item.content.as_str())
            {
                item.status = status;
            }
        }
    }
}

fn apply_phase_status(phases: &mut [TodoPhase], name: &str, status: TodoStatus) {
    if let Some(phase) = phases.iter_mut().find(|phase| phase.name.as_str() == name) {
        for item in &mut phase.tasks {
            item.status = status;
        }
    }
}

pub fn apply_todo_command(current: &[TodoPhase], command: &TodoCommand) -> Vec<TodoPhase> {
    let mut phases = current.to_vec();
    match command {
        TodoCommand::View => phases,
        TodoCommand::Init { phases: entries } => {
            let mut next: Vec<TodoPhase> = entries
                .iter()
                .map(|entry| TodoPhase {
                    name: entry.phase.clone(),
                    tasks: entry
                        .items
                        .iter()
                        .map(|content| TodoItem {
                            content: content.clone(),
                            status: TodoStatus::Pending,
                        })
                        .collect(),
                })
                .collect();
            normalize_in_progress_task(&mut next);
            next
        }
        TodoCommand::Append { entries } => {
            if entries.is_empty() {
                return phases;
            }
            for entry in entries {
                if entry.items.is_empty() {
                    continue;
                }
                let index = match phases.iter().position(|phase| phase.name == entry.phase) {
                    Some(index) => index,
                    None => {
                        phases.push(TodoPhase {
                            name: entry.phase.clone(),
                            tasks: Vec::new(),
                        });
                        phases.len() - 1
                    }
                };
                for content in &entry.items {
                    phases[index].tasks.push(TodoItem {
                        content: content.clone(),
                        status: TodoStatus::Pending,
                    });
                }
            }
            normalize_in_progress_task(&mut phases);
            phases
        }
        TodoCommand::Start { task } => {
            for phase in &mut phases {
                for item in &mut phase.tasks {
                    if item.status == TodoStatus::InProgress
                        && item.content.as_str() != task.as_str()
                    {
                        item.status = TodoStatus::Pending;
                    }
                }
            }
            if let Some(hit) = phases
                .iter_mut()
                .flat_map(|phase| phase.tasks.iter_mut())
                .find(|item| item.content.as_str() == task.as_str())
            {
                hit.status = TodoStatus::InProgress;
            }
            normalize_in_progress_task(&mut phases);
            phases
        }
        TodoCommand::Done { targets } => {
            apply_target_status(&mut phases, targets, TodoStatus::Completed);
            normalize_in_progress_task(&mut phases);
            phases
        }
        TodoCommand::Drop { targets } => {
            apply_target_status(&mut phases, targets, TodoStatus::Abandoned);
            normalize_in_progress_task(&mut phases);
            phases
        }
        TodoCommand::DonePhase { phase } => {
            apply_phase_status(&mut phases, phase, TodoStatus::Completed);
            normalize_in_progress_task(&mut phases);
            phases
        }
        TodoCommand::DropPhase { phase } => {
            apply_phase_status(&mut phases, phase, TodoStatus::Abandoned);
            normalize_in_progress_task(&mut phases);
            phases
        }
        TodoCommand::Rm { targets } => {
            for phase in &mut phases {
                phase.tasks.retain(|item| {
                    !targets
                        .iter()
                        .any(|target| target.as_str() == item.content.as_str())
                });
            }
            normalize_in_progress_task(&mut phases);
            phases
        }
        TodoCommand::RmPhase { phase } => {
            if let Some(entry) = phases
                .iter_mut()
                .find(|entry| entry.name.as_str() == phase.as_str())
            {
                entry.tasks.clear();
            }
            normalize_in_progress_task(&mut phases);
            phases
        }
        TodoCommand::RmAll => {
            for phase in &mut phases {
                phase.tasks.clear();
            }
            normalize_in_progress_task(&mut phases);
            phases
        }
    }
}
