//! senpi `todo-call-targets.ts`: collects the task/phase targets a call names and resolves them.
use crate::todo_call_command::RecoveryCall;
use crate::todo_call_decode::json_quote;
use crate::todo_call_read::{TodoCallRead, TodoReadField, texts_of_field};
use crate::todo_near_match::{MatchOptions, PhaseMatch, TaskMatch, match_phase, match_task};
use crate::todo_types::TodoPhase;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetOp {
    Start,
    Done,
    Drop,
    Rm,
}

impl TargetOp {
    pub fn as_str(self) -> &'static str {
        match self {
            TargetOp::Start => "start",
            TargetOp::Done => "done",
            TargetOp::Drop => "drop",
            TargetOp::Rm => "rm",
        }
    }
    fn task_recovery(self, task: String) -> RecoveryCall {
        match self {
            TargetOp::Start => RecoveryCall::Start { task },
            TargetOp::Done => RecoveryCall::Done { task },
            TargetOp::Drop => RecoveryCall::Drop { task },
            TargetOp::Rm => RecoveryCall::Rm { task },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhaseOp {
    Done,
    Drop,
    Rm,
}

impl PhaseOp {
    fn recovery(self, phase: String) -> RecoveryCall {
        match self {
            PhaseOp::Done => RecoveryCall::DonePhase { phase },
            PhaseOp::Drop => RecoveryCall::DropPhase { phase },
            PhaseOp::Rm => RecoveryCall::RmPhase { phase },
        }
    }
}

pub fn field_has_data(field: &TodoReadField) -> bool {
    matches!(
        field,
        TodoReadField::Texts { .. } | TodoReadField::Phases { .. }
    )
}

/// The first phased field sent with entries but no task in them: a target the call failed to fill.
pub fn taskless_field(read: &TodoCallRead) -> Option<&'static str> {
    let taskless = |field: &TodoReadField| matches!(field, TodoReadField::Taskless);
    if taskless(&read.list) {
        return Some("list");
    }
    if taskless(&read.items) {
        return Some("items");
    }
    read.alias
        .as_ref()
        .filter(|alias| taskless(&alias.value))
        .map(|alias| alias.name.as_str())
}

pub struct Collected {
    pub texts: Vec<String>,
}

pub fn unique_preserving_order(values: &[String]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for value in values {
        if seen.insert(value.clone()) {
            out.push(value.clone());
        }
    }
    out
}

fn stray_note(notes: &mut Vec<String>, used: &[String], extras: &[String], op: &str) {
    if extras.is_empty() {
        return;
    }
    notes.push(format!(
        "**IGNORED STRAY {} ON {op}: USED {}. PASS {} ONLY.**",
        extras.join(", "),
        used.join(", "),
        used.join(", ")
    ));
}

pub fn collect_targets(read: &TodoCallRead, notes: &mut Vec<String>, op: &str) -> Collected {
    let task_texts = texts_of_field(&read.task);
    let items_texts = texts_of_field(&read.items);
    let list_texts = texts_of_field(&read.list);
    let alias_texts = read
        .alias
        .as_ref()
        .map_or_else(Vec::new, |alias| texts_of_field(&alias.value));
    let mut extras: Vec<String> = Vec::new();
    if read.phase.is_some() || read.phase_issue.is_some() {
        extras.push("phase".to_owned());
    }
    if !task_texts.is_empty() {
        let mut other_extras = extras.clone();
        if field_has_data(&read.items) {
            other_extras.push("items".to_owned());
        }
        if field_has_data(&read.list) {
            other_extras.push("list".to_owned());
        }
        if let Some(alias) = &read.alias
            && field_has_data(&alias.value)
        {
            other_extras.push(alias.name.as_str().to_owned());
        }
        stray_note(notes, &["task".to_owned()], &other_extras, op);
        return Collected {
            texts: unique_preserving_order(&task_texts),
        };
    }
    let mut sources: Vec<(String, Vec<String>)> = Vec::new();
    if !items_texts.is_empty() {
        sources.push(("items".to_owned(), items_texts));
    }
    if !list_texts.is_empty() {
        sources.push(("list".to_owned(), list_texts));
    }
    if !alias_texts.is_empty() {
        let name = read
            .alias
            .as_ref()
            .map_or("alias", |alias| alias.name.as_str())
            .to_owned();
        sources.push((name, alias_texts));
    }
    if sources.is_empty() {
        return Collected { texts: Vec::new() };
    }
    let used: Vec<String> = sources.iter().map(|(name, _)| name.clone()).collect();
    stray_note(notes, &used, &extras, op);
    for (name, _) in &sources {
        if name == "items" {
            notes.push("**\"items\" READ AS TASKS. PASS \"task\".**".to_owned());
        } else if name == "list" {
            notes.push("**\"list\" READ AS TASKS. PASS \"task\".**".to_owned());
        } else {
            notes.push(format!("**\"{name}\" READ AS TASKS. PASS \"task\".**"));
        }
    }
    let flat: Vec<String> = sources.into_iter().flat_map(|(_, texts)| texts).collect();
    Collected {
        texts: unique_preserving_order(&flat),
    }
}

fn missing_task_reason(current: &[TodoPhase], text: &str, suggestion: Option<&str>) -> String {
    if let Some(rest) = text.strip_prefix("task-")
        && !rest.is_empty()
        && rest.chars().all(|character| character.is_ascii_digit())
    {
        return format!(
            "Task {} not found. Tasks are referenced by content, not by IDs: pass the task's full text from the previous result.",
            json_quote(text)
        );
    }
    let total: usize = current.iter().map(|phase| phase.tasks.len()).sum();
    let hint = if total == 0 {
        " (todo list is empty: was it replaced or not yet created?)"
    } else {
        ""
    };
    let suggest = suggestion.map_or_else(String::new, |suggestion| {
        format!(" Did you mean {}?", json_quote(suggestion))
    });
    format!("Task {} not found{hint}.{suggest}", json_quote(text))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskResolution {
    pub content: Option<String>,
    pub failure: Option<String>,
    pub recovery: Option<RecoveryCall>,
}

impl TaskResolution {
    fn content(content: String) -> Self {
        Self {
            content: Some(content),
            failure: None,
            recovery: None,
        }
    }
    fn failure(failure: String) -> Self {
        Self {
            content: None,
            failure: Some(failure),
            recovery: None,
        }
    }
}

pub fn resolve_task_text(
    current: &[TodoPhase],
    text: &str,
    op: TargetOp,
    near: bool,
    notes: &mut Vec<String>,
) -> TaskResolution {
    match match_task(
        current,
        text,
        MatchOptions {
            near,
            near_open_only: op == TargetOp::Start,
        },
    ) {
        TaskMatch::Exact { content } => TaskResolution::content(content),
        TaskMatch::Near { content } => {
            notes.push(format!(
                "**MATCHED {} (NEAR). COPY EXACT TEXT.**",
                json_quote(&content)
            ));
            TaskResolution::content(content)
        }
        TaskMatch::AmbiguousExact { phases, .. } => TaskResolution::failure(format!(
            "Task {} is ambiguous: duplicate task text exists in phases {}. Use /todo edit to make the task text unique.",
            json_quote(text),
            phases
                .iter()
                .map(|name| json_quote(name.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        TaskMatch::AmbiguousNear { candidates } => {
            let listed = candidates
                .iter()
                .map(|candidate| json_quote(candidate.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            let recovery = candidates
                .first()
                .cloned()
                .map(|first| op.task_recovery(first));
            TaskResolution {
                content: None,
                failure: Some(format!(
                    "Task {} is close to several tasks ({listed}); pass the exact text.",
                    json_quote(text)
                )),
                recovery,
            }
        }
        TaskMatch::Missing { suggestion } => {
            let failure = missing_task_reason(current, text, suggestion.as_deref());
            let recovery = suggestion.map(|suggestion| op.task_recovery(suggestion));
            TaskResolution {
                content: None,
                failure: Some(failure),
                recovery,
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhaseResolution {
    pub name: Option<String>,
    pub failure: Option<String>,
    pub recovery: Option<RecoveryCall>,
}

pub fn resolve_phase_name(
    current: &[TodoPhase],
    name: &str,
    op: PhaseOp,
    near: bool,
    notes: &mut Vec<String>,
) -> PhaseResolution {
    match match_phase(
        current,
        name,
        MatchOptions {
            near,
            near_open_only: false,
        },
    ) {
        PhaseMatch::Exact { name } => PhaseResolution {
            name: Some(name),
            failure: None,
            recovery: None,
        },
        PhaseMatch::Near { name } => {
            notes.push(format!(
                "**MATCHED PHASE {} (NEAR). COPY EXACT NAME.**",
                json_quote(&name)
            ));
            PhaseResolution {
                name: Some(name),
                failure: None,
                recovery: None,
            }
        }
        PhaseMatch::Ambiguous { names } => PhaseResolution {
            name: None,
            failure: Some(format!(
                "Phase {} is ambiguous: duplicate phase names exist ({}). Use /todo edit to make the phase name unique.",
                json_quote(name),
                names
                    .iter()
                    .map(|entry| json_quote(entry.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            recovery: None,
        },
        PhaseMatch::AmbiguousNear { names } => {
            let listed = names
                .iter()
                .map(|entry| json_quote(entry.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            let recovery = names.first().cloned().map(|first| op.recovery(first));
            PhaseResolution {
                name: None,
                failure: Some(format!(
                    "Phase {} is close to several phases ({listed}); pass the exact name.",
                    json_quote(name)
                )),
                recovery,
            }
        }
        PhaseMatch::Missing { suggestion } => {
            let suggest = suggestion
                .as_deref()
                .map_or_else(String::new, |suggestion| {
                    format!(" Did you mean {}?", json_quote(suggestion))
                });
            let recovery = suggestion.map(|suggestion| op.recovery(suggestion));
            PhaseResolution {
                name: None,
                failure: Some(format!("Phase {} not found.{suggest}", json_quote(name))),
                recovery,
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AllTargets {
    Resolved {
        targets: Vec<String>,
    },
    Failed {
        failure: String,
        recovery: RecoveryCall,
    },
}

/// Resolves every named task or none: one failure refuses the whole multi-target call.
pub fn resolve_all_texts(
    current: &[TodoPhase],
    texts: &[String],
    op: TargetOp,
    notes: &mut Vec<String>,
) -> AllTargets {
    let mut targets: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    let mut recovery: Option<RecoveryCall> = None;
    for text in texts {
        let resolution = resolve_task_text(current, text, op, op != TargetOp::Rm, notes);
        let TaskResolution {
            content,
            failure,
            recovery: call,
        } = resolution;
        if let Some(content) = content {
            targets.push(content);
        }
        if let Some(failure) = failure {
            failures.push(failure);
        }
        if recovery.is_none()
            && let Some(call) = call
        {
            recovery = Some(call);
        }
    }
    if failures.is_empty() {
        return AllTargets::Resolved {
            targets: unique_preserving_order(&targets),
        };
    }
    let fallback = if targets.is_empty() {
        RecoveryCall::View
    } else {
        op.task_recovery(targets[0].clone())
    };
    AllTargets::Failed {
        failure: failures.join(" "),
        recovery: recovery.unwrap_or(fallback),
    }
}
