//! senpi `todo-call-decode.ts`: argument-level decoding shared by the todo call resolver.
use crate::todo_types::TodoOperation;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

/// A phase with its task texts, as decoded from a call argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodoPhaseSpec {
    pub phase: String,
    pub items: Vec<String>,
}

/// Decoded task texts from one field, or why the field could not be read as texts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodedTexts {
    Texts {
        texts: Vec<String>,
        from_array: bool,
    },
    Absent,
    Invalid {
        reason: String,
    },
}

static MARKUP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"</?arg_(?:key|value)>")
        .unwrap_or_else(|error| panic!("invalid markup regex: {error}"))
});
static MARKUP_SPLIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:</?arg_(?:key|value)>)+")
        .unwrap_or_else(|error| panic!("invalid markup split regex: {error}"))
});

pub fn is_js_whitespace(c: char) -> bool {
    matches!(c,
        '\u{0009}'..='\u{000d}' | '\u{0020}' | '\u{00a0}' | '\u{1680}'
        | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}'
        | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

pub fn json_quote(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|error| panic!("quote JSON string literal: {error}"))
}

pub fn is_record(value: &Value) -> bool {
    value.is_object()
}

pub fn operation_name(operation: TodoOperation) -> &'static str {
    match operation {
        TodoOperation::Init => "init",
        TodoOperation::Start => "start",
        TodoOperation::Done => "done",
        TodoOperation::Rm => "rm",
        TodoOperation::Drop => "drop",
        TodoOperation::Append => "append",
        TodoOperation::View => "view",
    }
}

pub fn unique_notes(notes: Vec<String>) -> Vec<String> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    notes
        .into_iter()
        .filter(|note| seen.insert(note.clone()))
        .collect()
}

pub fn is_todo_operation(value: &str) -> Option<TodoOperation> {
    match value {
        "init" => Some(TodoOperation::Init),
        "start" => Some(TodoOperation::Start),
        "done" => Some(TodoOperation::Done),
        "rm" => Some(TodoOperation::Rm),
        "drop" => Some(TodoOperation::Drop),
        "append" => Some(TodoOperation::Append),
        "view" => Some(TodoOperation::View),
        _ => None,
    }
}

fn is_known_field(value: &str) -> bool {
    matches!(
        value,
        "op" | "list" | "task" | "phase" | "items" | "init" | "append"
    )
}

/// The first string field among `content`, `task`, `text` on a record entry.
fn task_field(record: &serde_json::Map<String, Value>) -> Option<&str> {
    for key in ["content", "task", "text"] {
        if let Some(value) = record.get(key).and_then(Value::as_str) {
            return Some(value);
        }
    }
    None
}

