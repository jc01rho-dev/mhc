//! The one producer of a keyed refusal's sentence and of a guidance sentence an ok answer carries (#14951, design lane
//! ruling): each is TEMPLATE DATA with named slots, so the same table renders the first answer, a receipt records the
//! template id and slots the producer attached (each slot by reference when it is a whole input field, never the text),
//! and a repeat renders from the repeating call's own input, byte-equal to the first.
//!
//! Upstream counterpart: `thread/refusal-texts.ts` (the renderer) with the `control.*` entries of
//! `thread/control/refusal-texts.ts` this build renders. Upstream keeps a rendered failure's or object's template out of
//! band in a `WeakMap`; here it rides inside the answer under a key no JSON caller can write (`\u{0}`-prefixed, like
//! `tool_receipts::THROWN_KEY`), and the receipt wrapper takes it off before the answer leaves (`strip_provenance`).

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::thread::errors::{ThreadToolFailure, thread_tool_failure};

/// A template's slot values by name.
pub type Slots = BTreeMap<String, String>;

/// One template: a refusal (code, message, next action) or a guidance sentence an ok answer carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateText {
    Refusal {
        code: &'static str,
        /// `{slot}` fills a value; `{{` and `}}` are literal braces.
        message: &'static str,
        next_action: &'static str,
    },
    Guidance {
        /// `{slot}` fills a value; `{{` and `}}` are literal braces.
        guidance: &'static str,
    },
}

/// The `control.*` templates this build renders.
pub const CONTROL_TEXTS: &[(&str, TemplateText)] = &[
    (
        "control.receipt_recovery_full",
        TemplateText::Refusal {
            code: "overloaded",
            message: "{max_keys} earlier calls on this surface failed before the gateway store answered and may still need recovering; nothing ran.",
            next_action: "Retry those calls under their own idempotency keys, then retry this one.",
        },
    ),
    (
        "control.create_prompt_queued_next",
        TemplateText::Guidance {
            guidance: "The prompt is stored and runs when {thread} wakes: do not send it again. Check it with thread_read (tool.thread_read({{ thread }}) in an eval cell).",
        },
    ),
    (
        "control.create_prompt_queued_next_on_device",
        TemplateText::Guidance {
            guidance: "The prompt is stored on device {device} and runs when {thread} wakes: do not send it again. Check it with thread_read (tool.thread_read({{ thread }}) in an eval cell).",
        },
    ),
    (
        "control.create_prompt_behind_cap",
        TemplateText::Guidance {
            guidance: "The prompt is recorded but {thread} paused its automatic turns ({reason} at {count}): it runs when a person sends it a message or resumes it. Do not send it again; check it with thread_read (tool.thread_read({{ thread }}) in an eval cell).",
        },
    ),
];

/// The key a failure rendered by [`refusal_result`] carries its template id and slots under, inside its `error` object.
pub const PROVENANCE_KEY: &str = "\u{0}provenance";
/// The key an object [`with_guidance`] rendered carries its guided field, template id and slots under.
pub const GUIDED_KEY: &str = "\u{0}guided";

/// Where a failure came from, when [`refusal_result`] produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusalProvenance {
    pub id: String,
    pub slots: Slots,
}

/// Which field of an object [`with_guidance`] rendered, with its template and slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guided {
    pub field: String,
    pub id: String,
    pub slots: Slots,
}

/// The template `id` names, when this build has it.
pub fn template(id: &str) -> Option<TemplateText> {
    CONTROL_TEXTS
        .iter()
        .find(|(known, _)| *known == id)
        .map(|(_, text)| *text)
}

/// `template` with each `{slot}` filled; `{{` and `}}` are literal braces. A slot with no value stays as written.
pub fn fill(template: &str, slots: &Slots) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find(|character: char| character == '{' || character == '}') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        if tail.starts_with("{{") {
            out.push('{');
            rest = &tail[2..];
            continue;
        }
        if tail.starts_with("}}") {
            out.push('}');
            rest = &tail[2..];
            continue;
        }
        if tail.starts_with('{')
            && let Some(end) = tail.find('}')
            && end > 1
            && tail[1..end]
                .chars()
                .all(|character| character.is_ascii_lowercase() || character == '_')
        {
            match slots.get(&tail[1..end]) {
                Some(value) => out.push_str(value),
                None => out.push_str(&tail[..=end]),
            }
            rest = &tail[end + 1..];
            continue;
        }
        out.push_str(&tail[..1]);
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

/// A guidance sentence, rendered from its template: the one producer of that sentence. `None` for an id that names no
/// guidance template of this build.
pub fn guidance(id: &str, slots: &Slots) -> Option<String> {
    match template(id)? {
        TemplateText::Guidance { guidance } => Some(fill(guidance, slots)),
        TemplateText::Refusal { .. } => None,
    }
}

fn slots_json(slots: &Slots) -> Value {
    Value::Object(
        slots
            .iter()
            .map(|(name, value)| (name.clone(), Value::String(value.clone())))
            .collect(),
    )
}

