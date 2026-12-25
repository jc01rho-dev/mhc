//! senpi `todo-call-resolve.ts`: read -> interpret -> apply, one pure path for every todo call.
use crate::todo_call_apply::apply_todo_command;
use crate::todo_call_command::{TodoCommand, TodoDecision};
use crate::todo_call_interpret::interpret_todo_call;
use crate::todo_call_read::read_todo_call;
use crate::todo_types::{TodoOperation, TodoPhase};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TodoResolved {
    Ran {
        op: TodoOperation,
        command: TodoCommand,
        phases: Vec<TodoPhase>,
        notes: Vec<String>,
    },
    Refused {
        reason: String,
        recovery: Vec<String>,
    },
}

pub fn resolve_todo_call(raw_args: &Value, current: &[TodoPhase]) -> TodoResolved {
    let read = read_todo_call(raw_args);
    let decision = interpret_todo_call(&read, current);
    match decision {
        TodoDecision::Refuse { reason, recovery } => TodoResolved::Refused { reason, recovery },
        TodoDecision::Run { command, notes } => {
            let op = command.operation();
            let phases = apply_todo_command(current, &command);
            TodoResolved::Ran {
                op,
                command,
                phases,
                notes,
            }
        }
    }
}
