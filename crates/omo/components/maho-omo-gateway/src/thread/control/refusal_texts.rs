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

const UNREACHABLE_NEXT: &str = "Start omo on that device (an omo session, or omo daemon run), or create the thread on another device.";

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
    (
        "control.create_alias_failed_after_prompt_taken",
        TemplateText::Refusal {
            code: "alias_taken",
            message: "{cause} Thread {thread} exists and its first prompt was already delivered{receipt}: {delivery}.",
            next_action: "Do not send the first prompt again. Once the cause above is fixed, set the alias in an eval cell with thread_rename: tool.thread_rename({{ thread: \"{thread}\", alias, all_scope: true }}). Choose another alias; the holder is named in details.",
        },
    ),
    (
        "control.create_alias_failed_after_prompt_invalid",
        TemplateText::Refusal {
            code: "invalid_arguments",
            message: "{cause} Thread {thread} exists and its first prompt was already delivered{receipt}: {delivery}.",
            next_action: "Do not send the first prompt again. Once the cause above is fixed, set the alias in an eval cell with thread_rename: tool.thread_rename({{ thread: \"{thread}\", alias, all_scope: true }}). Use 1-64 visible characters that do not look like a session id.",
        },
    ),
    (
        "control.create_alias_failed_after_prompt_not_found",
        TemplateText::Refusal {
            code: "not_found",
            message: "{cause} Thread {thread} exists and its first prompt was already delivered{receipt}: {delivery}.",
            next_action: "Do not send the first prompt again. Once the cause above is fixed, set the alias in an eval cell with thread_rename: tool.thread_rename({{ thread: \"{thread}\", alias, all_scope: true }}). Call thread_list (tool.thread_list() in an eval cell) to see the threads and their aliases.",
        },
    ),
    (
        "control.create_alias_failed_after_prompt_unavailable",
        TemplateText::Refusal {
            code: "device_unavailable",
            message: "{cause} Thread {thread} exists and its first prompt was already delivered{receipt}: {delivery}.",
            next_action: "Do not send the first prompt again. Once the cause above is fixed, set the alias in an eval cell with thread_rename: tool.thread_rename({{ thread: \"{thread}\", alias, all_scope: true }}). Retry when the account service is reachable.",
        },
    ),
    (
        "control.relay_made_unowned",
        TemplateText::Refusal {
            code: "device_unavailable",
            message: "Device {device} made thread {thread}, but its route does not reach it ({reason}), and its open named no routing id to end it by: it is left with no live owner.",
            next_action: UNREACHABLE_NEXT,
        },
    ),
    (
        "control.relay_made_unowned_worktree",
        TemplateText::Refusal {
            code: "device_unavailable",
            message: "Device {device} made thread {thread}, but its route does not reach it ({reason}), and its open named no routing id to end it by: it is left with no live owner. The worktree {worktree} made for it is still on that device.",
            next_action: UNREACHABLE_NEXT,
        },
    ),
    (
        "control.relay_made_end_failed",
        TemplateText::Refusal {
            code: "device_unavailable",
            message: "Device {device} made thread {thread}, but its route does not reach it ({reason}), and ending it there failed: it is left with no live owner.",
            next_action: UNREACHABLE_NEXT,
        },
    ),
    (
        "control.relay_made_end_failed_worktree",
        TemplateText::Refusal {
            code: "device_unavailable",
            message: "Device {device} made thread {thread}, but its route does not reach it ({reason}), and ending it there failed: it is left with no live owner. The worktree {worktree} made for it is still on that device.",
            next_action: UNREACHABLE_NEXT,
        },
    ),
    (
        "control.relay_open_unreachable",
        TemplateText::Refusal {
            code: "device_unavailable",
            message: "Device {device} took the open, but its route does not reach the session it made ({reason}): no thread host there that this account reaches takes new threads. Nothing was left behind.",
            next_action: UNREACHABLE_NEXT,
        },
    ),
    (
        "control.relay_open_unreachable_worktree",
        TemplateText::Refusal {
            code: "device_unavailable",
            message: "Device {device} took the open, but its route does not reach the session it made ({reason}): no thread host there that this account reaches takes new threads. The worktree {worktree} made for it is still on that device.",
            next_action: UNREACHABLE_NEXT,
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
    while let Some(start) = rest.find(['{', '}']) {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        if let Some(stripped) = tail.strip_prefix("{{") {
            out.push('{');
            rest = stripped;
            continue;
        }
        if let Some(stripped) = tail.strip_prefix("}}") {
            out.push('}');
            rest = stripped;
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
        }) => {
            let mut failure = thread_tool_failure(
                code,
                fill(message, slots),
                fill(next_action, slots),
                details,
            );
            failure.template = Some((id.to_owned(), slots.clone()));
            failure
        }
        _ => panic!("unknown refusal template: {id}"),
    }
}

