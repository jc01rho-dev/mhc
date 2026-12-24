//! Port of senpi `packages/coding-agent/src/core/compaction/chunks/chunk-schema.ts`.

use super::chunk_core::{SlotDecision, Slots, WorkInput};
use serde_json::Value;

const KEYS: [&str; 6] = ["goal", "decisions", "facts", "done", "todo", "forbidden"];
const MAX_ITEM_CHARS: usize = 2000;
const MAX_ITEMS: usize = 64;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ValidationResult {
    pub slots: Option<Slots>,
    pub errors: Vec<String>,
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn strings(value: Option<&Value>, name: &str, errors: &mut Vec<String>) -> Vec<String> {
    let Some(Value::Array(items)) = value else {
        errors.push(format!("{name} must be an array"));
        return Vec::new();
    };
    let mut result = Vec::new();
    for item in items {
        let Some(text) = item.as_str() else {
            errors.push(format!("{name} has invalid item"));
            continue;
        };
        if text.trim().is_empty() || utf16_len(text) > MAX_ITEM_CHARS {
            errors.push(format!("{name} has invalid item"));
        } else {
            result.push(text.to_owned());
        }
    }
    if result.len() > MAX_ITEMS {
        errors.push(format!("{name} has too many items"));
    }
    result
}

fn explicit_object_id(item: &Value) -> Option<String> {
    item.as_object()
        .and_then(|record| record.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn object_text(item: &Value) -> Option<String> {
    item.as_object()
        .and_then(|record| record.get("text"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn backtick_literals(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut literals = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'`' {
            index += 1;
            continue;
        }
        let Some(relative) = bytes[index + 1..].iter().position(|byte| *byte == b'`') else {
            break;
        };
        let end = index + 1 + relative;
        if end > index + 1 {
            literals.push(text[index..=end].to_owned());
            index = end + 1;
        } else {
            index += 1;
        }
    }
    literals
}

pub fn parse_chunk_answer(
    answer: &str,
    source_text: &str,
    seq: u64,
    known_todo_ids: &[String],
) -> ValidationResult {
    let inner;
    let mut text = answer.trim();
    if text.starts_with("```") {
        let lines: Vec<&str> = text.split('\n').collect();
        if lines.last().map(|line| line.trim()) != Some("```") {
            return ValidationResult {
                slots: None,
                errors: vec!["unclosed code fence".to_owned()],
            };
        }
        inner = if lines.len() > 1 {
            lines[1..lines.len() - 1].join("\n")
        } else {
            String::new()
        };
        text = inner.trim();
    }
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return ValidationResult {
            slots: None,
            errors: vec!["invalid JSON".to_owned()],
        };
    };
    let Some(object) = value.as_object() else {
        return ValidationResult {
            slots: None,
            errors: vec!["answer must be an object".to_owned()],
        };
    };
    let mut errors: Vec<String> = Vec::new();
    for key in object.keys() {
        if !KEYS.contains(&key.as_str()) {
            errors.push(format!("unknown key: {key}"));
        }
    }
    for key in KEYS {
        if !object.contains_key(key) {
            errors.push(format!("missing key: {key}"));
        }
    }
    let goal = strings(object.get("goal"), "goal", &mut errors);
    let facts = strings(object.get("facts"), "facts", &mut errors);

    let mut todo: Vec<WorkInput> = Vec::new();
    match object.get("todo") {
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                let explicit_id = if item.is_string() {
                    None
                } else {
                    explicit_object_id(item)
                };
                let text = match item {
                    Value::String(text) if !text.is_empty() => Some(text.clone()),
                    Value::String(_) => None,
                    _ => object_text(item),
                };
                let Some(text) = text.filter(|text| utf16_len(text) <= MAX_ITEM_CHARS) else {
                    errors.push("todo has invalid item".to_owned());
                    continue;
                };
                todo.push(WorkInput {
                    id: explicit_id.unwrap_or_else(|| format!("t{seq}.{}", index + 1)),
                    text: Some(text),
                });
            }
        }
        _ => errors.push("todo must be an array".to_owned()),
    }

    let forbidden = strings(object.get("forbidden"), "forbidden", &mut errors);

    let mut decisions: Vec<SlotDecision> = Vec::new();
    match object.get("decisions") {
        Some(Value::Array(items)) => {
            for item in items {
                let record = item.as_object();
                let key = record
                    .and_then(|record| record.get("key"))
                    .and_then(Value::as_str);
                let decision = record
                    .and_then(|record| record.get("decision"))
                    .and_then(Value::as_str)
                    .or_else(|| {
                        record
                            .and_then(|record| record.get("value"))
                            .and_then(Value::as_str)
                    });
                let (Some(key), Some(decision)) = (key, decision) else {
                    errors.push("decisions has invalid item".to_owned());
                    continue;
                };
                let why = record
                    .and_then(|record| record.get("why"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                decisions.push(SlotDecision {
                    key: key.to_owned(),
                    decision: Some(decision.to_owned()),
                    why,
                    value: None,
                });
            }
        }
        _ => errors.push("decisions must be an array".to_owned()),
    }

    let mut done: Vec<WorkInput> = Vec::new();
    match object.get("done") {
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                let explicit_id = if let Some(id) = item.as_str() {
                    Some(id.to_owned())
                } else {
                    explicit_object_id(item)
                };
                let text = object_text(item);
                let id = explicit_id
                    .clone()
                    .or_else(|| text.as_ref().map(|_| format!("t{seq}.{}", index + 1)));
                let Some(id) = id else {
                    errors.push("done has invalid item".to_owned());
                    continue;
                };
                if explicit_id.is_some()
                    && !known_todo_ids.is_empty()
                    && !known_todo_ids.contains(&id)
                {
                    errors.push(format!("unknown done id: {id}"));
                } else {
                    done.push(WorkInput { id, text });
                }
            }
        }
        _ => errors.push("done must be an array".to_owned()),
    }

    for fact in &facts {
        for literal in backtick_literals(fact) {
            let inner = &literal[1..literal.len() - 1];
            if !source_text.contains(inner) {
                errors.push(format!("fact lacks provenance: {literal}"));
            }
        }
    }
    for constraint in &forbidden {
        if !source_text.contains(constraint.as_str()) {
            errors.push("forbidden lacks provenance".to_owned());
        }
    }

    if !errors.is_empty() {
        return ValidationResult {
            slots: None,
            errors,
        };
    }
    ValidationResult {
        slots: Some(Slots {
            goal,
            decisions,
            facts,
            done,
            todo,
            forbidden,
            opaque: Vec::new(),
        }),
        errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_provenance_and_rejects_unknown_done_ids() {
        let answer = json!({
            "goal": [],
            "decisions": [],
            "facts": ["`ERR_X`"],
            "done": [{"id": "missing"}],
            "todo": [],
            "forbidden": []
        })
        .to_string();
        let result = parse_chunk_answer(&answer, "ERR_X", 1, &["known".to_owned()]);
        assert!(result.slots.is_none());
        assert!(
            result
                .errors
                .iter()
                .any(|error| error.contains("unknown done id"))
        );
    }

    #[test]
    fn rejects_facts_and_constraints_without_source_provenance() {
        let answer = json!({
            "goal": [],
            "decisions": [],
            "facts": ["the error was `ERR_X`"],
            "done": [],
            "todo": [],
            "forbidden": ["do not push"]
        })
        .to_string();
        let result = parse_chunk_answer(&answer, "nothing relevant", 1, &[]);
        assert!(result.slots.is_none());
        assert!(
            result
                .errors
                .contains(&"fact lacks provenance: `ERR_X`".to_owned())
        );
        assert!(
            result
                .errors
                .contains(&"forbidden lacks provenance".to_owned())
        );
    }

    #[test]
    fn accepts_valid_json_and_assigns_todo_ids() {
        let answer = json!({
            "goal": ["finish the port"],
            "decisions": [{"key": "mode", "decision": "append-only", "why": "bounded"}],
            "facts": ["saw `ERR_X`"],
            "done": ["t1.1"],
            "todo": ["write tests", {"text": "ship"}],
            "forbidden": []
        })
        .to_string();
        let result = parse_chunk_answer(&answer, "ERR_X do not push", 2, &["t1.1".to_owned()]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let slots = result.slots.expect("slots");
        assert_eq!(slots.goal, vec!["finish the port"]);
        assert_eq!(slots.todo.len(), 2);
        assert_eq!(slots.todo[0].id, "t2.1");
        assert_eq!(slots.todo[0].text.as_deref(), Some("write tests"));
        assert_eq!(slots.todo[1].id, "t2.2");
        assert_eq!(slots.done[0].id, "t1.1");
    }

    #[test]
    fn strips_a_closed_code_fence_and_rejects_an_unclosed_one() {
        let fenced = format!(
            "```json\n{}\n```",
            json!({
                "goal": [], "decisions": [], "facts": [], "done": [], "todo": [], "forbidden": []
            })
        );
        let valid = parse_chunk_answer(&fenced, "", 1, &[]);
        assert!(valid.slots.is_some(), "{:?}", valid.errors);
        let unclosed = parse_chunk_answer("```json\n{}", "", 1, &[]);
        assert_eq!(unclosed.errors, vec!["unclosed code fence".to_owned()]);
    }

    #[test]
    fn reports_unknown_and_missing_keys_before_slot_errors() {
        let result = parse_chunk_answer("{\"goal\":[]}", "", 1, &[]);
        assert!(result.errors.contains(&"missing key: decisions".to_owned()));
        assert!(
            !result
                .errors
                .iter()
                .any(|error| error.starts_with("unknown key"))
        );
        let extra = parse_chunk_answer(
            "{\"goal\":[],\"decisions\":[],\"facts\":[],\"done\":[],\"todo\":[],\"forbidden\":[],\"extra\":true}",
            "",
            1,
            &[],
        );
        assert!(extra.errors.contains(&"unknown key: extra".to_owned()));
        let invalid = parse_chunk_answer("not json", "", 1, &[]);
        assert_eq!(invalid.errors, vec!["invalid JSON".to_owned()]);
        let not_object = parse_chunk_answer("[]", "", 1, &[]);
        assert_eq!(
            not_object.errors,
            vec!["answer must be an object".to_owned()]
        );
    }

    #[test]
    fn empty_todo_text_is_invalid_and_done_text_gets_an_id() {
        let todo = json!({
            "goal": [], "decisions": [], "facts": [],
            "done": [], "todo": [{"text": ""}, {"id": "only-id"}], "forbidden": []
        })
        .to_string();
        let result = parse_chunk_answer(&todo, "", 1, &[]);
        assert_eq!(
            result
                .errors
                .iter()
                .filter(|error| *error == "todo has invalid item")
                .count(),
            2
        );
        let done = json!({
            "goal": [], "decisions": [], "facts": [],
            "done": [{"text": "oops"}], "todo": [], "forbidden": []
        })
        .to_string();
        let result = parse_chunk_answer(&done, "", 4, &[]);
        assert!(result.slots.is_some());
        assert_eq!(result.slots.expect("slots").done[0].id, "t4.1");
    }

    #[test]
    fn backtick_literals_match_the_global_pattern() {
        assert_eq!(
            backtick_literals("a `b` c `d`"),
            vec!["`b`".to_owned(), "`d`".to_owned()]
        );
        assert!(backtick_literals("``x`").contains(&"`x`".to_owned()));
        assert!(backtick_literals("no ticks").is_empty());
    }
}