pub fn is_phase_record(value: &Value) -> bool {
    let Some(record) = value.as_object() else {
        return false;
    };
    if record.contains_key("items") {
        return true;
    }
    matches!(record.get("phase"), Some(Value::String(_))) && task_field(record).is_none()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskEntry {
    Ok { text: Option<String>, decoded: bool },
    Invalid,
}

pub fn decode_task_entry(entry: &Value) -> TaskEntry {
    if let Some(text) = entry.as_str() {
        if js_trim(text).is_empty() {
            return TaskEntry::Ok {
                text: None,
                decoded: false,
            };
        }
        return TaskEntry::Ok {
            text: Some(text.to_owned()),
            decoded: false,
        };
    }
    if let Some(record) = entry.as_object()
        && !is_phase_record(entry)
        && let Some(value) = task_field(record)
    {
        if js_trim(value).is_empty() {
            return TaskEntry::Ok {
                text: None,
                decoded: true,
            };
        }
        return TaskEntry::Ok {
            text: Some(value.to_owned()),
            decoded: true,
        };
    }
    TaskEntry::Invalid
}

/// Parses text that looks like JSON (an array, object or string literal); `None` when it is not JSON.
pub fn parse_json_text(text: &str) -> Option<Value> {
    let trimmed = js_trim(text);
    if !(trimmed.starts_with('[') || trimmed.starts_with('{') || trimmed.starts_with('"')) {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

fn strip_markup(text: &str) -> String {
    MARKUP_SPLIT.replace_all(text, "").into_owned()
}

fn decode_leaked_pair(key: &str, value: &Value, notes: &mut Vec<String>) -> Vec<(String, Value)> {
    let has_key_markup = MARKUP_RE.is_match(key);
    let has_value_markup = value.as_str().is_some_and(|text| MARKUP_RE.is_match(text));
    if !has_key_markup && !has_value_markup {
        return vec![(key.to_owned(), value.clone())];
    }
    notes.push("**DECODED LEAKED CALL MARKUP. PASS PLAIN JSON ARGUMENTS.**".to_owned());
    let decoded_key = if has_key_markup {
        let fragments: Vec<&str> = MARKUP_SPLIT
            .split(key)
            .filter(|fragment| !fragment.is_empty())
            .collect();
        fragments.last().copied().unwrap_or("").to_owned()
    } else {
        key.to_owned()
    };
    if let Some(value_text) = value.as_str()
        && has_value_markup
    {
        let fragments: Vec<&str> = MARKUP_SPLIT.split(value_text).collect();
        let head = js_trim(fragments.first().copied().unwrap_or(""));
        let rest = fragments
            .iter()
            .skip(1)
            .copied()
            .collect::<Vec<_>>()
            .join("");
        if !head.is_empty() && is_known_field(head) {
            let parsed = parse_json_text(&rest);
            let decoded_value = parsed.unwrap_or_else(|| Value::String(strip_markup(&rest)));
            return vec![(head.to_owned(), decoded_value)];
        }
        return vec![(
            strip_markup(&decoded_key),
            Value::String(strip_markup(value_text)),
        )];
    }
    vec![(decoded_key, value.clone())]
}

/// Reads the top-level arguments object into raw `(key, value)` entries, decoding leaked call
/// markup (for example an `init` value of `list</arg_key><arg_value>[...]`) into plain fields.
pub fn decode_argument_entries(
    raw_args: &Value,
    notes: &mut Vec<String>,
) -> Option<Vec<(String, Value)>> {
    let object = raw_args.as_object()?;
    let mut raw_entries: Vec<(String, Value)> = Vec::new();
    for (key, value) in object {
        raw_entries.extend(decode_leaked_pair(key, value, notes));
    }
    if let Some(op_index) = raw_entries.iter().position(|(key, _)| key == "op") {
        let op_value = raw_entries[op_index].1.clone();
        let parsed = op_value.as_str().and_then(parse_json_text);
        if parsed.as_ref().is_some_and(Value::is_object) {
            notes.push(
                "**DECODED JSON \"op\" INTO ARGUMENTS. PASS FIELDS AS PLAIN ARGUMENTS.**"
                    .to_owned(),
            );
            let mut merged = parsed
                .as_ref()
                .and_then(|value| decode_argument_entries(value, notes))
                .unwrap_or_default();
            for (key, value) in &raw_entries {
                if key != "op" {
                    merged.push((key.clone(), value.clone()));
                }
            }
            return Some(merged);
        }
        if let Some(Value::String(parsed_string)) = parsed {
            notes.push("**DECODED JSON \"op\" STRING. PASS op AS A PLAIN STRING.**".to_owned());
            raw_entries[op_index] = ("op".to_owned(), Value::String(parsed_string));
            return Some(raw_entries);
        }
    }
    Some(raw_entries)
}

fn decode_task_array(entries: &[Value], field: &str, notes: &mut Vec<String>) -> DecodedTexts {
    let mut texts: Vec<String> = Vec::new();
    let mut objects = 0usize;
    for entry in entries {
        match decode_task_entry(entry) {
            TaskEntry::Invalid => {
                return DecodedTexts::Invalid {
                    reason: format!("\"{field}\" holds a value that is not a task text."),
                };
            }
            TaskEntry::Ok { text, decoded } => {
                if decoded {
                    objects += 1;
                }
                if let Some(text) = text {
                    texts.push(text);
                }
            }
        }
    }
    if objects > 0 {
        notes.push(format!(
            "**DECODED {objects} \"{field}\" OBJECT ENTRIES AS TASK TEXT.**"
        ));
    }
    if texts.is_empty() {
        return DecodedTexts::Absent;
    }
    DecodedTexts::Texts {
        texts,
        from_array: true,
    }
}

pub fn decode_text_list(
    value: Option<&Value>,
    field: &str,
    notes: &mut Vec<String>,
) -> DecodedTexts {
    let Some(value) = value else {
        return DecodedTexts::Absent;
    };
    if value.is_null() {
        return DecodedTexts::Absent;
    }
    if let Some(text) = value.as_str() {
        if js_trim(text).is_empty() {
            return DecodedTexts::Absent;
        }
        if let Some(parsed) = parse_json_text(text)
            && let Some(array) = parsed.as_array()
        {
            notes.push(format!("**DECODED JSON \"{field}\" STRING AS AN ARRAY.**"));
            return match decode_task_array(array, field, notes) {
                DecodedTexts::Texts { texts, .. } => DecodedTexts::Texts {
                    texts,
                    from_array: false,
                },
                other => other,
            };
        }
        notes.push(format!("**DECODED \"{field}\" STRING AS ONE TASK.**"));
        return DecodedTexts::Texts {
            texts: vec![text.to_owned()],
            from_array: false,
        };
    }
    if let Some(array) = value.as_array() {
        return decode_task_array(array, field, notes);
    }
    if let Some(record) = value.as_object()
        && task_field(record).is_some()
    {
        return match decode_task_array(std::slice::from_ref(value), field, notes) {
            DecodedTexts::Texts { texts, .. } => DecodedTexts::Texts {
                texts,
                from_array: false,
            },
            other => other,
        };
    }
    DecodedTexts::Invalid {
        reason: format!("\"{field}\" must hold task texts."),
    }
}
