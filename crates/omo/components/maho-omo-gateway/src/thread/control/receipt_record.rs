//! What a receipt stores (design lane ruling on the receipts table, #14951): never the caller's key and never the
//! caller's input text. The key is a hash over the book's own scope, so the store cannot list anyone's keys; a result is
//! stored as structure whose values are core identifiers, closed values, timestamps, or typed references to an input field
//! by name, filled from the ANSWERING call's own input on a repeat (its fingerprint is equal, so the value is the same).
//!
//! Upstream counterpart: `thread/control/receipt-record.ts`. Upstream keeps a rendered object's guidance and a refusal's
//! template out of band in a `WeakMap`; here they ride inside the object or failure under `\0`-prefixed keys
//! (`refusal_texts::GUIDED_KEY`, `refusal_texts::PROVENANCE_KEY`) that this module reads and never stores, and the receipt
//! wrapper takes them off before the answer leaves (`refusal_texts::strip_provenance`).

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::thread::contracts_results::thread_link;

use super::prompt_guidance::repeated_guidance;
use super::refusal_texts::{
    GUIDED_KEY, PROVENANCE_KEY, Slots, guidance_of, provenance_of, replay_refusal,
};

const INPUT: &str = "\u{0}input";
const LINK: &str = "\u{0}link";
const GUIDE: &str = "\u{0}guide";

/// The fields whose value is a core-produced identifier (design lane ruling): stored as it is, even when an input is
/// part of it (thread "peer" resolves to "dur-peer"; a worktree's path names its branch), and by reference only when the
/// whole value equals an input field. Any other text that carries input is left out of the record.
const IDENTIFIERS: &[&str] = &[
    "thread",
    "thread_id",
    "session_id",
    "sessionId",
    "durable_id",
    "delivery_id",
    "turn_id",
    "device",
    "root_id",
    "cwd",
    "path",
    "repository",
    "base",
    "branch",
    "dropped_deliveries",
    "detached_children",
];

/// The stored key: the scope's hash, so a lookup and the stored value agree and the key itself never lands on disk.
pub fn stored_key(principal: &str, operation: &str, key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{principal}\u{0}{operation}\u{0}{key}").as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Every string the call was given, by its path in the input (`thread`, `prompt.message`, ...), the first of a path
/// order that does not matter: a reference names a field whose value equals the stored text.
fn input_leaves(value: &Value, path: &str, into: &mut Vec<(String, String)>) {
    match value {
        Value::String(text) if !text.is_empty() && !path.is_empty() => {
            into.push((path.to_owned(), text.clone()));
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                input_leaves(item, &format!("{path}[{index}]"), into);
            }
        }
        Value::Object(object) => {
            for (key, item) in object {
                let next = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                input_leaves(item, &next, into);
            }
        }
        _ => {}
    }
}

fn reference_to<'a>(leaves: &'a [(String, String)], text: &str) -> Option<&'a str> {
    leaves
        .iter()
        .find(|(_, value)| value == text)
        .map(|(path, _)| path.as_str())
}

fn carries_input(leaves: &[(String, String)], text: &str) -> bool {
    leaves
        .iter()
        .any(|(_, value)| text.contains(value.as_str()))
}

/// `[label](url)` as `thread_link` writes it: the label as given (escapes undone) and the link.
fn parse_link(text: &str) -> Option<(&str, &str)> {
    let inner = text.strip_prefix('[')?.strip_suffix(')')?;
    let split = inner.rfind("](")?;
    let label = &inner[..split];
    let url = &inner[split + 2..];
    if url.is_empty() || url.contains(')') || !url.starts_with("omo-thread://v1/") {
        return None;
    }
    Some((label, url))
}

/// The thread id a link names, or none for anything that is not a v1 thread link.
fn parse_thread_link_url(url: &str) -> Option<String> {
    let encoded = url.strip_prefix("omo-thread://v1/")?;
    if encoded.is_empty() || encoded.contains(['/', '?', '#']) {
        return None;
    }
    let raw = encoded.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        if raw[index] == b'%' {
            let hex = encoded.get(index + 1..index + 3)?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            bytes.push(raw[index]);
            index += 1;
        }
    }
    let decoded = String::from_utf8(bytes).ok()?;
    (!decoded.is_empty()).then_some(decoded)
}