/// Serializes `failure` as an error answer, carrying its template provenance under [`PROVENANCE_KEY`] when [`refusal`]
/// built it so `ToolReceipts` can record the template and strip the internal key before returning.
pub fn error_value(failure: ThreadToolFailure) -> Value {
    let template = failure.template.clone();
    let mut error = serde_json::to_value(&failure).unwrap_or(Value::Null);
    if let Some((id, slots)) = template
        && let Some(object) = error.as_object_mut()
    {
        object.insert(
            PROVENANCE_KEY.to_owned(),
            json!({ "id": id, "slots": slots_json(&slots) }),
        );
    }
    json!({ "kind": "error", "error": error })
}

/// [`refusal`] as an error answer whose failure carries its template and slots for a receipt to record.
pub fn refusal_result(id: &str, slots: &Slots, details: Option<Value>) -> Value {
    error_value(refusal(id, slots, details))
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

    // Goldens for the control.* templates (#14951): each expected message and next_action is the sentence its call site
    // built by hand before the migration, copied from that code with the slot values substituted, so a template that
    // drifts by one byte from what the thread tools answered fails here.
    struct Golden {
        id: &'static str,
        slots: &'static [(&'static str, &'static str)],
        message: &'static str,
        next: &'static str,
    }

    struct GuidanceGolden {
        id: &'static str,
        slots: &'static [(&'static str, &'static str)],
        text: &'static str,
    }

    fn slots(pairs: &[(&str, &str)]) -> Slots {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    const ALIAS_SLOTS: &[(&str, &str)] = &[
        ("cause", "alias registry failed."),
        ("thread", "dur-9"),
        ("receipt", " (delivery d-1)"),
        ("delivery", "started"),
    ];

    const GOLDENS: &[Golden] = &[
        Golden {
            id: "control.receipt_recovery_full",
            slots: &[("max_keys", "2")],
            message: "2 earlier calls on this surface failed before the gateway store answered and may still need recovering; nothing ran.",
            next: "Retry those calls under their own idempotency keys, then retry this one.",
        },
        Golden {
            id: "control.create_alias_failed_after_prompt_taken",
            slots: ALIAS_SLOTS,
            message: "alias registry failed. Thread dur-9 exists and its first prompt was already delivered (delivery d-1): started.",
            next: "Do not send the first prompt again. Once the cause above is fixed, set the alias in an eval cell with thread_rename: tool.thread_rename({ thread: \"dur-9\", alias, all_scope: true }). Choose another alias; the holder is named in details.",
        },
        Golden {
            id: "control.create_alias_failed_after_prompt_invalid",
            slots: ALIAS_SLOTS,
            message: "alias registry failed. Thread dur-9 exists and its first prompt was already delivered (delivery d-1): started.",
            next: "Do not send the first prompt again. Once the cause above is fixed, set the alias in an eval cell with thread_rename: tool.thread_rename({ thread: \"dur-9\", alias, all_scope: true }). Use 1-64 visible characters that do not look like a session id.",
        },
        Golden {
            id: "control.create_alias_failed_after_prompt_not_found",
            slots: ALIAS_SLOTS,
            message: "alias registry failed. Thread dur-9 exists and its first prompt was already delivered (delivery d-1): started.",
            next: "Do not send the first prompt again. Once the cause above is fixed, set the alias in an eval cell with thread_rename: tool.thread_rename({ thread: \"dur-9\", alias, all_scope: true }). Call thread_list (tool.thread_list() in an eval cell) to see the threads and their aliases.",
        },
        Golden {
            id: "control.create_alias_failed_after_prompt_unavailable",
            slots: ALIAS_SLOTS,
            message: "alias registry failed. Thread dur-9 exists and its first prompt was already delivered (delivery d-1): started.",
            next: "Do not send the first prompt again. Once the cause above is fixed, set the alias in an eval cell with thread_rename: tool.thread_rename({ thread: \"dur-9\", alias, all_scope: true }). Retry when the account service is reachable.",
        },
        Golden {
            id: "control.relay_made_unowned",
            slots: &[
                ("device", "b"),
                ("thread", "dur-1"),
                ("reason", "route_unlisted"),
            ],
            message: "Device b made thread dur-1, but its route does not reach it (route_unlisted), and its open named no routing id to end it by: it is left with no live owner.",
            next: UNREACHABLE_NEXT,
        },
        Golden {
            id: "control.relay_made_unowned_worktree",
            slots: &[
                ("device", "b"),
                ("thread", "dur-1"),
                ("reason", "route_unlisted"),
                ("worktree", "/w/wt"),
            ],
            message: "Device b made thread dur-1, but its route does not reach it (route_unlisted), and its open named no routing id to end it by: it is left with no live owner. The worktree /w/wt made for it is still on that device.",
            next: UNREACHABLE_NEXT,
        },
        Golden {
            id: "control.relay_made_end_failed",
            slots: &[
                ("device", "b"),
                ("thread", "dur-1"),
                ("reason", "route_unlisted"),
            ],
            message: "Device b made thread dur-1, but its route does not reach it (route_unlisted), and ending it there failed: it is left with no live owner.",
            next: UNREACHABLE_NEXT,
        },
        Golden {
            id: "control.relay_made_end_failed_worktree",
            slots: &[
                ("device", "b"),
                ("thread", "dur-1"),
                ("reason", "route_unlisted"),
                ("worktree", "/w/wt"),
            ],
            message: "Device b made thread dur-1, but its route does not reach it (route_unlisted), and ending it there failed: it is left with no live owner. The worktree /w/wt made for it is still on that device.",
            next: UNREACHABLE_NEXT,
        },
        Golden {
            id: "control.relay_open_unreachable",
            slots: &[("device", "b"), ("reason", "route_unlisted")],
            message: "Device b took the open, but its route does not reach the session it made (route_unlisted): no thread host there that this account reaches takes new threads. Nothing was left behind.",
            next: UNREACHABLE_NEXT,
        },
        Golden {
            id: "control.relay_open_unreachable_worktree",
            slots: &[
                ("device", "b"),
                ("reason", "route_unlisted"),
                ("worktree", "/w/wt"),
            ],
            message: "Device b took the open, but its route does not reach the session it made (route_unlisted): no thread host there that this account reaches takes new threads. The worktree /w/wt made for it is still on that device.",
            next: UNREACHABLE_NEXT,
        },
    ];

    const GUIDANCE_GOLDENS: &[GuidanceGolden] = &[
        GuidanceGolden {
            id: "control.create_prompt_queued_next",
            slots: &[("thread", "dur-1")],
            text: "The prompt is stored and runs when dur-1 wakes: do not send it again. Check it with thread_read (tool.thread_read({ thread }) in an eval cell).",
        },
        GuidanceGolden {
            id: "control.create_prompt_queued_next_on_device",
            slots: &[("thread", "dur-on-b"), ("device", "b")],
            text: "The prompt is stored on device b and runs when dur-on-b wakes: do not send it again. Check it with thread_read (tool.thread_read({ thread }) in an eval cell).",
        },
        GuidanceGolden {
            id: "control.create_prompt_behind_cap",
            slots: &[
                ("thread", "dur-on-b"),
                ("reason", "cap-per-resume-window"),
                ("count", "8"),
            ],
            text: "The prompt is recorded but dur-on-b paused its automatic turns (cap-per-resume-window at 8): it runs when a person sends it a message or resumes it. Do not send it again; check it with thread_read (tool.thread_read({ thread }) in an eval cell).",
        },
    ];

    #[test]
    fn every_guidance_template_renders_the_hand_built_sentence_byte_for_byte() {
        for golden in GUIDANCE_GOLDENS {
            let rendered = guidance(golden.id, &slots(golden.slots));
            assert_eq!(rendered.as_deref(), Some(golden.text), "{}", golden.id);
        }
    }

    #[test]
    fn every_refusal_template_renders_the_hand_built_sentence_byte_for_byte() {
        for golden in GOLDENS {
            let slots = slots(golden.slots);
            let rendered = refusal_result(golden.id, &slots, None);
            let made = provenance_of(&rendered["error"]).expect("the provenance");
            assert_eq!(made.id, golden.id);
            assert_eq!(made.slots, slots);
            let failure = refusal(golden.id, &slots, None);
            assert_eq!(failure.message, golden.message, "{}", golden.id);
            assert_eq!(failure.next_action, golden.next, "{}", golden.id);
            let Some(TemplateText::Refusal { code, .. }) = template(golden.id) else {
                panic!("{} is no refusal template", golden.id);
            };
            assert_eq!(failure.code.as_str(), code, "{}", golden.id);
        }
    }

    #[test]
    fn every_control_template_has_one_golden() {
        let mut covered: Vec<&str> = GOLDENS
            .iter()
            .map(|golden| golden.id)
            .chain(GUIDANCE_GOLDENS.iter().map(|golden| golden.id))
            .collect();
        covered.sort_unstable();
        let mut declared: Vec<&str> = CONTROL_TEXTS.iter().map(|(id, _)| *id).collect();
        declared.sort_unstable();
        assert_eq!(covered, declared);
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

    #[test]
    fn a_slot_value_that_looks_like_a_template_is_inserted_as_it_is_never_filled_again() {
        let thread = "{thread} {{x}} {level}";
        let mut slots = Slots::new();
        slots.insert("cause".to_owned(), "alias registry failed.".to_owned());
        slots.insert("thread".to_owned(), thread.to_owned());
        slots.insert("receipt".to_owned(), String::new());
        slots.insert("delivery".to_owned(), "started".to_owned());
        let alias = refusal(
            "control.create_alias_failed_after_prompt_taken",
            &slots,
            None,
        );
        assert_eq!(
            alias.message,
            format!(
                "alias registry failed. Thread {thread} exists and its first prompt was already delivered: started."
            )
        );
        assert_eq!(
            alias.next_action,
            format!(
                "Do not send the first prompt again. Once the cause above is fixed, set the alias in an eval cell with thread_rename: tool.thread_rename({{ thread: \"{thread}\", alias, all_scope: true }}). Choose another alias; the holder is named in details."
            )
        );
    }
}
