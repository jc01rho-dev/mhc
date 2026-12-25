//! senpi `todo-call-interpret-list.ts`: interprets `init` and `append` calls into commands.
use crate::todo_call_command::{
    RecoveryCall, TodoCommand, TodoDecision, refuse_decision, run_decision,
};
use crate::todo_call_decode::{TodoPhaseSpec, json_quote};
use crate::todo_call_read::{AliasName, TodoCallRead, TodoReadField};
use crate::todo_call_targets::{field_has_data, taskless_field, unique_preserving_order};
use crate::todo_query::next_actionable_task;
use crate::todo_types::{DEFAULT_INIT_PHASE, TodoPhase, TodoStatus};
use std::collections::{HashMap, HashSet};

pub fn has_open_task(current: &[TodoPhase]) -> bool {
    current.iter().any(|phase| {
        phase
            .tasks
            .iter()
            .any(|task| matches!(task.status, TodoStatus::Pending | TodoStatus::InProgress))
    })
}

fn current_phase_name(current: &[TodoPhase]) -> String {
    if let Some(active) = next_actionable_task(current)
        && let Some(phase) = current
            .iter()
            .find(|phase| phase.tasks.iter().any(|task| std::ptr::eq(task, active)))
    {
        return phase.name.clone();
    }
    current
        .last()
        .map(|phase| phase.name.clone())
        .unwrap_or_else(|| DEFAULT_INIT_PHASE.to_owned())
}

fn canonicalize_phases(
    entries: &[TodoPhaseSpec],
    notes: &mut Vec<String>,
    label: &str,
) -> Vec<TodoPhaseSpec> {
    let mut merged: Vec<TodoPhaseSpec> = Vec::new();
    let mut indices: HashMap<String, usize> = HashMap::new();
    let mut seen_tasks: HashSet<String> = HashSet::new();
    for entry in entries {
        let index = if let Some(index) = indices.get(&entry.phase).copied() {
            notes.push(format!(
                "**MERGED DUPLICATE PHASE {} IN \"{label}\".**",
                json_quote(&entry.phase)
            ));
            index
        } else {
            let index = merged.len();
            indices.insert(entry.phase.clone(), index);
            merged.push(TodoPhaseSpec {
                phase: entry.phase.clone(),
                items: Vec::new(),
            });
            index
        };
        for content in &entry.items {
            if !seen_tasks.insert(content.clone()) {
                notes.push(format!(
                    "**KEPT FIRST DUPLICATE TASK {} IN \"{label}\".**",
                    json_quote(content)
                ));
                continue;
            }
            merged[index].items.push(content.clone());
        }
    }
    merged
        .into_iter()
        .filter(|entry| !entry.items.is_empty())
        .collect()
}

fn collect_new_entry_items(entries: &[TodoPhaseSpec], current: &[TodoPhase]) -> Vec<TodoPhaseSpec> {
    let mut existing: HashSet<String> = HashSet::new();
    for phase in current {
        for task in &phase.tasks {
            existing.insert(task.content.clone());
        }
    }
    let mut out: Vec<TodoPhaseSpec> = Vec::new();
    for entry in entries {
        let mut fresh: Vec<String> = Vec::new();
        for content in &entry.items {
            if !existing.insert(content.clone()) {
                continue;
            }
            fresh.push(content.clone());
        }
        if !fresh.is_empty() {
            out.push(TodoPhaseSpec {
                phase: entry.phase.clone(),
                items: fresh,
            });
        }
    }
    out
}

fn append_recovery(phase: Option<&str>, items: &[String]) -> RecoveryCall {
    RecoveryCall::Append {
        phase: phase.map(str::to_owned),
        items: items.to_vec(),
    }
}

fn task_as_list_refusal(task_texts: Vec<String>, phase: Option<&str>) -> TodoDecision {
    let recovery = append_recovery(phase, &task_texts);
    refuse_decision(
        "\"init\" with only \"task\" needs a list with no open task; open tasks remain. Pass a non-empty \"list\" or \"items\" to replace the list, or append the task.",
        vec![recovery, RecoveryCall::View],
    )
}