/// `thread_link` escaped the label; the record keeps the label as it was given, so a reference can match the input.
fn unescape_link_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut chars = label.chars();
    while let Some(character) = chars.next() {
        if character == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(character);
        }
    }
    out
}

/// A typed reference to an input field by name: `{ "\u{0}input": path }`.
fn input_ref(path: &str) -> Value {
    let mut map = Map::new();
    map.insert(INPUT.to_owned(), Value::String(path.to_owned()));
    Value::Object(map)
}

/// A core identifier: a reference when it is a whole input field, else its literal value.
fn identifier(leaves: &[(String, String)], value: &str) -> Value {
    match reference_to(leaves, value) {
        Some(path) => input_ref(path),
        None => Value::String(value.to_owned()),
    }
}

fn encode_string(text: &str, leaves: &[(String, String)]) -> Option<Value> {
    if let Some(path) = reference_to(leaves, text) {
        return Some(input_ref(path));
    }
    if let Some((label, url)) = parse_link(text)
        && let Some(thread_id) = parse_thread_link_url(url)
    {
        let title = unescape_link_label(label);
        let title_value = match reference_to(leaves, &title) {
            Some(path) => input_ref(path),
            None if carries_input(leaves, &title) => Value::Null,
            None => Value::String(title),
        };
        let mut link = Map::new();
        link.insert("id".to_owned(), Value::String(thread_id));
        link.insert("title".to_owned(), title_value);
        let mut record = Map::new();
        record.insert(LINK.to_owned(), Value::Object(link));
        return Some(Value::Object(record));
    }
    // Text the core built around the input cannot be stored without it, so the record leaves it out.
    if carries_input(leaves, text) {
        return None;
    }
    Some(Value::String(text.to_owned()))
}

fn encode_value(value: &Value, leaves: &[(String, String)]) -> Option<Value> {
    match value {
        Value::String(text) => encode_string(text, leaves),
        Value::Array(items) => Some(Value::Array(
            items
                .iter()
                .filter_map(|item| encode_value(item, leaves))
                .collect(),
        )),
        Value::Object(object) => encode_object(object, leaves),
        other => Some(other.clone()),
    }
}

fn encode_object(object: &Map<String, Value>, leaves: &[(String, String)]) -> Option<Value> {
    let guided = guidance_of(object);
    let mut out = Map::new();
    for (key, item) in object {
        if key == GUIDED_KEY || key == PROVENANCE_KEY {
            continue;
        }
        if let Some(guided) = &guided
            && guided.field.as_str() == key.as_str()
        {
            // A guidance sentence is stored as its template and slots (identifiers), never as the sentence.
            let slots: Map<String, Value> = guided
                .slots
                .iter()
                .map(|(name, slot)| (name.clone(), identifier(leaves, slot)))
                .collect();
            let mut stored = Map::new();
            stored.insert("id".to_owned(), Value::String(guided.id.clone()));
            stored.insert("slots".to_owned(), Value::Object(slots));
            let mut record = Map::new();
            record.insert(GUIDE.to_owned(), Value::Object(stored));
            out.insert(key.clone(), Value::Object(record));
            continue;
        }
        let encoded = if IDENTIFIERS.contains(&key.as_str()) {
            match item {
                Value::String(text) => Some(identifier(leaves, text)),
                Value::Array(items) => Some(Value::Array(
                    items
                        .iter()
                        .filter_map(|entry| match entry {
                            Value::String(text) => Some(identifier(leaves, text)),
                            other => encode_value(other, leaves),
                        })
                        .collect(),
                )),
                _ => encode_value(item, leaves),
            }
        } else {
            encode_value(item, leaves)
        };
        if let Some(encoded) = encoded {
            out.insert(key.clone(), encoded);
        }
    }
    Some(Value::Object(out))
}

