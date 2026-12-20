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

/// The template a prompt held behind its thread's engine-turn cap carries (`refusal_texts`).
pub const BEHIND_CAP_GUIDANCE: &str = "control.create_prompt_behind_cap";

/// A repeat's guidance for `id`, rendered again only while the prompt's kind still calls for it.
pub fn repeated_guidance(id: &str, slots: &Slots, recorded: &Map<String, Value>) -> Option<String> {
    let delivery = repeated_prompt_kind(recorded);
    // A prompt held behind its thread's engine-turn cap keeps that guidance while it still waits on the cap.
    if id == BEHIND_CAP_GUIDANCE {
        return (waits_on(delivery) == Some("engine_turn_cap"))
            .then(|| guidance(id, slots))
            .flatten();
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn slot_map(pairs: &[(&str, &str)]) -> Slots {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn a_repeat_keeps_the_queued_guidance_while_the_prompt_waits_on_the_wake() {
        let recorded = json!({
            "delivery": { "kind": "follow_up", "queue_position": 1, "waiting_on": { "kind": "wake" } }
        });
        let recorded = recorded.as_object().expect("an object");
        let slots = slot_map(&[("thread", "dur-on-b"), ("device", "b")]);
        assert_eq!(
            repeated_guidance(
                "control.create_prompt_queued_next_on_device",
                &slots,
                recorded
            )
            .as_deref(),
            Some(
                "The prompt is stored on device b and runs when dur-on-b wakes: do not send it again. Check it with thread_read (tool.thread_read({ thread }) in an eval cell)."
            )
        );
        assert_eq!(
            repeated_guidance(BEHIND_CAP_GUIDANCE, &slots, recorded),
            None
        );
    }

    #[test]
    fn a_repeat_keeps_the_engine_turn_cap_guidance_while_the_prompt_waits_on_the_cap() {
        let recorded = json!({
            "delivery": { "kind": "follow_up", "queue_position": 2, "waiting_on": { "kind": "engine_turn_cap" } }
        });
        let slots = slot_map(&[
            ("thread", "dur-1"),
            ("reason", "user_paused"),
            ("count", "3"),
        ]);
        assert_eq!(
            repeated_guidance(
                BEHIND_CAP_GUIDANCE,
                &slots,
                recorded.as_object().expect("an object")
            )
            .as_deref(),
            Some(
                "The prompt is recorded but dur-1 paused its automatic turns (user_paused at 3): it runs when a person sends it a message or resumes it. Do not send it again; check it with thread_read (tool.thread_read({ thread }) in an eval cell)."
            )
        );
        let started = json!({ "delivery": { "kind": "new_turn", "turn_id": "1" } });
        assert_eq!(
            repeated_guidance(
                BEHIND_CAP_GUIDANCE,
                &slots,
                started.as_object().expect("an object")
            ),
            None
        );
    }
}
