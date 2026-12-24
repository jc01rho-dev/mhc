//! senpi `todo-call-command.ts`: the interpreted todo command and its refusal decisions.
use crate::todo_call_decode::{TodoPhaseSpec, json_quote, unique_notes};
use crate::todo_types::TodoOperation;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TodoCommand {
    View,
    Init { phases: Vec<TodoPhaseSpec> },
    Append { entries: Vec<TodoPhaseSpec> },
    Start { task: String },
    Done { targets: Vec<String> },
    Drop { targets: Vec<String> },
    DonePhase { phase: String },
    DropPhase { phase: String },
    Rm { targets: Vec<String> },
    RmPhase { phase: String },
    RmAll,
}

impl TodoCommand {
    pub fn operation(&self) -> TodoOperation {
        match self {
            TodoCommand::View => TodoOperation::View,
            TodoCommand::Init { .. } => TodoOperation::Init,
            TodoCommand::Append { .. } => TodoOperation::Append,
            TodoCommand::Start { .. } => TodoOperation::Start,
            TodoCommand::Done { .. } | TodoCommand::DonePhase { .. } => TodoOperation::Done,
            TodoCommand::Drop { .. } | TodoCommand::DropPhase { .. } => TodoOperation::Drop,
            TodoCommand::Rm { .. } | TodoCommand::RmPhase { .. } | TodoCommand::RmAll => {
                TodoOperation::Rm
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryCall {
    View,
    Append {
        phase: Option<String>,
        items: Vec<String>,
    },
    Start {
        task: String,
    },
    Done {
        task: String,
    },
    Drop {
        task: String,
    },
    Rm {
        task: String,
    },
    DonePhase {
        phase: String,
    },
    DropPhase {
        phase: String,
    },
    RmPhase {
        phase: String,
    },
    RmAll,
}

impl RecoveryCall {
    /// The canonical JSON call the model can send as-is, with the upstream key order.
    pub fn json(&self) -> String {
        match self {
            RecoveryCall::View => "{\"op\":\"view\"}".to_owned(),
            RecoveryCall::Append { phase, items } => {
                let items_json = serde_json::to_string(items)
                    .unwrap_or_else(|error| panic!("serialize recovery items: {error}"));
                match phase {
                    Some(phase) => format!(
                        "{{\"op\":\"append\",\"phase\":{},\"items\":{items_json}}}",
                        json_quote(phase)
                    ),
                    None => format!("{{\"op\":\"append\",\"items\":{items_json}}}"),
                }
            }
            RecoveryCall::Start { task } => {
                format!("{{\"op\":\"start\",\"task\":{}}}", json_quote(task))
            }
            RecoveryCall::Done { task } => {
                format!("{{\"op\":\"done\",\"task\":{}}}", json_quote(task))
            }
            RecoveryCall::Drop { task } => {
                format!("{{\"op\":\"drop\",\"task\":{}}}", json_quote(task))
            }
            RecoveryCall::Rm { task } => {
                format!("{{\"op\":\"rm\",\"task\":{}}}", json_quote(task))
            }
            RecoveryCall::DonePhase { phase } => {
                format!("{{\"op\":\"done\",\"phase\":{}}}", json_quote(phase))
            }
            RecoveryCall::DropPhase { phase } => {
                format!("{{\"op\":\"drop\",\"phase\":{}}}", json_quote(phase))
            }
            RecoveryCall::RmPhase { phase } => {
                format!("{{\"op\":\"rm\",\"phase\":{}}}", json_quote(phase))
            }
            RecoveryCall::RmAll => "{\"op\":\"rm\"}".to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TodoDecision {
    Run {
        command: TodoCommand,
        notes: Vec<String>,
    },
    Refuse {
        reason: String,
        recovery: Vec<String>,
    },
}

pub fn run_decision(command: TodoCommand, notes: Vec<String>) -> TodoDecision {
    TodoDecision::Run {
        command,
        notes: unique_notes(notes),
    }
}

pub fn refuse_decision(reason: impl Into<String>, recovery: Vec<RecoveryCall>) -> TodoDecision {
    let calls: Vec<String> = recovery.into_iter().map(|call| call.json()).collect();
    let first = calls
        .first()
        .cloned()
        .unwrap_or_else(|| "{\"op\":\"view\"}".to_owned());
    let reason = reason.into();
    TodoDecision::Refuse {
        reason: format!("{reason} Run: {first}"),
        recovery: calls,
    }
}