fn is_guide(item: &Value) -> bool {
    item.as_object()
        .is_some_and(|object| object.contains_key(GUIDE))
}

/// The parts of a path as `inputAt` walks them: `prompt.message`, `items[0]`, `a[0].b`.
fn path_segments(path: &str) -> Vec<&str> {
    path.split(['.', '[', ']'])
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn input_at(input: &Value, path: &str) -> Value {
    let mut node = input;
    for segment in path_segments(path) {
        let next = match node {
            Value::Object(object) => object.get(segment),
            Value::Array(items) => segment
                .parse::<usize>()
                .ok()
                .and_then(|index| items.get(index)),
            _ => None,
        };
        match next {
            Some(found) => node = found,
            None => return Value::Null,
        }
    }
    node.clone()
}

/// A decoded value as the slot it fills: `String(value ?? "")`.
fn slot_text(value: Value) -> String {
    match value {
        Value::String(text) => text,
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn decode_value(value: &Value, input: &Value) -> Value {
    match value {
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| decode_value(item, input)).collect())
        }
        Value::Object(record) => {
            if let Some(path) = record.get(INPUT).and_then(Value::as_str) {
                return input_at(input, path);
            }
            if let Some(link) = record.get(LINK).and_then(Value::as_object) {
                let id = slot_text(
                    link.get("id")
                        .map_or(Value::Null, |id| decode_value(id, input)),
                );
                let title = match link.get("title") {
                    Some(title) => match decode_value(title, input) {
                        Value::String(text) => Some(text),
                        _ => None,
                    },
                    None => None,
                };
                return Value::String(thread_link(&id, title.as_deref().unwrap_or_default()));
            }
            let plain: Map<String, Value> = record
                .iter()
                .filter(|(_, item)| !is_guide(item))
                .map(|(key, item)| (key.clone(), decode_value(item, input)))
                .collect();
            // A guidance field is rendered again from its template, judged against the decoded record it sits in.
            let mut out = Map::new();
            for (key, item) in record {
                if !is_guide(item) {
                    if let Some(plain) = plain.get(key) {
                        out.insert(key.clone(), plain.clone());
                    }
                    continue;
                }
                let Some(guide) = item.get(GUIDE).and_then(Value::as_object) else {
                    continue;
                };
                let Some(id) = guide.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let slots: Slots = guide
                    .get("slots")
                    .and_then(Value::as_object)
                    .map(|slots| {
                        slots
                            .iter()
                            .map(|(name, slot)| {
                                (name.clone(), slot_text(decode_value(slot, input)))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(text) = repeated_guidance(id, &slots, &plain) {
                    out.insert(key.clone(), Value::String(text));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// The calls whose answer content is never recorded: a repeat of one that answered re-runs it (a read has no effect to
/// protect). A refusal is recorded like any call's (template, slots, identifier details) and replayed, so a repeat of a
/// read that was cancelled or refused answers that outcome instead of running again (#13426).
pub const RERUN_ON_REPEAT: &[&str] = &["thread_list", "thread_read"];

/// Whether a repeat of `operation` whose receipt holds `record` runs the call again instead of replaying it.
pub fn reruns_on_repeat(operation: &str, record: &Value) -> bool {
    let refused = record.get("kind").and_then(Value::as_str) == Some("error");
    RERUN_ON_REPEAT.contains(&operation) && !refused
}

/// The record a receipt stores for `result`, given the call's own input.
pub fn encode_result(operation: &str, result: &Value, input: &Value) -> Value {
    let kind = result
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if RERUN_ON_REPEAT.contains(&operation) && kind != "error" {
        return json!({ "kind": kind });
    }
    let mut leaves = Vec::new();
    input_leaves(input, "", &mut leaves);
    if kind == "error" {
        return json!({ "kind": "error", "error": encode_refusal(result, &leaves) });
    }
    encode_value(result, &leaves).unwrap_or(Value::Null)
}

/// A refusal as its code, the template refusal() rendered it from with each slot by reference or literal, and its
/// details.
fn encode_refusal(result: &Value, leaves: &[(String, String)]) -> Value {
    let error_value = result.get("error");
    let error = error_value.and_then(Value::as_object);
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let details = error
        .and_then(|error| error.get("details"))
        .filter(|details| !details.is_null())
        .map(|details| encode_value(details, leaves).unwrap_or(Value::Null));
    let mut base = Map::new();
    base.insert("code".to_owned(), Value::String(code.to_owned()));
    if let Some(details) = details {
        base.insert("details".to_owned(), details);
    }
    let Some(made) = error_value.and_then(provenance_of) else {
        return Value::Object(base);
    };
    let mut slots = Map::new();
    for (name, value) in &made.slots {
        match reference_to(leaves, value) {
            Some(path) => {
                slots.insert(name.clone(), input_ref(path));
            }
            None if carries_input(leaves, value) => return Value::Object(base),
            None => {
                slots.insert(name.clone(), Value::String(value.clone()));
            }
        }
    }
    base.insert("template".to_owned(), Value::String(made.id));
    base.insert("slots".to_owned(), Value::Object(slots));
    Value::Object(base)
}

/// The answer a repeat gets from a stored record, the references filled from the repeating call's own input.
pub fn decode_result(record: &Value, input: &Value) -> Value {
    let stored = record.as_object();
    let error = stored.and_then(|stored| {
        (stored.get("kind").and_then(Value::as_str) == Some("error"))
            .then(|| stored.get("error"))
            .flatten()
            .and_then(Value::as_object)
    });
    let Some(error) = error else {
        return decode_value(record, input);
    };
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let template = error.get("template").and_then(Value::as_str);
    let slots: Slots = error
        .get("slots")
        .and_then(Value::as_object)
        .map(|slots| {
            slots
                .iter()
                .map(|(name, slot)| (name.clone(), slot_text(decode_value(slot, input))))
                .collect()
        })
        .unwrap_or_default();
    let details = error
        .get("details")
        .filter(|details| !details.is_null())
        .map(|details| decode_value(details, input));
    let code = if code == crate::thread::errors::RPC_HOST_UNAVAILABLE {
        "device_unavailable"
    } else {
        code
    };
    let failure = replay_refusal(code, template, &slots, details);
    json!({ "kind": "error", "error": failure })
}

/// A stored note with its references filled from the retrying call's own input, for that call's answer and recovery.
pub fn decode_note(note: Option<&str>, input: &Value) -> Option<String> {
    let note = note?;
    if !note.starts_with('{') {
        return Some(note.to_owned());
    }
    let Ok(Value::Object(mut parsed)) = serde_json::from_str::<Value>(note) else {
        return Some(note.to_owned());
    };
    let Some(details) = parsed.get("details").cloned() else {
        return Some(note.to_owned());
    };
    parsed.insert("details".to_owned(), decode_value(&details, input));
    Some(Value::Object(parsed).to_string())
}

/// An uncertain call's note: its closed code and identifier details only.
pub fn encode_note(error: &Value, input: &Value) -> String {
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut leaves = Vec::new();
    input_leaves(input, "", &mut leaves);
    let mut note = Map::new();
    note.insert("message".to_owned(), Value::String(code.to_owned()));
    if let Some(details) = error
        .get("details")
        .filter(|details| !details.is_null())
        .and_then(|details| encode_value(details, &leaves))
    {
        note.insert("details".to_owned(), details);
    }
    Value::Object(note).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::control::prompt_guidance::queued_prompt_guidance;
    use crate::thread::control::refusal_texts::{strip_provenance, with_guidance};

    fn input_value() -> Value {
        json!({ "thread": "dur-on-b", "prompt": "carry on", "idempotency_key": "create-wake-1" })
    }

    fn create_answer(delivery: Value) -> Value {
        let queued = queued_prompt_guidance(Some(&delivery), "dur-on-b", Some("b"))
            .expect("the delivery is not one waiting on the thread's wake");
        let prompt = with_guidance(
            json!({ "delivery": delivery, "deduplicated": false })
                .as_object()
                .cloned()
                .expect("an object"),
            "next_action",
            queued.id,
            &queued.slots,
        );
        json!({
            "kind": "ok",
            "thread": "dur-on-b",
            "device": "b",
            "prompt": Value::Object(prompt),
        })
    }

    fn queued() -> Value {
        json!({ "kind": "queued", "queue_position": 1, "waiting_on": { "kind": "wake", "device": "b" } })
    }

    #[test]
    fn a_queued_prompts_guidance_replays_byte_equal_and_the_record_holds_its_template() {
        let input = input_value();
        let first = create_answer(queued());
        let record = encode_result("thread_create", &first, &input);
        assert!(!record.to_string().contains("runs when"), "{record}");
        let again = decode_result(&record, &input);
        let sentence = first["prompt"]["next_action"]
            .as_str()
            .expect("the sentence");
        assert_eq!(
            again["prompt"]["next_action"].as_str(),
            Some(sentence),
            "{again}"
        );
        let mut expected = first.clone();
        strip_provenance(&mut expected);
        assert_eq!(again, expected);
    }

    #[test]
    fn a_replayed_guidance_whose_delivery_started_is_not_the_wake_sentence() {
        let input = input_value();
        let first = create_answer(queued());
        let mut record = encode_result("thread_create", &first, &input);
        record["prompt"]["delivery"] = json!({ "kind": "started", "turn_id": "turn-b" });
        let again = decode_result(&record, &input);
        assert_eq!(again["prompt"]["delivery"]["kind"], "started", "{again}");
        let next = again["prompt"]["next_action"].as_str().unwrap_or_default();
        assert!(!next.contains("runs when dur-on-b wakes"), "{next}");
    }

    #[test]
    fn a_read_records_its_outcome_and_replays_a_refusal_but_reruns_an_answer() {
        let input = input_value();
        let answered = json!({ "kind": "ok", "threads": [] });
        assert!(reruns_on_repeat(
            "thread_read",
            &encode_result("thread_read", &answered, &input)
        ));
        let refused = json!({
            "kind": "error",
            "error": {
                "code": "not_found",
                "message": "no thread",
                "next_action": "list",
                "details": { "thread": "dur-on-b" },
            },
        });
        let record = encode_result("thread_read", &refused, &input);
        assert!(!reruns_on_repeat("thread_read", &record));
        let again = decode_result(&record, &input);
        assert_eq!(again["kind"], "error");
        assert_eq!(again["error"]["code"], "not_found");
        assert_eq!(again["error"]["details"]["thread"], "dur-on-b");
    }

    #[test]
    fn a_percent_encoded_thread_link_url_decodes_without_repeating_hex_digits() {
        assert_eq!(
            parse_thread_link_url("omo-thread://v1/dur%2F1%20a"),
            Some("dur/1 a".to_owned())
        );
        assert_eq!(parse_thread_link_url("omo-thread://v1/bad%2"), None);
    }

    #[test]
    fn error_json_keeps_refusal_template_provenance_for_receipt_replay() {
        let mut slots = Slots::new();
        slots.insert("device".to_owned(), "b".to_owned());
        slots.insert("reason".to_owned(), "route_unlisted".to_owned());
        let first = crate::thread::control::operations::error_json(
            crate::thread::control::refusal_texts::refusal(
                "control.relay_open_unreachable",
                &slots,
                Some(json!({ "device": "b", "reason": "route_unlisted", "created": false })),
            ),
        );
        let input = json!({
            "device": "studio",
            "name": "remote-lane",
            "prompt": "go",
            "idempotency_key": "unrouted-1",
        });
        let record = encode_result("thread_create", &first, &input);
        assert_eq!(
            record["error"]["template"],
            "control.relay_open_unreachable"
        );
        let again = decode_result(&record, &input);
        let mut expected = first;
        strip_provenance(&mut expected);
        assert_eq!(again, expected);
    }
}