pub fn interpret_init(
    read: &TodoCallRead,
    current: &[TodoPhase],
    notes: &mut Vec<String>,
) -> TodoDecision {
    if let TodoReadField::Invalid { reason } = &read.list {
        return refuse_decision(reason.clone(), vec![RecoveryCall::View]);
    }
    if let Some(issue) = &read.alias_issue {
        return refuse_decision(format!("\"init\" got {issue}"), vec![RecoveryCall::View]);
    }
    if let Some(alias) = &read.alias
        && alias.name == AliasName::Append
        && field_has_data(&alias.value)
    {
        return refuse_decision(
            "\"op\" is init but the \"append\" items alias was supplied; use one shape.",
            vec![RecoveryCall::View],
        );
    }
    if !matches!(&read.list, TodoReadField::Phases { .. }) {
        if let TodoReadField::Invalid { reason } = &read.items {
            return refuse_decision(reason.clone(), vec![RecoveryCall::View]);
        }
        if let TodoReadField::Invalid { reason } = &read.task {
            return refuse_decision(reason.clone(), vec![RecoveryCall::View]);
        }
        if let Some(alias) = &read.alias
            && let TodoReadField::Invalid { reason } = &alias.value
        {
            return refuse_decision(reason.clone(), vec![RecoveryCall::View]);
        }
        if let Some(issue) = &read.phase_issue {
            return refuse_decision(issue.clone(), vec![RecoveryCall::View]);
        }
    }
    let list_phases = match &read.list {
        TodoReadField::Phases { phases, .. } => Some(phases),
        _ => None,
    };
    let items_phases = match &read.items {
        TodoReadField::Phases { phases, .. } => Some(phases),
        _ => None,
    };
    let alias_value = read.alias.as_ref().map(|alias| &alias.value);
    let alias_phases = match alias_value {
        Some(TodoReadField::Phases { phases, .. }) => Some(phases),
        _ => None,
    };
    let alias_texts = match alias_value {
        Some(TodoReadField::Texts { texts, .. }) => Some(texts),
        _ => None,
    };
    let items_texts = match &read.items {
        TodoReadField::Texts { texts, .. } => Some(texts),
        _ => None,
    };
    let task_texts = match &read.task {
        TodoReadField::Texts { texts, .. } => Some(texts),
        _ => None,
    };
    if let Some(list_phases) = list_phases {
        let mut extras: Vec<&str> = Vec::new();
        if field_has_data(&read.task) {
            extras.push("task");
        }
        if read.phase.is_some() {
            extras.push("phase");
        }
        if field_has_data(&read.items) {
            extras.push("items");
        }
        if let Some(alias) = &read.alias
            && field_has_data(&alias.value)
        {
            extras.push(alias.name.as_str());
        }
        if !extras.is_empty() {
            notes.push(format!(
                "**IGNORED STRAY {} ON init: USED \"list\". PASS \"list\" ONLY.**",
                extras.join(", ")
            ));
        }
        let phases = canonicalize_phases(list_phases, notes, "list");
        return run_decision(TodoCommand::Init { phases }, notes.clone());
    }
    if field_has_data(&read.items) && alias_value.is_some_and(field_has_data) {
        return refuse_decision(
            "\"init\" received tasks in both \"items\" and an items alias; use one.",
            vec![RecoveryCall::View],
        );
    }
    let phase_name = read
        .phase
        .clone()
        .unwrap_or_else(|| DEFAULT_INIT_PHASE.to_owned());
    if let Some(items_phases) = items_phases {
        if field_has_data(&read.task) {
            notes.push("**IGNORED STRAY task ON init: USED \"items\" PHASES.**".to_owned());
        }
        notes.push("**READ \"items\" PHASE RECORDS AS PHASES. PASS \"list\".**".to_owned());
        let phases = canonicalize_phases(items_phases, notes, "items");
        return run_decision(TodoCommand::Init { phases }, notes.clone());
    }
    if let Some(alias_phases) = alias_phases {
        let mut extras: Vec<&str> = Vec::new();
        if field_has_data(&read.task) {
            extras.push("task");
        }
        let alias_name = read
            .alias
            .as_ref()
            .map_or("alias", |alias| alias.name.as_str());
        if !extras.is_empty() {
            notes.push(format!(
                "**IGNORED STRAY {} ON init: USED \"{alias_name}\" ALIAS.**",
                extras.join(", ")
            ));
        }
        notes.push(format!(
            "**\"{alias_name}\" READ AS PHASES ALIAS. PASS \"list\".**"
        ));
        let phases = canonicalize_phases(alias_phases, notes, "alias");
        return run_decision(TodoCommand::Init { phases }, notes.clone());
    }
    let flat_source: Option<&str> = if items_texts.is_some() {
        Some("items")
    } else if alias_texts.is_some() {
        Some(
            read.alias
                .as_ref()
                .map_or("alias", |alias| alias.name.as_str()),
        )
    } else if task_texts.is_some() {
        Some("task")
    } else {
        None
    };
    let Some(flat_source) = flat_source else {
        if matches!(&read.list, TodoReadField::Empty) {
            if let Some(field) = taskless_field(read) {
                return refuse_decision(
                    format!(
                        "init got a \"{field}\" without tasks beside an empty \"list\"; nothing was changed. Pass at least one task, or send an empty \"list\" alone to clear the list."
                    ),
                    vec![RecoveryCall::View],
                );
            }
            return run_decision(TodoCommand::Init { phases: Vec::new() }, notes.clone());
        }
        if matches!(&read.list, TodoReadField::Taskless) {
            return refuse_decision(
                "\"list\" has no tasks. Pass at least one task in \"items\" or put tasks in \"list\".",
                vec![RecoveryCall::View],
            );
        }
        if read.phase.is_some() {
            return refuse_decision(
                "\"init\" got only \"phase\"; pass a non-empty \"list\" or tasks in \"items\"/\"task\".",
                vec![RecoveryCall::View],
            );
        }
        return refuse_decision(
            "init needs a non-empty \"list\" or at least one task in \"items\" or \"task\".",
            vec![RecoveryCall::View],
        );
    };
    let flat_texts: Vec<String> = items_texts
        .or(alias_texts)
        .or(task_texts)
        .cloned()
        .unwrap_or_default();
    if matches!(&read.list, TodoReadField::Empty) {
        notes.push("**IGNORED EMPTY \"list\" PAD.**".to_owned());
    }
    if items_texts.is_none() && alias_texts.is_some() {
        notes.push(format!(
            "**\"{flat_source}\" READ AS ITEMS ALIAS. PASS \"items\".**"
        ));
    }
    if flat_source != "task" && task_texts.is_some() {
        notes.push(format!(
            "**IGNORED STRAY task ON init: USED \"{flat_source}\". PASS \"{flat_source}\" ONLY.**"
        ));
    }
    if flat_source == "task" {
        if has_open_task(current) {
            return task_as_list_refusal(
                task_texts.cloned().unwrap_or_default(),
                read.phase.as_deref(),
            );
        }
        notes.push("**\"task\" READ AS LIST. PASS \"list\".**".to_owned());
    }
    let entries = [TodoPhaseSpec {
        phase: phase_name,
        items: flat_texts,
    }];
    let phases = canonicalize_phases(&entries, notes, "init");
    run_decision(TodoCommand::Init { phases }, notes.clone())
}

