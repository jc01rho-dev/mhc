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

type LeafPath = Vec<String>;
type Leaves = Vec<(LeafPath, String)>;
type ShapeTable = &'static [(&'static str, FieldShape)];

/// A shape describes only the protocol values in this variant (upstream `receipt-record.ts` `Shape`).
/// Unlisted strings are prose: stored by whole-field reference, thread link, or omitted when carrying input.
/// Arrays use the shape of one element.
#[derive(Clone, Copy)]
enum FieldShape {
    /// Closed protocol enum/tag/version field: stored verbatim, never dropped by `carries_input`.
    Closed,
    /// Core-produced identifier or timestamp: stored by reference only when equal to a whole input field, else verbatim.
    Id,
    /// Background job failure reason: whole-field reference, else `"unknown"` if carrying input, else verbatim.
    JobReason,
    /// Object (or array of objects) with per-field shapes.
    Object(ShapeTable),
    /// Composed object shape; later tables override earlier ones (like JS object spread).
    Merge(&'static [ShapeTable]),
}

const HOLD_SHAPE: ShapeTable = &[
    ("kind", FieldShape::Closed),
    ("key", FieldShape::Closed),
    ("since", FieldShape::Id),
];

const MODEL_SHAPE: ShapeTable = &[("provider", FieldShape::Id), ("id", FieldShape::Id)];

const JOB_SHAPE: ShapeTable = &[("id", FieldShape::Id), ("kind", FieldShape::Id)];

const FAILED_JOB_SHAPE: ShapeTable = &[
    ("id", FieldShape::Id),
    ("kind", FieldShape::Id),
    ("reason", FieldShape::JobReason),
];

const WORKTREE_SHAPE: ShapeTable = &[
    ("path", FieldShape::Id),
    ("branch", FieldShape::Id),
    ("base", FieldShape::Id),
    ("repository", FieldShape::Id),
    ("setup_session_left_open", FieldShape::Id),
];

const LIVENESS_SHAPE: ShapeTable = &[
    ("kind", FieldShape::Closed),
    ("activity", FieldShape::Closed),
    ("evidence", FieldShape::Closed),
    ("host", FieldShape::Id),
    ("reason", FieldShape::Closed),
    ("hold", FieldShape::Object(HOLD_SHAPE)),
];

const WAITING_ON_SHAPE: ShapeTable = &[
    ("kind", FieldShape::Closed),
    ("reason", FieldShape::Closed),
    ("until", FieldShape::Id),
    ("device", FieldShape::Id),
];

const BACKLOG_SHAPE: ShapeTable = &[("oldest_at", FieldShape::Id)];

const ENGINE_OUTDATED_SHAPE: ShapeTable = &[
    ("engine_version", FieldShape::Closed),
    ("installed_version", FieldShape::Closed),
];

const ROW_SHAPE: ShapeTable = &[
    ("status", FieldShape::Closed),
    ("state", FieldShape::Closed),
    ("surface", FieldShape::Closed),
    ("controls", FieldShape::Closed),
    ("activity", FieldShape::Closed),
    ("verification", FieldShape::Closed),
    ("model", FieldShape::Object(MODEL_SHAPE)),
    ("hold", FieldShape::Object(HOLD_SHAPE)),
    ("error_code", FieldShape::Closed),
    ("engine_version", FieldShape::Closed),
    ("turn_id", FieldShape::Id),
    ("created_at", FieldShape::Id),
    ("updated_at", FieldShape::Id),
    ("as_of", FieldShape::Id),
    ("cwd", FieldShape::Id),
    ("machine", FieldShape::Id),
    ("liveness", FieldShape::Object(LIVENESS_SHAPE)),
    ("waiting_on", FieldShape::Object(WAITING_ON_SHAPE)),
    ("backlog", FieldShape::Object(BACKLOG_SHAPE)),
    ("engine_outdated", FieldShape::Object(ENGINE_OUTDATED_SHAPE)),
];

const DELIVERY_NEXT_ACTION_SHAPE: ShapeTable = &[
    ("resume", FieldShape::Closed),
    ("tool", FieldShape::Closed),
    ("thread", FieldShape::Id),
];

const DELIVERY_SHAPE: ShapeTable = &[
    ("kind", FieldShape::Closed),
    ("turn_id", FieldShape::Id),
    ("reason", FieldShape::Closed),
    ("waiting_on", FieldShape::Object(WAITING_ON_SHAPE)),
    (
        "next_action",
        FieldShape::Object(DELIVERY_NEXT_ACTION_SHAPE),
    ),
];

const OUTCOME_SHAPE: ShapeTable = &[("kind", FieldShape::Closed), ("reason", FieldShape::Closed)];

const SEND_SHAPE: ShapeTable = &[
    ("delivery_id", FieldShape::Id),
    ("thread_id", FieldShape::Id),
    ("effective_mode", FieldShape::Closed),
    ("endpoint_kind", FieldShape::Closed),
    ("not_carried", FieldShape::Closed),
    ("outcome", FieldShape::Object(OUTCOME_SHAPE)),
    ("delivery", FieldShape::Object(DELIVERY_SHAPE)),
];

const ALIAS_SHAPE: ShapeTable = &[
    ("alias_scope", FieldShape::Closed),
    ("alias_unavailable", FieldShape::Closed),
    ("local_name_unavailable", FieldShape::Closed),
];

const SWITCH_STATE_SHAPE: ShapeTable = &[
    ("model", FieldShape::Object(MODEL_SHAPE)),
    ("thinking_level", FieldShape::Closed),
];

const COMMON_ROOT_SHAPE: ShapeTable = &[
    ("kind", FieldShape::Closed),
    ("thread", FieldShape::Id),
    ("device", FieldShape::Id),
    ("receipt_expires_at", FieldShape::Closed),
];

const EMBEDDED_ERROR_SHAPE: ShapeTable = &[
    ("code", FieldShape::Closed),
    ("details", FieldShape::Object(DETAILS_SHAPE)),
];

const PROMPT_EXTRA_SHAPE: ShapeTable = &[("error", FieldShape::Object(EMBEDDED_ERROR_SHAPE))];

const CREATED_BY_SHAPE: ShapeTable = &[("thread", FieldShape::Id), ("device", FieldShape::Id)];

const CREATE_SHAPE: ShapeTable = &[
    ("workspace_scope", FieldShape::Closed),
    (
        "prompt",
        FieldShape::Merge(&[SEND_SHAPE, PROMPT_EXTRA_SHAPE]),
    ),
    ("worktree", FieldShape::Object(WORKTREE_SHAPE)),
    ("warnings", FieldShape::Object(EMBEDDED_ERROR_SHAPE)),
    ("created_by", FieldShape::Object(CREATED_BY_SHAPE)),
];

const UNLOAD_SHAPE: ShapeTable = &[
    ("dropped_deliveries", FieldShape::Id),
    ("detached_children", FieldShape::Id),
];

const HANDOFF_SHAPE: ShapeTable = &[("resolved_by", FieldShape::Closed)];

const GRACEFUL_SHAPE: ShapeTable = &[("stopped_wake_sources", FieldShape::Id)];

const CLOSE_SHAPE: ShapeTable = &[
    ("reason", FieldShape::Closed),
    ("dropped_deliveries", FieldShape::Id),
    ("graceful", FieldShape::Object(GRACEFUL_SHAPE)),
];

const INTERRUPT_BACKGROUND_SHAPE: ShapeTable = &[
    ("status", FieldShape::Closed),
    ("stopped", FieldShape::Object(JOB_SHAPE)),
    ("failed", FieldShape::Object(FAILED_JOB_SHAPE)),
];

const INTERRUPT_SHAPE: ShapeTable = &[
    ("turn_id", FieldShape::Id),
    ("background", FieldShape::Object(INTERRUPT_BACKGROUND_SHAPE)),
];

const RESTART_SHAPE: ShapeTable = &[
    ("reason", FieldShape::Closed),
    ("engine_version", FieldShape::Closed),
    ("previous_engine_version", FieldShape::Closed),
    ("installed_version", FieldShape::Closed),
];

const RETRACT_SHAPE: ShapeTable = &[
    ("turn_id", FieldShape::Id),
    ("reason", FieldShape::Closed),
    ("status", FieldShape::Closed),
];

const SET_MODEL_SHAPE: ShapeTable = &[
    ("model", FieldShape::Object(MODEL_SHAPE)),
    ("model_switch", FieldShape::Closed),
    ("in_effect", FieldShape::Object(SWITCH_STATE_SHAPE)),
    ("pending", FieldShape::Object(SWITCH_STATE_SHAPE)),
];

const SET_REASONING_SHAPE: ShapeTable =
    &[("level", FieldShape::Closed), ("scope", FieldShape::Closed)];

const DEVICE_ENTRY_SHAPE: ShapeTable = &[
    ("id", FieldShape::Id),
    ("device", FieldShape::Id),
    ("state", FieldShape::Closed),
    ("platform", FieldShape::Closed),
    ("kind", FieldShape::Closed),
];

const DEVICES_SHAPE: ShapeTable = &[
    ("transport", FieldShape::Closed),
    ("devices", FieldShape::Object(DEVICE_ENTRY_SHAPE)),
];

const HARNESS_CAPABILITIES_SHAPE: ShapeTable = &[
    ("structured_output", FieldShape::Closed),
    ("usage", FieldShape::Closed),
    ("presets", FieldShape::Closed),
    ("reasoning", FieldShape::Closed),
    ("handover", FieldShape::Closed),
    ("models", FieldShape::Closed),
    ("placement", FieldShape::Closed),
];

const HARNESS_ENTRY_SHAPE: ShapeTable = &[
    ("id", FieldShape::Id),
    ("route", FieldShape::Closed),
    ("origin", FieldShape::Closed),
    (
        "capabilities",
        FieldShape::Object(HARNESS_CAPABILITIES_SHAPE),
    ),
];

const HARNESS_REJECTED_SHAPE: ShapeTable = &[("path", FieldShape::Id)];

const HARNESSES_SHAPE: ShapeTable = &[
    ("harnesses", FieldShape::Object(HARNESS_ENTRY_SHAPE)),
    ("rejected", FieldShape::Object(HARNESS_REJECTED_SHAPE)),
];

const CLEANUP_SHAPE: ShapeTable = &[
    ("kind", FieldShape::Closed),
    ("reason", FieldShape::Closed),
    ("path", FieldShape::Id),
];

const HOLDER_SHAPE: ShapeTable = &[("thread", FieldShape::Id), ("device", FieldShape::Id)];

const DETAILS_SHAPE: ShapeTable = &[
    ("worktree", FieldShape::Object(WORKTREE_SHAPE)),
    ("cleanup", FieldShape::Object(CLEANUP_SHAPE)),
    ("holder", FieldShape::Object(HOLDER_SHAPE)),
    ("background_failed", FieldShape::Object(FAILED_JOB_SHAPE)),
    ("thread", FieldShape::Id),
    ("thread_id", FieldShape::Id),
    ("session_id", FieldShape::Id),
    ("sessionId", FieldShape::Id),
    ("durable_id", FieldShape::Id),
    ("delivery_id", FieldShape::Id),
    ("turn_id", FieldShape::Id),
    ("device", FieldShape::Id),
    ("root_id", FieldShape::Id),
    ("cwd", FieldShape::Id),
    ("path", FieldShape::Id),
    ("created_at", FieldShape::Id),
    ("updated_at", FieldShape::Id),
    ("dropped_deliveries", FieldShape::Id),
    ("detached_children", FieldShape::Id),
    ("code", FieldShape::Closed),
    ("status", FieldShape::Closed),
    ("state", FieldShape::Closed),
    ("surface", FieldShape::Closed),
    ("reason", FieldShape::Closed),
    ("in_use", FieldShape::Closed),
    ("remedy", FieldShape::Closed),
    ("local_name_unavailable", FieldShape::Closed),
    ("effective_mode", FieldShape::Closed),
    ("endpoint_kind", FieldShape::Closed),
    ("engine_version", FieldShape::Closed),
    ("previous_engine_version", FieldShape::Closed),
    ("installed_version", FieldShape::Closed),
    ("receipt_expires_at", FieldShape::Closed),
    ("budget", FieldShape::Closed),
    ("command", FieldShape::Closed),
    ("capability", FieldShape::Closed),
    ("unload", FieldShape::Closed),
    ("field", FieldShape::Closed),
];

/// Refusal template slots that carry core identifiers or closed protocol tokens rather than free-form caller prose.
const REFUSAL_CLOSED_OR_ID_SLOTS: &[&str] = &[
    "device", "thread", "worktree", "reason", "max_keys", "delivery", "count",
];

fn operation_shape(operation: &str) -> FieldShape {
    match operation {
        "thread_archive" => FieldShape::Merge(&[COMMON_ROOT_SHAPE, ROW_SHAPE]),
        "thread_unload" => FieldShape::Merge(&[COMMON_ROOT_SHAPE, ROW_SHAPE, UNLOAD_SHAPE]),
        "thread_create" => {
            FieldShape::Merge(&[COMMON_ROOT_SHAPE, ROW_SHAPE, ALIAS_SHAPE, CREATE_SHAPE])
        }
        "thread_handoff" => {
            FieldShape::Merge(&[COMMON_ROOT_SHAPE, ROW_SHAPE, SEND_SHAPE, HANDOFF_SHAPE])
        }
        "thread_send" => FieldShape::Merge(&[COMMON_ROOT_SHAPE, ROW_SHAPE, SEND_SHAPE]),
        "thread_close" => FieldShape::Merge(&[COMMON_ROOT_SHAPE, CLOSE_SHAPE]),
        "thread_interrupt" => FieldShape::Merge(&[COMMON_ROOT_SHAPE, INTERRUPT_SHAPE]),
        "thread_restart" => FieldShape::Merge(&[COMMON_ROOT_SHAPE, RESTART_SHAPE]),
        "thread_retract" => FieldShape::Merge(&[COMMON_ROOT_SHAPE, RETRACT_SHAPE]),
        "thread_rename" => FieldShape::Merge(&[COMMON_ROOT_SHAPE, ALIAS_SHAPE]),
        "thread_set_model" => FieldShape::Merge(&[COMMON_ROOT_SHAPE, SET_MODEL_SHAPE]),
        "thread_set_reasoning" => FieldShape::Merge(&[COMMON_ROOT_SHAPE, SET_REASONING_SHAPE]),
        "devices" => FieldShape::Merge(&[COMMON_ROOT_SHAPE, DEVICES_SHAPE]),
        "harnesses" => FieldShape::Merge(&[COMMON_ROOT_SHAPE, HARNESSES_SHAPE]),
        _ => FieldShape::Object(COMMON_ROOT_SHAPE),
    }
}

fn lookup_field(shape: Option<FieldShape>, key: &str) -> Option<FieldShape> {
    match shape? {
        FieldShape::Object(fields) => fields
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, child)| *child),
        FieldShape::Merge(tables) => tables.iter().rev().find_map(|table| {
            table
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, child)| *child)
        }),
        FieldShape::Closed | FieldShape::Id | FieldShape::JobReason => None,
    }
}

