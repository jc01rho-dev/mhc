//! senpi `todo-call-decode-phases.ts`: decodes a phased list argument and its wrappers.
use crate::todo_call_decode::{
    TaskEntry, TodoPhaseSpec, decode_task_entry, is_phase_record, js_trim, json_quote,
    parse_json_text,
};
use crate::todo_types::DEFAULT_INIT_PHASE;
use serde_json::{Map, Value};
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodedPhaseList {
    Empty,
    Taskless,
    Phases {
        phases: Vec<TodoPhaseSpec>,
        texts: Vec<String>,
    },
    Invalid {
        reason: String,
    },
}

/// Decodes a phased list (`list`, or phase records in `items` and the aliases): JSON text, wrapper
/// arrays and `{ list }` objects, nested phases promoted to the top, phase-less tasks named by default.
pub fn decode_phase_list(value: &Value, field: &str, notes: &mut Vec<String>) -> DecodedPhaseList {
    let mut current = if let Some(text) = value.as_str() {
        if js_trim(text).is_empty() {
            return DecodedPhaseList::Empty;
        }
        let Some(parsed) = parse_json_text(text) else {
            return DecodedPhaseList::Invalid {
                reason: format!("\"{field}\" is a string that is not JSON."),
            };
        };
        notes.push(format!("**DECODED JSON \"{field}\" STRING.**"));
        parsed
    } else {
        value.clone()
    };
    let mut wrapped = false;
    for _ in 0..3 {
        let flattened = current.as_array().and_then(|array| {
            if array.is_empty() || !array.iter().all(Value::is_array) {
                return None;
            }
            Some(
                array
                    .iter()
                    .filter_map(Value::as_array)
                    .flatten()
                    .cloned()
                    .collect(),
            )
        });
        if let Some(flat) = flattened {
            current = Value::Array(flat);
            wrapped = true;
            notes.push(format!("**DECODED WRAPPED \"{field}\" ARRAY.**"));
            continue;
        }
        let wrapper = current
            .as_object()
            .filter(|record| record.len() == 1 && record.contains_key("list"))
            .and_then(|record| record.get("list"))
            .cloned();
        if let Some(inner) = wrapper {
            current = inner;
            wrapped = true;
            notes.push(format!("**DECODED \"{field}\" OBJECT WRAPPER.**"));
            continue;
        }
        break;
    }
    let Some(array) = current.as_array() else {
        return DecodedPhaseList::Invalid {
            reason: format!("\"{field}\" must be an array of phases."),
        };
    };
    if array.is_empty() {
        if wrapped {
            return DecodedPhaseList::Invalid {
                reason: format!("\"{field}\" wrapper holds an empty list."),
            };
        }
        return DecodedPhaseList::Empty;
    }
    decode_phase_entries(array, field, notes)
}

struct PendingPhase {
    phase: Option<String>,
    items: Vec<String>,
}