pub fn interpret_append(
    read: &TodoCallRead,
    current: &[TodoPhase],
    notes: &mut Vec<String>,
) -> TodoDecision {
    if let Some(issue) = &read.alias_issue {
        return refuse_decision(format!("\"append\" got {issue}"), vec![RecoveryCall::View]);
    }
    if let TodoReadField::Invalid { reason } = &read.list {
        return refuse_decision(reason.clone(), vec![RecoveryCall::View]);
    }
    if let TodoReadField::Invalid { reason } = &read.items {
        return refuse_decision(reason.clone(), vec![RecoveryCall::View]);
    }
    if let TodoReadField::Invalid { reason } = &read.task {
        return refuse_decision(reason.clone(), vec![RecoveryCall::View]);
    }
    if let Some(alias) = &read.alias
        && let TodoReadField::Invalid { reason } = &alias.value
    {
        return refuse_decision(reason.clone(), vec![RecoveryCall::View]);
    }
    if let Some(alias) = &read.alias
        && alias.name == AliasName::Init
        && field_has_data(&alias.value)
    {
        return refuse_decision(
            "\"op\" is append but the \"init\" items alias was supplied; use one shape.",
            vec![RecoveryCall::View],
        );
    }
    if let Some(issue) = &read.phase_issue {
        return refuse_decision(issue.clone(), vec![RecoveryCall::View]);
    }
    let list_phases = match &read.list {
        TodoReadField::Phases { phases, .. } => Some(phases),
        _ => None,
    };
    let items_phases = match &read.items {
        TodoReadField::Phases { phases, .. } => Some(phases),
        _ => None,
    };
    let alias_phases = read.alias.as_ref().and_then(|alias| match &alias.value {
        TodoReadField::Phases { phases, .. } => Some(phases),
        _ => None,
    });
    let items_texts = match &read.items {
        TodoReadField::Texts { texts, .. } => Some(texts),
        _ => None,
    };
    let task_texts = match &read.task {
        TodoReadField::Texts { texts, .. } => Some(texts),
        _ => None,
    };
    let alias_texts = read.alias.as_ref().and_then(|alias| match &alias.value {
        TodoReadField::Texts { texts, .. } => Some(texts),
        _ => None,
    });
    let alias_name = read
        .alias
        .as_ref()
        .map_or("alias", |alias| alias.name.as_str());
    let phased_fields: Vec<(&str, &Vec<TodoPhaseSpec>)> = [
        ("list", list_phases),
        ("items", items_phases),
        (alias_name, alias_phases),
    ]
    .into_iter()
    .filter_map(|(name, phases)| Some((name, phases?)))
    .collect();
    if phased_fields.len() > 1 {
        let names: Vec<&str> = phased_fields.iter().map(|(name, _)| *name).collect();
        return refuse_decision(
            format!(
                "\"append\" received phases in {}; use one.",
                names.join(" and ")
            ),
            vec![RecoveryCall::View],
        );
    }
    if let Some(&(phased_name, phased)) = phased_fields.first() {
        let mut flat_carriers: Vec<&str> = Vec::new();
        if items_texts.is_some() {
            flat_carriers.push("items");
        }
        if task_texts.is_some() {
            flat_carriers.push("task");
        }
        if alias_texts.is_some() {
            flat_carriers.push(alias_name);
        }
        if !flat_carriers.is_empty() {
            return refuse_decision(
                format!(
                    "\"append\" got both a phased list and flat tasks from {}; use one shape.",
                    flat_carriers.join(", ")
                ),
                vec![RecoveryCall::View],
            );
        }
        if list_phases.is_some() {
            notes.push("**\"list\" READ AS PHASES FOR append. PASS \"items\".**".to_owned());
        } else if items_phases.is_some() {
            notes.push("**READ \"items\" PHASE RECORDS AS PHASES.**".to_owned());
        } else {
            notes.push(format!(
                "**\"{alias_name}\" READ AS PHASES ALIAS. PASS \"items\".**"
            ));
        }
        if read.phase.is_some() {
            notes.push(format!(
                "**IGNORED STRAY phase ON append: USED \"{phased_name}\". PASS \"{phased_name}\" ONLY.**"
            ));
        }
        let entries = collect_new_entry_items(phased, current);
        return run_decision(TodoCommand::Append { entries }, notes.clone());
    }
    if items_texts.is_some() && alias_texts.is_some() {
        return refuse_decision(
            "\"append\" received tasks in both \"items\" and an items alias; use one.",
            vec![RecoveryCall::View],
        );
    }
    let flat: Option<&Vec<String>> = if let Some(texts) = items_texts {
        Some(texts)
    } else if let Some(texts) = alias_texts {
        notes.push(format!(
            "**\"{alias_name}\" READ AS ITEMS ALIAS. PASS \"items\".**"
        ));
        Some(texts)
    } else if let Some(texts) = task_texts {
        notes.push("**\"task\" READ AS ITEMS. PASS \"items\".**".to_owned());
        Some(texts)
    } else {
        None
    };
    let flat_values: Vec<String> = flat.cloned().unwrap_or_default();
    if flat_values.is_empty() {
        let only_phase = if read.phase.is_some() {
            " (\"phase\" alone adds nothing)"
        } else {
            ""
        };
        return refuse_decision(
            format!(
                "append needs at least one task in \"items\", \"list\" or \"task\"; got none{only_phase}."
            ),
            vec![RecoveryCall::View],
        );
    }
    if task_texts.is_some() && (items_texts.is_some() || alias_texts.is_some()) {
        let used = if items_texts.is_some() {
            "items"
        } else {
            alias_name
        };
        notes.push(format!(
            "**IGNORED STRAY task ON append: USED \"{used}\". PASS \"{used}\" ONLY.**"
        ));
    }
    let phase_name = read
        .phase
        .clone()
        .unwrap_or_else(|| current_phase_name(current));
    let entries = collect_new_entry_items(
        &[TodoPhaseSpec {
            phase: phase_name,
            items: unique_preserving_order(&flat_values),
        }],
        current,
    );
    run_decision(TodoCommand::Append { entries }, notes.clone())
}
