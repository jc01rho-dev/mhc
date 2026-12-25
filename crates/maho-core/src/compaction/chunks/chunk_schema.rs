//! Port of senpi `packages/coding-agent/src/core/compaction/chunks/chunk-schema.ts`.

use super::chunk_core::{SlotDecision, Slots, WorkInput};
use serde_json::Value;

/// The instruction whose answer [`parse_chunk_answer`] validates, shared by the core and builtin-extension routes.
pub const APPEND_ONLY_COMPACTION_PROMPT: &str = r###"[USER]
[INTERNAL APPEND-ONLY COMPACTION INSTRUCTION: NOT CONVERSATION HISTORY]
Summarize only the messages in this request. Earlier summary chunks are already sealed and are not included.
Return exactly one JSON object with these keys and no others:
{"goal":["string"],"decisions":[{"key":"topic","decision":"choice","why":"reason"}],"facts":["verbatim fact with literals in backticks"],"done":[{"id":"todo-id"}],"todo":["open work"],"forbidden":["verbatim user constraint"]}
Rules:
- Preserve exact paths, identifiers, errors, hashes, and user constraints from the messages.
- Facts must quote every literal in backticks exactly as it appears in the messages.
- Use only todo ids supplied in the messages; code assigns ids when absent.
- Do not include markdown fences or explanatory text."###;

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

fn valid_text(text: &str) -> bool {
    !text.trim().is_empty() && utf16_len(text) <= MAX_ITEM_CHARS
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
        if valid_text(text) {
            result.push(text.to_owned());
        } else {
            errors.push(format!("{name} has invalid item"));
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
        .filter(|id| valid_text(id))
        .map(str::to_owned)
}

fn object_text(item: &Value) -> Option<String> {
    item.as_object()
        .and_then(|record| record.get("text"))
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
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
                    Value::String(text) => Some(text.clone()),
                    _ => object_text(item),
                };
                let Some(text) = text.filter(|text| valid_text(text)) else {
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
                    .filter(|why| !why.trim().is_empty());
                if !valid_text(key)
                    || !valid_text(decision)
                    || why.is_some_and(|why| !valid_text(why))
                {
                    errors.push("decisions has invalid item".to_owned());
                    continue;
                }
                decisions.push(SlotDecision {
                    key: key.to_owned(),
                    decision: Some(decision.to_owned()),
                    why: why.map(str::to_owned),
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
                // `d`, not upstream's `t`: a todo of this chunk with the same id would count as finished.
                let id = explicit_id
                    .clone()
                    .or_else(|| text.as_ref().map(|_| format!("d{seq}.{}", index + 1)));
                let Some(id) =
                    id.filter(|id| valid_text(id) && text.as_deref().is_none_or(valid_text))
                else {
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
    for (name, count) in [
        ("todo", todo.len()),
        ("decisions", decisions.len()),
        ("done", done.len()),
    ] {
        if count > MAX_ITEMS {
            errors.push(format!("{name} has too many items"));
        }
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
    use crate::compaction::chunks::chunk_core::build_chunk;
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
        assert_eq!(result.slots.expect("slots").done[0].id, "d4.1");
    }

    #[test]
    fn finished_text_never_closes_the_open_todo_at_the_same_index() {
        let answer = json!({
            "goal": [], "decisions": [], "facts": [],
            "done": [{"text": "finished"}], "todo": ["open"], "forbidden": []
        })
        .to_string();
        let result = parse_chunk_answer(&answer, "", 2, &[]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let chunk = build_chunk(2, result.slots.expect("slots"), "");
        assert_eq!(chunk.todo.len(), 1);
        assert_eq!(chunk.todo[0].text.as_deref(), Some("open"));
        assert_eq!(chunk.done.len(), 1);
        assert_eq!(chunk.done[0].text.as_deref(), Some("finished"));
    }

    #[test]
    fn blank_and_oversized_items_are_invalid_in_the_work_and_decision_slots() {
        let long = "x".repeat(MAX_ITEM_CHARS + 1);
        let answer = json!({
            "goal": [], "facts": [], "forbidden": [],
            "decisions": [
                {"key": " ", "decision": "keep"},
                {"key": "k", "decision": ""},
                {"key": long, "decision": "v"},
                {"key": "k", "decision": "v", "why": long}
            ],
            "done": ["", " ", {"text": long}, {"id": "t1.1", "text": long}, {"id": " "}],
            "todo": [" ", {"text": " "}, {"text": long}]
        })
        .to_string();
        let result = parse_chunk_answer(&answer, "", 1, &[]);
        assert!(result.slots.is_none());
        let invalid = |slot: &str| {
            let expected = format!("{slot} has invalid item");
            result
                .errors
                .iter()
                .filter(|error| **error == expected)
                .count()
        };
        assert_eq!(
            (invalid("decisions"), invalid("done"), invalid("todo")),
            (4, 5, 3)
        );
    }

    #[test]
    fn a_blank_reason_or_done_text_counts_as_absent() {
        let answer = json!({
            "goal": [], "facts": [], "todo": [], "forbidden": [],
            "decisions": [{"key": "k", "decision": "v", "why": ""}],
            "done": [{"id": "t1.1", "text": ""}]
        })
        .to_string();
        let result = parse_chunk_answer(&answer, "", 2, &["t1.1".to_owned()]);
        let slots = result.slots.expect("slots");
        assert_eq!(slots.decisions[0].why, None);
        assert_eq!(slots.done, vec![WorkInput::id("t1.1")]);
    }

    #[test]
    fn every_slot_is_capped_at_the_same_item_count() {
        let answer = json!({
            "goal": vec!["item"; MAX_ITEMS + 1],
            "decisions": vec![json!({"key": "k", "decision": "v"}); MAX_ITEMS + 1],
            "facts": vec!["item"; MAX_ITEMS + 1],
            "done": (0..=MAX_ITEMS).map(|index| format!("d{index}")).collect::<Vec<_>>(),
            "todo": vec!["open work"; MAX_ITEMS + 1],
            "forbidden": vec!["constraint"; MAX_ITEMS + 1]
        })
        .to_string();
        let result = parse_chunk_answer(&answer, "constraint", 1, &[]);
        assert!(result.slots.is_none());
        for slot in ["goal", "decisions", "facts", "done", "todo", "forbidden"] {
            assert!(
                result
                    .errors
                    .contains(&format!("{slot} has too many items")),
                "missing {slot} cap: {:?}",
                result.errors
            );
        }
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