fn slots_of(value: Option<&Value>) -> Slots {
    value
        .and_then(Value::as_object)
        .map(|slots| {
            slots
                .iter()
                .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// `object` with `field` set to the guidance `id` renders, the template and slots kept for a receipt to record. An id
/// that names no guidance template leaves `object` as it was.
pub fn with_guidance(
    mut object: Map<String, Value>,
    field: &str,
    id: &str,
    slots: &Slots,
) -> Map<String, Value> {
    let Some(text) = guidance(id, slots) else {
        return object;
    };
    object.insert(field.to_owned(), Value::String(text));
    object.insert(
        GUIDED_KEY.to_owned(),
        json!({ "field": field, "id": id, "slots": slots_json(slots) }),
    );
    object
}

/// Which field of `object` guidance rendered, with its template and slots; none for any other object.
pub fn guidance_of(object: &Map<String, Value>) -> Option<Guided> {
    let guided = object.get(GUIDED_KEY)?.as_object()?;
    Some(Guided {
        field: guided.get("field")?.as_str()?.to_owned(),
        id: guided.get("id")?.as_str()?.to_owned(),
        slots: slots_of(guided.get("slots")),
    })
}

/// A refusal's first answer: the one producer of its sentence.
///
/// # Panics
/// When `id` names no refusal template of this build, as an unknown code panics in `thread_tool_failure`: the ids are
/// this module's own constants.
pub fn refusal(id: &str, slots: &Slots, details: Option<Value>) -> ThreadToolFailure {
    match template(id) {
        Some(TemplateText::Refusal {
            code,
            message,
            next_action,
        }) => thread_tool_failure(
            code,
            fill(message, slots),
            fill(next_action, slots),
            details,
        ),
        _ => panic!("unknown refusal template: {id}"),
    }
}

/// [`refusal`] as an error answer whose failure carries its template and slots for a receipt to record.
pub fn refusal_result(id: &str, slots: &Slots, details: Option<Value>) -> Value {
    let failure = refusal(id, slots, details);
    let mut error = serde_json::to_value(&failure).unwrap_or(Value::Null);
    if let Some(object) = error.as_object_mut() {
        object.insert(
            PROVENANCE_KEY.to_owned(),
            json!({ "id": id, "slots": slots_json(slots) }),
        );
    }
    json!({ "kind": "error", "error": error })
}

/// Where the failure `error` came from, when [`refusal_result`] produced it; a failure built any other way has none.
pub fn provenance_of(error: &Value) -> Option<RefusalProvenance> {
    let made = error.get(PROVENANCE_KEY)?.as_object()?;
    Some(RefusalProvenance {
        id: made.get("id")?.as_str()?.to_owned(),
        slots: slots_of(made.get("slots")),
    })
}

/// `value` with every template record taken off, at any depth: what an answer carries when it leaves.
pub fn strip_provenance(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.remove(PROVENANCE_KEY);
            object.remove(GUIDED_KEY);
            for item in object.values_mut() {
                strip_provenance(item);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_provenance(item);
            }
        }
        _ => {}
    }
}

/// A repeat of a refusal: its template filled again; a code with no template (or a template this build does not have)
/// answers fixed text for its code.
pub fn replay_refusal(
    code: &str,
    id: Option<&str>,
    slots: &Slots,
    details: Option<Value>,
) -> ThreadToolFailure {
    if let Some(id) = id
        && let Some(TemplateText::Refusal { code: known, .. }) = template(id)
        && known == code
    {
        return refusal(id, slots, details);
    }
    let code = if crate::thread::errors::is_thread_error_code(code) {
        code
    } else {
        "internal_error"
    };
    thread_tool_failure(
        code,
        format!("The first call under this idempotency key was refused with {code}."),
        "Retry with a new idempotency_key after addressing the refusal.",
        details,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots(pairs: &[(&str, &str)]) -> Slots {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn the_guidance_templates_render_the_hand_built_sentences_byte_for_byte() {
        assert_eq!(
            guidance(
                "control.create_prompt_queued_next",
                &slots(&[("thread", "dur-1")])
            )
            .as_deref(),
            Some(
                "The prompt is stored and runs when dur-1 wakes: do not send it again. Check it with thread_read (tool.thread_read({ thread }) in an eval cell)."
            )
        );
        assert_eq!(
            guidance(
                "control.create_prompt_queued_next_on_device",
                &slots(&[("thread", "dur-on-b"), ("device", "b")])
            )
            .as_deref(),
            Some(
                "The prompt is stored on device b and runs when dur-on-b wakes: do not send it again. Check it with thread_read (tool.thread_read({ thread }) in an eval cell)."
            )
        );
    }

    #[test]
    fn a_rendered_refusal_carries_its_template_and_a_replay_renders_it_again() {
        let first = refusal_result(
            "control.receipt_recovery_full",
            &slots(&[("max_keys", "2")]),
            Some(json!({ "budget": "receipt_recovery", "max_keys": 2 })),
        );
        let made = provenance_of(&first["error"]).expect("the provenance");
        assert_eq!(made.id, "control.receipt_recovery_full");
        let again = replay_refusal(
            "overloaded",
            Some(&made.id),
            &made.slots,
            Some(json!({ "budget": "receipt_recovery", "max_keys": 2 })),
        );
        let mut stripped = first.clone();
        strip_provenance(&mut stripped);
        assert_eq!(
            stripped,
            json!({ "kind": "error", "error": serde_json::to_value(&again).expect("json") })
        );
        let fixed = replay_refusal("not_found", None, &Slots::new(), None);
        assert_eq!(
            fixed.message,
            "The first call under this idempotency key was refused with not_found."
        );
    }
}