fn phase_label(entry: &Map<String, Value>) -> String {
    match entry.get("phase") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

fn decode_phase_entries(input: &[Value], field: &str, notes: &mut Vec<String>) -> DecodedPhaseList {
    let mut used_names: HashSet<String> = HashSet::new();
    for entry in input {
        if is_phase_record(entry)
            && let Some(Value::String(phase)) = entry.get("phase")
            && !js_trim(phase).is_empty()
        {
            used_names.insert(phase.clone());
        }
    }
    let beside_phases = input.iter().any(is_phase_record);
    let mut pending: Vec<PendingPhase> = Vec::new();
    let mut strays = 0usize;
    let mut synthetic: Option<usize> = None;
    let mut dropped = 0usize;
    let mut named = 0usize;
    let mut objects = 0usize;
    let mut promoted = 0usize;
    let mut mixed = false;
    let mut queue: Vec<Value> = input.to_vec();
    let mut index = 0usize;
    while index < queue.len() {
        let entry = queue[index].clone();
        index += 1;
        if !is_phase_record(&entry) {
            match decode_task_entry(&entry) {
                TaskEntry::Invalid => {
                    return DecodedPhaseList::Invalid {
                        reason: format!(
                            "\"{field}\" holds an entry that is neither a phase nor a task."
                        ),
                    };
                }
                TaskEntry::Ok { text, decoded } => {
                    if beside_phases {
                        if text.is_some() {
                            strays += 1;
                        }
                        continue;
                    }
                    if decoded {
                        objects += 1;
                    }
                    if let Some(text) = text {
                        if synthetic.is_none() {
                            pending.push(PendingPhase {
                                phase: None,
                                items: Vec::new(),
                            });
                            synthetic = Some(pending.len() - 1);
                        }
                        if let Some(position) = synthetic {
                            pending[position].items.push(text);
                        }
                    }
                    continue;
                }
            }
        }
        let Some(record) = entry.as_object() else {
            continue;
        };
        let raw_phase = record
            .get("phase")
            .and_then(Value::as_str)
            .filter(|phase| !js_trim(phase).is_empty())
            .map(str::to_owned);
        let raw_items: Value = match record.get("items") {
            None => Value::Array(Vec::new()),
            Some(Value::String(text)) => match parse_json_text(text) {
                Some(parsed) if parsed.is_array() => {
                    notes.push(format!("**DECODED JSON \"{field}\" PHASE ITEMS.**"));
                    parsed
                }
                _ => {
                    return DecodedPhaseList::Invalid {
                        reason: format!(
                            "\"{field}\" phase \"{}\" has unreadable items.",
                            phase_label(record)
                        ),
                    };
                }
            },
            Some(other) => other.clone(),
        };
        let Some(raw_array) = raw_items.as_array() else {
            return DecodedPhaseList::Invalid {
                reason: format!(
                    "\"{field}\" phase \"{}\" has items that are not an array.",
                    phase_label(record)
                ),
            };
        };
        let nested: Vec<Value> = raw_array
            .iter()
            .filter(|item| is_phase_record(*item))
            .cloned()
            .collect();
        if !nested.is_empty() {
            if nested.len() == raw_array.len() {
                promoted += nested.len();
                let tail = queue.split_off(index);
                queue.extend(nested);
                queue.extend(tail);
                continue;
            }
            mixed = true;
            continue;
        }
        let mut items: Vec<String> = Vec::new();
        for item in raw_array {
            match decode_task_entry(item) {
                TaskEntry::Invalid => {
                    return DecodedPhaseList::Invalid {
                        reason: format!(
                            "\"{field}\" phase \"{}\" holds an item that is not a task text.",
                            phase_label(record)
                        ),
                    };
                }
                TaskEntry::Ok { text, decoded } => {
                    if decoded {
                        objects += 1;
                    }
                    if let Some(text) = text {
                        items.push(text);
                    }
                }
            }
        }
        if items.is_empty() {
            dropped += 1;
            continue;
        }
        pending.push(PendingPhase {
            phase: raw_phase,
            items,
        });
    }
    if mixed {
        return DecodedPhaseList::Invalid {
            reason: format!("\"{field}\" mixes task texts with nested phase entries in one phase."),
        };
    }
    let mut phases: Vec<TodoPhaseSpec> = Vec::new();
    for pending_entry in pending {
        if pending_entry.items.is_empty() {
            continue;
        }
        let phase = match pending_entry.phase {
            Some(name) => name,
            None => {
                let generated = next_default_name(&used_names);
                used_names.insert(generated.clone());
                named += 1;
                generated
            }
        };
        phases.push(TodoPhaseSpec {
            phase,
            items: pending_entry.items,
        });
    }
    if promoted > 0 {
        notes.push(format!(
            "**DECODED {promoted} NESTED \"{field}\" PHASES TO TOP LEVEL.**"
        ));
    }
    if objects > 0 {
        notes.push(format!(
            "**DECODED {objects} \"{field}\" OBJECT ENTRIES AS TASK TEXT.**"
        ));
    }
    if strays > 0 {
        notes.push(format!(
            "**IGNORED {strays} STRAY \"{field}\" {} BESIDE PHASES. PUT TASKS IN A PHASE'S items.**",
            if strays == 1 { "ENTRY" } else { "ENTRIES" }
        ));
    }
    if dropped > 0 {
        notes.push(format!(
            "**DROPPED {dropped} EMPTY \"{field}\" {}.**",
            if dropped == 1 { "PHASE" } else { "PHASES" }
        ));
    }
    if named > 0 {
        notes.push(format!(
            "**NAMED {named} \"{field}\" {} WITHOUT phase: {}. PASS phase.**",
            if named == 1 { "ENTRY" } else { "ENTRIES" },
            json_quote(DEFAULT_INIT_PHASE)
        ));
    }
    if phases.is_empty() {
        return DecodedPhaseList::Taskless;
    }
    let texts: Vec<String> = phases
        .iter()
        .flat_map(|phase| phase.items.iter().cloned())
        .collect();
    DecodedPhaseList::Phases { phases, texts }
}

fn next_default_name(used: &HashSet<String>) -> String {
    let mut counter = 1usize;
    let mut name = DEFAULT_INIT_PHASE.to_owned();
    while used.contains(&name) {
        counter += 1;
        name = format!("{DEFAULT_INIT_PHASE} {counter}");
    }
    name
}
