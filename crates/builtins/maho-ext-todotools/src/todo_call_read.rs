//! senpi `todo-call-read.ts`: reads raw todo arguments into per-field kinds without repairing them.
use crate::todo_call_decode::{
    DecodedTexts, TodoPhaseSpec, decode_argument_entries, decode_text_list, is_phase_record,
    js_trim, json_quote, operation_name, parse_json_text, unique_notes,
};
use crate::todo_call_decode_phases::{DecodedPhaseList, decode_phase_list};
use crate::todo_types::TodoOperation;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TodoReadField {
    Absent,
    Empty,
    Taskless,
    Texts {
        texts: Vec<String>,
        from_array: bool,
    },
    Phases {
        phases: Vec<TodoPhaseSpec>,
        texts: Vec<String>,
    },
    Invalid {
        reason: String,
    },
}

pub fn texts_of_field(field: &TodoReadField) -> Vec<String> {
    match field {
        TodoReadField::Texts { texts, .. } | TodoReadField::Phases { texts, .. } => texts.clone(),
        _ => Vec::new(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AliasName {
    Init,
    Append,
}

impl AliasName {
    pub fn as_str(self) -> &'static str {
        match self {
            AliasName::Init => "init",
            AliasName::Append => "append",
        }
    }
    pub fn operation(self) -> TodoOperation {
        match self {
            AliasName::Init => TodoOperation::Init,
            AliasName::Append => TodoOperation::Append,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodoReadAlias {
    pub name: AliasName,
    pub value: TodoReadField,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodoCallRead {
    pub argument_issue: Option<String>,
    pub op: Option<TodoOperation>,
    pub op_issue: Option<String>,
    pub phase: Option<String>,
    pub phase_issue: Option<String>,
    /// `task` was sent as a blank string (so it reads as absent).
    pub blank_task: bool,
    /// `phase` was sent as a blank string (so it reads as absent).
    pub blank_phase: bool,
    /// The first of `items`, `list`, `init`, `append` sent with nothing but blanks (so it reads as absent).
    pub blank_field: Option<&'static str>,
    pub task: TodoReadField,
    pub items: TodoReadField,
    pub list: TodoReadField,
    pub alias: Option<TodoReadAlias>,
    pub alias_issue: Option<String>,
    pub notes: Vec<String>,
}

fn from_list_decode(decoded: DecodedPhaseList) -> TodoReadField {
    match decoded {
        DecodedPhaseList::Empty => TodoReadField::Empty,
        DecodedPhaseList::Taskless => TodoReadField::Taskless,
        DecodedPhaseList::Phases { phases, texts } => TodoReadField::Phases { phases, texts },
        DecodedPhaseList::Invalid { reason } => TodoReadField::Invalid { reason },
    }
}

fn read_task_field(value: Option<&Value>, notes: &mut Vec<String>) -> TodoReadField {
    let Some(value) = value else {
        return TodoReadField::Absent;
    };
    if value.is_null() {
        return TodoReadField::Absent;
    }
    if let Some(text) = value.as_str() {
        return if js_trim(text).is_empty() {
            TodoReadField::Absent
        } else {
            TodoReadField::Texts {
                texts: vec![text.to_owned()],
                from_array: false,
            }
        };
    }
    if value.is_array() {
        return match decode_text_list(Some(value), "task", notes) {
            DecodedTexts::Texts { texts, .. } => TodoReadField::Texts {
                texts,
                from_array: true,
            },
            DecodedTexts::Absent => TodoReadField::Absent,
            DecodedTexts::Invalid { reason } => TodoReadField::Invalid { reason },
        };
    }
    if value.is_object() {
        let single = Value::Array(vec![value.clone()]);
        return match decode_text_list(Some(&single), "task", notes) {
            DecodedTexts::Texts { texts, .. } => TodoReadField::Texts {
                texts,
                from_array: false,
            },
            DecodedTexts::Absent => TodoReadField::Absent,
            DecodedTexts::Invalid { reason } => TodoReadField::Invalid { reason },
        };
    }
    TodoReadField::Invalid {
        reason: "\"task\" must hold task text or a list of task texts.".to_owned(),
    }
}

fn read_phased_field(value: Option<&Value>, field: &str, notes: &mut Vec<String>) -> TodoReadField {
    let Some(value) = value else {
        return TodoReadField::Absent;
    };
    if value.is_null() {
        return TodoReadField::Absent;
    }
    if let Some(text) = value.as_str()
        && js_trim(text).is_empty()
    {
        return TodoReadField::Absent;
    }
    // The parsed text only tells the shape: the decoders read the field as sent, and note what they decoded.
    let candidate = value
        .as_str()
        .and_then(parse_json_text)
        .unwrap_or_else(|| value.clone());
    if let Some(array) = candidate.as_array()
        && array.iter().any(is_phase_record)
    {
        if !array.iter().all(is_phase_record) {
            return TodoReadField::Invalid {
                reason: format!("\"{field}\" mixes task texts with phase entries."),
            };
        }
        return from_list_decode(decode_phase_list(value, field, notes));
    }
    if candidate.is_object() {
        if is_phase_record(&candidate) {
            if value.is_string() {
                notes.push(format!("**DECODED JSON \"{field}\" STRING.**"));
            }
            let single = Value::Array(vec![candidate.clone()]);
            return from_list_decode(decode_phase_list(&single, field, notes));
        }
        if let Some(record) = candidate.as_object()
            && record.len() == 1
            && record.contains_key("list")
        {
            return from_list_decode(decode_phase_list(value, field, notes));
        }
    }
    match decode_text_list(Some(value), field, notes) {
        DecodedTexts::Texts { texts, .. } => TodoReadField::Texts {
            texts,
            from_array: candidate.is_array(),
        },
        DecodedTexts::Absent => TodoReadField::Absent,
        DecodedTexts::Invalid { reason } => TodoReadField::Invalid { reason },
    }
}

fn read_list_field(value: Option<&Value>, notes: &mut Vec<String>) -> TodoReadField {
    let Some(value) = value else {
        return TodoReadField::Absent;
    };
    if value.is_null() {
        return TodoReadField::Absent;
    }
    if let Some(text) = value.as_str()
        && js_trim(text).is_empty()
    {
        return TodoReadField::Absent;
    }
    from_list_decode(decode_phase_list(value, "list", notes))
}

fn read_alias_value(value: Option<&Value>, name: &str, notes: &mut Vec<String>) -> TodoReadField {
    let field = read_phased_field(value, name, notes);
    if matches!(&field, TodoReadField::Empty) {
        TodoReadField::Absent
    } else {
        field
    }
}

fn read_raw<'a>(entries: &'a [(String, Value)], name: &str) -> Option<&'a Value> {
    entries
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

fn strip_non_alnum_edges(value: &str) -> &str {
    value.trim_matches(|c: char| !c.is_ascii_alphanumeric())
}

fn is_blank_string(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| js_trim(text).is_empty())
}

/// A target field sent with nothing but blanks: a blank string, or entries that hold no task text, so it reads as
/// absent. An empty array is serializer padding, not a blank.
fn is_blank_target(value: Option<&Value>, field: &TodoReadField) -> bool {
    matches!(field, TodoReadField::Absent)
        && match value {
            Some(Value::String(_) | Value::Object(_)) => true,
            Some(Value::Array(entries)) => !entries.is_empty(),
            _ => false,
        }
}

pub fn read_todo_call(raw_args: &Value) -> TodoCallRead {
    let mut notes: Vec<String> = Vec::new();
    let Some(entries) = decode_argument_entries(raw_args, &mut notes) else {
        return TodoCallRead {
            argument_issue: Some("todo arguments must be a JSON object.".to_owned()),
            op: None,
            op_issue: None,
            phase: None,
            phase_issue: None,
            blank_task: false,
            blank_phase: false,
            blank_field: None,
            task: TodoReadField::Absent,
            items: TodoReadField::Absent,
            list: TodoReadField::Absent,
            alias: None,
            alias_issue: None,
            notes: unique_notes(notes),
        };
    };
    let mut op: Option<TodoOperation> = None;
    let mut op_issue: Option<String> = None;
    let mut punct_candidate: Option<TodoOperation> = None;
    let raw_op_value = read_raw(&entries, "op");
    if let Some(raw_op) = raw_op_value.filter(|value| !value.is_null()) {
        match raw_op.as_str() {
            Some(raw_text) if !js_trim(raw_text).is_empty() => {
                if let Some(operation) = crate::todo_call_decode::is_todo_operation(raw_text) {
                    op = Some(operation);
                } else {
                    let stripped = strip_non_alnum_edges(raw_text);
                    if let Some(operation) = crate::todo_call_decode::is_todo_operation(stripped) {
                        punct_candidate = Some(operation);
                    } else {
                        op_issue = Some(format!(
                            "Invalid \"op\" {}: use init, start, done, rm, drop, append or view.",
                            json_quote(raw_text)
                        ));
                    }
                }
            }
            Some(_) => {}
            None => {
                op_issue = Some(
                    "\"op\" must be one of init, start, done, rm, drop, append, view.".to_owned(),
                );
            }
        }
    }
    let mut phase: Option<String> = None;
    let mut phase_issue: Option<String> = None;
    let raw_phase_value = read_raw(&entries, "phase");
    if let Some(raw_phase) = raw_phase_value.filter(|value| !value.is_null()) {
        match raw_phase.as_str() {
            Some(text) if !js_trim(text).is_empty() => {
                phase = Some(text.to_owned());
            }
            Some(_) => {}
            None => {
                phase_issue = Some("\"phase\" must be a string.".to_owned());
            }
        }
    }
    let raw_task_value = read_raw(&entries, "task");
    let task = read_task_field(raw_task_value, &mut notes);
    let items = read_phased_field(read_raw(&entries, "items"), "items", &mut notes);
    let list = read_list_field(read_raw(&entries, "list"), &mut notes);
    let init_alias = read_alias_value(read_raw(&entries, "init"), "init", &mut notes);
    let append_alias = read_alias_value(read_raw(&entries, "append"), "append", &mut notes);
    let blank_field = [
        ("items", &items),
        ("list", &list),
        ("init", &init_alias),
        ("append", &append_alias),
    ]
    .into_iter()
    .find(|(name, field)| is_blank_target(read_raw(&entries, name), field))
    .map(|(name, _)| name);
    if let Some(candidate) = punct_candidate
        && op_issue.is_none()
    {
        let carries_target = phase.is_some()
            || !texts_of_field(&task).is_empty()
            || !texts_of_field(&items).is_empty()
            || !texts_of_field(&list).is_empty()
            || !texts_of_field(&init_alias).is_empty()
            || !texts_of_field(&append_alias).is_empty();
        let needs_target = matches!(
            candidate,
            TodoOperation::Rm | TodoOperation::Done | TodoOperation::Drop | TodoOperation::Start
        );
        if !needs_target || carries_target {
            op = Some(candidate);
            let raw_op_text = raw_op_value.and_then(Value::as_str).unwrap_or_default();
            notes.push(format!(
                "**DECODED \"op\" {} AS {}.**",
                json_quote(raw_op_text),
                operation_name(candidate)
            ));
        } else {
            let raw_op_text = raw_op_value.and_then(Value::as_str).unwrap_or_default();
            op_issue = Some(format!(
                "Invalid \"op\" {}: use init, start, done, rm, drop, append or view.",
                json_quote(raw_op_text)
            ));
        }
    }
    let mut alias: Option<TodoReadAlias> = None;
    let mut alias_issue: Option<String> = None;
    let has_init_alias = !matches!(&init_alias, TodoReadField::Absent | TodoReadField::Empty);
    let has_append_alias = !matches!(&append_alias, TodoReadField::Absent | TodoReadField::Empty);
    if has_init_alias && has_append_alias {
        alias_issue =
            Some("both \"init\" and \"append\" were supplied as items aliases.".to_owned());
    } else if has_init_alias {
        alias = Some(TodoReadAlias {
            name: AliasName::Init,
            value: init_alias,
        });
    } else if has_append_alias {
        alias = Some(TodoReadAlias {
            name: AliasName::Append,
            value: append_alias,
        });
    }
    TodoCallRead {
        argument_issue: None,
        op,
        op_issue,
        phase,
        phase_issue,
        blank_task: is_blank_target(raw_task_value, &task),
        blank_phase: is_blank_string(raw_phase_value),
        blank_field,
        task,
        items,
        list,
        alias,
        alias_issue,
        notes: unique_notes(notes),
    }
}
