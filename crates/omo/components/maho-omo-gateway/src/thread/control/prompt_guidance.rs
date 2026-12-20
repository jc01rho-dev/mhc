//! The guidance a create's first prompt carries, as a template a receipt records (#14951).
//!
//! Upstream counterpart: `thread/control/prompt-guidance.ts`. A delivery kind is read in this build's names: a prompt
//! that waits is `follow_up` (FAP, #16509), and `queued`, the name a receipt an older build completed carries, reads the
//! same.

use serde_json::{Map, Value};

use super::refusal_texts::{Slots, guidance};

/// A guidance template with its slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guidance {
    pub id: &'static str,
    pub slots: Slots,
}

/// The delivery a repeated create reports for its first prompt: the recorded one (slice D1, #14941, changes this one
/// function to ask the holder for the prompt's current kind).
fn repeated_prompt_kind(recorded: &Map<String, Value>) -> Option<&Value> {
    recorded.get("delivery")
}

/// Whether `delivery` waits behind its thread, and on what.
fn waits_on(delivery: Option<&Value>) -> Option<&str> {
    let delivery = delivery?;
    let kind = delivery.get("kind").and_then(Value::as_str)?;
    if kind != "follow_up" && kind != "queued" {
        return None;
    }
    delivery
        .get("waiting_on")
        .and_then(|wait| wait.get("kind"))
        .and_then(Value::as_str)
}

/// The do-not-resend guidance of a prompt its thread holds until it wakes; none for any other delivery.
pub fn queued_prompt_guidance(
    delivery: Option<&Value>,
    thread: &str,
    device: Option<&str>,
) -> Option<Guidance> {
    if waits_on(delivery) != Some("wake") {
        return None;
    }
    let mut slots = Slots::new();
    slots.insert("thread".to_owned(), thread.to_owned());
    Some(match device {
        None => Guidance {
            id: "control.create_prompt_queued_next",
            slots,
        },
        Some(device) => {
            slots.insert("device".to_owned(), device.to_owned());
            Guidance {
                id: "control.create_prompt_queued_next_on_device",
                slots,
            }
        }
    })
}

/// A repeat's guidance for `id`, rendered again only while the prompt's kind still calls for it.
pub fn repeated_guidance(id: &str, slots: &Slots, recorded: &Map<String, Value>) -> Option<String> {
    let delivery = repeated_prompt_kind(recorded);
    let again = queued_prompt_guidance(
        delivery,
        slots.get("thread").map(String::as_str).unwrap_or_default(),
        slots.get("device").map(String::as_str),
    )?;
    if again.id != id {
        return None;
    }
    guidance(id, slots)
}