/// The stored key: the scope's hash, so a lookup and the stored value agree and the key itself never lands on disk.
pub fn stored_key(principal: &str, operation: &str, key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{principal}\u{0}{operation}\u{0}{key}").as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Every string the call was given, by its segment path in the input (`["thread"]`, `["prompt", "message"]`, ...).
/// The top-level `idempotency_key` is already hashed by the store and never echoed in results, so it is excluded here
/// so a short key like `"k"` or `"1"` never collides with protocol tokens or timestamps.
fn input_leaves(value: &Value, path: &mut LeafPath, into: &mut Leaves) {
    match value {
        Value::String(text) if !text.is_empty() && !path.is_empty() => {
            into.push((path.clone(), text.clone()));
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                path.push(index.to_string());
                input_leaves(item, path, into);
                path.pop();
            }
        }
        Value::Object(object) => {
            for (key, item) in object {
                if path.is_empty() && key == "idempotency_key" {
                    continue;
                }
                path.push(key.clone());
                input_leaves(item, path, into);
                path.pop();
            }
        }
        _ => {}
    }
}

fn reference_to<'a>(leaves: &'a [(LeafPath, String)], text: &str) -> Option<&'a [String]> {
    leaves
        .iter()
        .find(|(_, value)| value == text)
        .map(|(path, _)| path.as_slice())
}

fn carries_input(leaves: &[(LeafPath, String)], text: &str) -> bool {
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

/// A typed reference to an input field by segment path: `{ "\u{0}input": ["field", ...] }`.
fn input_ref(path: &[String]) -> Value {
    let mut map = Map::new();
    map.insert(
        INPUT.to_owned(),
        Value::Array(path.iter().cloned().map(Value::String).collect()),
    );
    Value::Object(map)
}

/// A core identifier: a reference when it is a whole input field, else its literal value.
fn identifier(leaves: &[(LeafPath, String)], value: &str) -> Value {
    match reference_to(leaves, value) {
        Some(path) => input_ref(path),
        None => Value::String(value.to_owned()),
    }
}

fn encode_string(
    text: &str,
    leaves: &[(LeafPath, String)],
    shape: Option<FieldShape>,
) -> Option<Value> {
    match shape {
        Some(FieldShape::Closed) => return Some(Value::String(text.to_owned())),
        Some(FieldShape::Id) => return Some(identifier(leaves, text)),
        _ => {}
    }
    if let Some(path) = reference_to(leaves, text) {
        return Some(input_ref(path));
    }
    if matches!(shape, Some(FieldShape::JobReason)) && carries_input(leaves, text) {
        return Some(Value::String("unknown".to_owned()));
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

fn encode_value(
    value: &Value,
    leaves: &[(LeafPath, String)],
    shape: Option<FieldShape>,
) -> Option<Value> {
    match value {
        Value::String(text) => encode_string(text, leaves, shape),
        Value::Array(items) => Some(Value::Array(
            items
                .iter()
                .filter_map(|item| encode_value(item, leaves, shape))
                .collect(),
        )),
        Value::Object(object) => encode_object(object, leaves, shape),
        other => Some(other.clone()),
    }
}

fn encode_object(
    object: &Map<String, Value>,
    leaves: &[(LeafPath, String)],
    shape: Option<FieldShape>,
) -> Option<Value> {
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
        let child_shape = lookup_field(shape, key);
        if let Some(encoded) = encode_value(item, leaves, child_shape) {
            out.insert(key.clone(), encoded);
        }
    }
    Some(Value::Object(out))
}

fn is_guide(item: &Value) -> bool {
    item.as_object()
        .is_some_and(|object| object.contains_key(GUIDE))
}

/// Legacy dotted/bracket path segments (`prompt.message`, `items[0]`, `a[0].b`) for receipts written before segment arrays.
fn legacy_path_segments(path: &str) -> Vec<&str> {
    path.split(['.', '[', ']'])
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn input_at_segments<'a>(input: &Value, segments: impl Iterator<Item = &'a str>) -> Value {
    let mut node = input;
    for segment in segments {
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

fn input_at(input: &Value, path: &Value) -> Option<Value> {
    match path {
        Value::String(text) => Some(input_at_segments(
            input,
            legacy_path_segments(text).into_iter(),
        )),
        Value::Array(items) => {
            let segments: Option<Vec<&str>> = items.iter().map(Value::as_str).collect();
            Some(input_at_segments(input, segments?.into_iter()))
        }
        _ => None,
    }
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
            if let Some(path) = record.get(INPUT)
                && let Some(resolved) = input_at(input, path)
            {
                return resolved;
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
    if !RERUN_ON_REPEAT.contains(&operation) {
        return false;
    }
    let error = (record.get("kind").and_then(Value::as_str) == Some("error"))
        .then(|| record.get("error"))
        .flatten()
        .and_then(Value::as_object);
    // A structured record never holds a sentence; a receipt written before it (its refusal stored whole) re-runs as before.
    let structured = error.is_some_and(|error| !error.contains_key("message"));
    !structured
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
    let mut path = Vec::new();
    input_leaves(input, &mut path, &mut leaves);
    if kind == "error" {
        return json!({ "kind": "error", "error": encode_refusal(result, &leaves) });
    }
    encode_value(result, &leaves, Some(operation_shape(operation))).unwrap_or(Value::Null)
}

/// A refusal as its code, uncertain flag (when set), the template refusal() rendered it from with each slot by
/// reference or literal, and its details.
fn encode_refusal(result: &Value, leaves: &[(LeafPath, String)]) -> Value {
    let error_value = result.get("error");
    let error = error_value.and_then(Value::as_object);
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let uncertain = error
        .and_then(|error| error.get("uncertain"))
        .and_then(Value::as_bool)
        == Some(true);
    let details = error
        .and_then(|error| error.get("details"))
        .filter(|details| !details.is_null())
        .map(|details| {
            encode_value(details, leaves, Some(FieldShape::Object(DETAILS_SHAPE)))
                .unwrap_or(Value::Null)
        });
    let mut base = Map::new();
    base.insert("code".to_owned(), Value::String(code.to_owned()));
    if uncertain {
        base.insert("uncertain".to_owned(), Value::Bool(true));
    }
    if let Some(details) = details {
        base.insert("details".to_owned(), details);
    }
    let Some(made) = error_value.and_then(provenance_of) else {
        return Value::Object(base);
    };
    let mut slots = Map::new();
    for (name, value) in &made.slots {
        if REFUSAL_CLOSED_OR_ID_SLOTS.contains(&name.as_str()) {
            slots.insert(name.clone(), identifier(leaves, value));
            continue;
        }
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
    let uncertain = error.get("uncertain").and_then(Value::as_bool) == Some(true);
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
    let mut failure = replay_refusal(code, template, &slots, details);
    if uncertain {
        failure.uncertain = Some(true);
        if template.is_none() {
            failure.message = format!(
                "The first call under this idempotency key ended uncertain with {}; it may have acted.",
                failure.code.as_str()
            );
            failure.next_action =
                "Read the target transcript before deciding whether to retry.".to_owned();
        }
    }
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
    let mut path = Vec::new();
    input_leaves(input, &mut path, &mut leaves);
    let mut note = Map::new();
    note.insert("message".to_owned(), Value::String(code.to_owned()));
    if let Some(details) = error
        .get("details")
        .filter(|details| !details.is_null())
        .and_then(|details| encode_value(details, &leaves, Some(FieldShape::Object(DETAILS_SHAPE))))
    {
        note.insert("details".to_owned(), details);
    }
    Value::Object(note).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::control::prompt_guidance::{BEHIND_CAP_GUIDANCE, queued_prompt_guidance};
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

    #[test]
    fn short_keys_and_inputs_never_drop_closed_schema_fields_or_timestamps() {
        let mut cap_slots = Slots::new();
        cap_slots.insert("thread".to_owned(), "dur-1".to_owned());
        cap_slots.insert("reason".to_owned(), "cap".to_owned());
        cap_slots.insert("count".to_owned(), "3".to_owned());
        let prompt_obj = with_guidance(
            json!({
                "delivery": {
                    "kind": "follow_up",
                    "waiting_on": { "kind": "engine_turn_cap", "reason": "cap" }
                },
                "error": { "code": "turn_active" }
            })
            .as_object()
            .cloned()
            .expect("object"),
            "next_action",
            BEHIND_CAP_GUIDANCE,
            &cap_slots,
        );
        let create_ans = json!({
            "kind": "ok",
            "thread": "dur-1",
            "name": "a",
            "status": "live",
            "state": "idle",
            "surface": "daemon",
            "created_at": "2026-12-20T00:00:00Z",
            "updated_at": "2026-12-20T01:00:00Z",
            "engine_version": "2026.12.9",
            "local_name_unavailable": "device_unavailable",
            "warnings": [{ "code": "alias_taken" }],
            "prompt": Value::Object(prompt_obj),
        });
        for input in [
            json!({ "name": "a", "prompt": "turn", "idempotency_key": "k" }),
            json!({ "name": "o", "prompt": "2026", "idempotency_key": "1" }),
        ] {
            let record = encode_result("thread_create", &create_ans, &input);
            let again = decode_result(&record, &input);
            assert_eq!(again["kind"], "ok", "{input} -> {again}");
            assert_eq!(again["status"], "live", "{again}");
            assert_eq!(again["state"], "idle", "{again}");
            assert_eq!(again["surface"], "daemon", "{again}");
            assert_eq!(again["created_at"], "2026-12-20T00:00:00Z", "{again}");
            assert_eq!(again["updated_at"], "2026-12-20T01:00:00Z", "{again}");
            assert_eq!(again["engine_version"], "2026.12.9", "{again}");
            assert_eq!(
                again["local_name_unavailable"], "device_unavailable",
                "{again}"
            );
            assert_eq!(
                again["prompt"]["delivery"]["waiting_on"]["kind"], "engine_turn_cap",
                "{again}"
            );
            assert_eq!(again["prompt"]["error"]["code"], "turn_active", "{again}");
            assert_eq!(again["warnings"][0]["code"], "alias_taken", "{again}");
            assert!(
                again["prompt"]["next_action"]
                    .as_str()
                    .is_some_and(|text| text.contains("paused its automatic turns")),
                "{again}"
            );
        }

        let restart_ans = json!({
            "kind": "ok",
            "thread": "dur-1",
            "restarted": true,
            "engine_version": "2026.12.9",
            "previous_engine_version": "2026.11.19-3",
            "installed_version": "2026.12.9",
        });
        let restart_input = json!({ "thread": "dur-1", "idempotency_key": "2026" });
        let restart_rec = encode_result("thread_restart", &restart_ans, &restart_input);
        let restart_again = decode_result(&restart_rec, &restart_input);
        assert_eq!(restart_again, restart_ans);

        let mut relay_slots = Slots::new();
        relay_slots.insert("device".to_owned(), "b".to_owned());
        relay_slots.insert("reason".to_owned(), "route_unlisted".to_owned());
        let refused = crate::thread::control::operations::error_json(
            crate::thread::control::refusal_texts::refusal(
                "control.relay_open_unreachable",
                &relay_slots,
                Some(json!({ "device": "b", "reason": "route_unlisted", "created": false })),
            ),
        );
        let short_input = json!({ "device": "studio", "name": "route", "idempotency_key": "k" });
        let refused_rec = encode_result("thread_create", &refused, &short_input);
        assert_eq!(
            refused_rec["error"]["template"], "control.relay_open_unreachable",
            "{refused_rec}"
        );
        let refused_again = decode_result(&refused_rec, &short_input);
        let mut expected = refused;
        strip_provenance(&mut expected);
        assert_eq!(refused_again, expected);
    }

    #[test]
    fn uncertain_refusal_preserves_uncertain_flag_and_safe_guidance_on_replay() {
        let input = json!({ "thread": "b/dur-1", "idempotency_key": "uncertain-k" });
        let first = json!({
            "kind": "error",
            "error": {
                "code": "device_unavailable",
                "message": "Device b did not answer after the command left this device.",
                "next_action": "Read the target transcript before deciding whether to retry.",
                "details": { "device": "b", "reason": "request_timeout" },
                "uncertain": true,
            },
        });
        let record = encode_result("thread_close", &first, &input);
        assert_eq!(record["error"]["uncertain"], true, "{record}");
        let again = decode_result(&record, &input);
        assert_eq!(again["kind"], "error", "{again}");
        assert_eq!(again["error"]["code"], "device_unavailable", "{again}");
        assert_eq!(again["error"]["uncertain"], true, "{again}");
        assert_eq!(again["error"]["details"]["reason"], "request_timeout");
        assert!(
            !again["error"]["next_action"]
                .as_str()
                .unwrap_or_default()
                .contains("new idempotency_key"),
            "{again}"
        );
    }

    #[test]
    fn legacy_pre_structured_refusal_on_read_reruns_on_repeat() {
        let legacy = json!({
            "kind": "error",
            "error": {
                "code": "not_found",
                "message": "No thread matches that address.",
                "next_action": "Call thread_list.",
            },
        });
        assert!(reruns_on_repeat("thread_read", &legacy));
        assert!(reruns_on_repeat("thread_list", &legacy));
        let structured = json!({
            "kind": "error",
            "error": { "code": "not_found" },
        });
        assert!(!reruns_on_repeat("thread_read", &structured));
        assert!(!reruns_on_repeat("thread_rename", &legacy));
    }

    #[test]
    fn a_short_thread_address_keeps_stopped_and_failed_job_kind_and_id_on_replay() {
        let first = json!({
            "kind": "ok",
            "thread": "t-1",
            "interrupted": true,
            "background": {
                "status": "stopped",
                "stopped": [{ "kind": "bash", "id": "job-a" }],
                "failed": [{ "kind": "bash", "id": "job-b", "reason": "timeout" }],
            },
        });
        for thread in ["a", "b", "bash"] {
            let input = json!({ "thread": thread, "idempotency_key": "k" });
            let record = encode_result("thread_interrupt", &first, &input);
            if thread == "bash" {
                assert!(
                    !record.to_string().contains("\"bash\""),
                    "expected input reference for kind, got {record}"
                );
            }
            assert_eq!(decode_result(&record, &input), first, "thread={thread}");
        }
    }

    #[test]
    fn create_and_archive_short_names_retain_surface_and_controls_and_interrupt_scrubs_reason() {
        let row = json!({
            "kind": "ok",
            "thread": "t-1",
            "name": "d",
            "link": thread_link("t-1", "d"),
            "state": "idle",
            "status": "live",
            "cwd": "/work",
            "created_at": "2026-12-14T00:00:00Z",
            "updated_at": Value::Null,
        });
        let mut create_first = row.clone();
        create_first["surface"] = json!("daemon");
        create_first["controls"] = json!([
            "send",
            "read",
            "rename",
            "set_model",
            "set_reasoning",
            "interrupt",
            "close"
        ]);
        create_first["deduplicated"] = json!(false);
        let create_input = json!({ "name": "d", "prompt": "s", "idempotency_key": "o" });
        let create_rec = encode_result("thread_create", &create_first, &create_input);
        assert_eq!(decode_result(&create_rec, &create_input), create_first);

        let archive_input = json!({ "thread": "o", "idempotency_key": "k" });
        let archive_first = json!({
            "kind": "ok",
            "thread": "t-1",
            "name": "o",
            "link": thread_link("t-1", "o"),
            "state": "archived",
            "status": "live",
            "cwd": "/work",
            "created_at": "2026-12-14T00:00:00Z",
            "updated_at": Value::Null,
            "archived": true,
            "surface": "desktop",
            "controls": ["read", "close"],
            "liveness": { "kind": "not_running", "evidence": "holder_confirmed" },
        });
        let archive_rec = encode_result("thread_archive", &archive_first, &archive_input);
        assert_eq!(decode_result(&archive_rec, &archive_input), archive_first);

        let interrupt_input = json!({ "thread": "interrupt-canary", "idempotency_key": "k" });
        let interrupt_first = json!({
            "kind": "ok",
            "thread": "t-1",
            "interrupted": true,
            "background": {
                "status": "stopped",
                "failed": [{ "id": "job-1", "kind": "bash", "reason": "could not stop interrupt-canary" }],
            },
        });
        let stored = encode_result("thread_interrupt", &interrupt_first, &interrupt_input);
        assert!(!stored.to_string().contains("interrupt-canary"), "{stored}");
        assert_eq!(
            stored["background"]["failed"][0]["reason"], "unknown",
            "{stored}"
        );
    }

    #[test]
    fn short_inputs_preserve_closed_fields_across_all_non_read_operations_and_colliding_paths() {
        let base_row = json!({
            "kind": "ok",
            "thread": "t-1",
            "name": "o",
            "link": thread_link("t-1", "o"),
            "state": "idle",
            "status": "live",
            "cwd": "/work",
            "created_at": "2026-12-14T00:00:00Z",
            "updated_at": Value::Null,
        });
        let delivery = json!({
            "kind": "follow_up",
            "queue_position": 1,
            "waiting_on": { "kind": "wake" },
        });
        let model = json!({ "provider": "provider", "id": "model" });
        let mut send_ans = base_row.clone();
        send_ans["delivery"] = delivery.clone();
        send_ans["deduplicated"] = json!(false);
        send_ans["effective_mode"] = json!("follow_up");

        let mut handoff_ans = base_row.clone();
        handoff_ans["delivery"] = delivery;
        handoff_ans["deduplicated"] = json!(false);
        handoff_ans["resolved_by"] = json!("exact_name");

        let mut archive_ans = base_row.clone();
        archive_ans["archived"] = json!(true);

        let mut unload_ans = base_row;
        unload_ans["state"] = json!("inactive");

        let cases = [
            (
                "thread_close",
                json!({ "kind": "ok", "thread": "t-1", "closed": true, "reason": "closed", "dropped_deliveries": ["job-1"] }),
            ),
            ("thread_create", create_answer(queued())),
            ("thread_send", send_ans),
            ("thread_handoff", handoff_ans),
            (
                "thread_interrupt",
                json!({ "kind": "ok", "thread": "t-1", "interrupted": true, "background": { "status": "not_supported" } }),
            ),
            (
                "thread_retract",
                json!({ "kind": "ok", "thread": "t-1", "turn_id": "1", "retracted": false, "reason": "too_late", "status": "completed" }),
            ),
            (
                "thread_rename",
                json!({ "kind": "ok", "thread": "t-1", "name": "o", "alias_scope": "local" }),
            ),
            (
                "thread_set_model",
                json!({ "kind": "ok", "thread": "t-1", "model": model, "model_switch": "applied", "in_effect": { "model": model, "thinking_level": "low" } }),
            ),
            (
                "thread_set_reasoning",
                json!({ "kind": "ok", "thread": "t-1", "level": "low", "scope": "session" }),
            ),
            ("thread_archive", archive_ans),
            ("thread_unload", unload_ans),
            (
                "harnesses",
                json!({ "kind": "ok", "device": "local", "harnesses": [], "rejected": [] }),
            ),
            (
                "devices",
                json!({ "kind": "ok", "transport": "relay", "devices": [] }),
            ),
        ];
        for (operation, answer) in cases {
            let mut expected = answer.clone();
            strip_provenance(&mut expected);
            for input in [
                json!({ "idempotency_key": "k" }),
                json!({ "idempotency_key": "o" }),
                json!({ "thread": "o", "prompt": "w", "name": "o" }),
            ] {
                let record = encode_result(operation, &answer, &input);
                assert_eq!(record["kind"], "ok", "{operation} {input} -> {record}");
                assert_eq!(
                    decode_result(&record, &input),
                    expected,
                    "{operation} {input}"
                );
            }
        }

        let colliding = json!({
            "a.b": "flat-canary",
            "a": { "b": "nested-canary" },
        });
        let answer = json!({
            "kind": "ok",
            "thread": "t-1",
            "name": "flat-canary",
            "alias": "nested-canary",
        });
        let stored = encode_result("thread_rename", &answer, &colliding);
        assert!(!stored.to_string().contains("canary"), "{stored}");
        assert_eq!(decode_result(&stored, &colliding), answer);
    }
}
