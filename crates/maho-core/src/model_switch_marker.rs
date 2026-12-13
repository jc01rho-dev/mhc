//! Port of senpi packages/coding-agent/src/core/model-switch-marker.ts (senpi#6524).
//!
//! The retry engine can change which model answers mid-run, at a turn start or while the session is
//! idle. Without a note the transcript keeps stating its launch model while another model writes the
//! replies, so every fallback switch and its revert leaves a hidden custom message the answering
//! model reads on its next request (omo#13243).

use maho_agent::harness::messages::{CustomMessage, CustomMessageContent};
use serde_json::{Value, json};

/// Custom type of the context note a fallback switch or its revert leaves for the model.
pub const MODEL_SWITCH_MARKER_TYPE: &str = "model_switch";

/// Why the retry engine changed the answering model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSwitchReason {
    Fallback,
    FallbackRevert,
}

impl ModelSwitchReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fallback => "fallback",
            Self::FallbackRevert => "fallback-revert",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSwitchMarkerDetails {
    /// The `provider/id` in force before the switch; `None` when no model was selected yet.
    pub from: Option<String>,
    pub to: String,
    pub reason: ModelSwitchReason,
}

impl ModelSwitchMarkerDetails {
    fn to_value(&self) -> Value {
        json!({
            "from": self.from,
            "to": self.to,
            "reason": self.reason.as_str(),
        })
    }
}

/// The note the model reads on its next request after the retry engine changed which model answers.
pub fn model_switch_marker(details: &ModelSwitchMarkerDetails, timestamp: i64) -> CustomMessage {
    let from = details.from.as_deref().unwrap_or("the previous model");
    let content = match details.reason {
        ModelSwitchReason::Fallback => format!(
            "[model fallback] {from} failed, so the retry engine moved this session to {}. Replies from here on are written by {}, not {from}, until the session returns to {from}.",
            details.to, details.to
        ),
        ModelSwitchReason::FallbackRevert => format!(
            "[model fallback ended] The session is back on {}; replies are written by {} again.",
            details.to, details.to
        ),
    };
    CustomMessage {
        role: "custom".to_owned(),
        custom_type: MODEL_SWITCH_MARKER_TYPE.to_owned(),
        content: CustomMessageContent::Text(content),
        display: false,
        details: Some(details.to_value()),
        timestamp,
    }
}

/// Switch notes waiting for the next request boundary. A switch can land mid-run, at a turn start or
/// while idle; the note is written right before the next request so the model that answers is the one
/// that reads it.
#[derive(Debug, Clone, Default)]
pub struct PendingModelSwitchMarkers {
    pending: Vec<CustomMessage>,
}

impl PendingModelSwitchMarkers {
    pub fn record(&mut self, details: &ModelSwitchMarkerDetails, timestamp: i64) {
        self.pending.push(model_switch_marker(details, timestamp));
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Hands every pending note to `write`, oldest first, and clears them.
    pub fn flush(&mut self, mut write: impl FnMut(CustomMessage)) {
        let pending = std::mem::take(&mut self.pending);
        for message in pending {
            write(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn details(reason: ModelSwitchReason) -> ModelSwitchMarkerDetails {
        ModelSwitchMarkerDetails {
            from: Some("faux/faux-1".to_owned()),
            to: "faux/faux-2".to_owned(),
            reason,
        }
    }

    fn text(message: &CustomMessage) -> &str {
        match &message.content {
            CustomMessageContent::Text(text) => text,
            CustomMessageContent::Blocks(_) => panic!("the note is plain text"),
        }
    }

    #[test]
    fn the_fallback_note_names_both_models_and_stays_hidden() {
        let message = model_switch_marker(&details(ModelSwitchReason::Fallback), 7);
        assert_eq!(message.custom_type, MODEL_SWITCH_MARKER_TYPE);
        assert!(!message.display);
        assert_eq!(message.timestamp, 7);
        assert!(text(&message).contains("faux/faux-1 failed"));
        assert!(text(&message).contains("written by faux/faux-2"));
        assert_eq!(
            message.details,
            Some(json!({"from": "faux/faux-1", "to": "faux/faux-2", "reason": "fallback"}))
        );
    }

    #[test]
    fn the_revert_note_and_an_unknown_origin_model() {
        let message = model_switch_marker(&details(ModelSwitchReason::FallbackRevert), 1);
        assert!(text(&message).contains("back on faux/faux-2"));
        let unknown = model_switch_marker(
            &ModelSwitchMarkerDetails {
                from: None,
                to: "faux/faux-2".to_owned(),
                reason: ModelSwitchReason::Fallback,
            },
            1,
        );
        assert!(text(&unknown).contains("the previous model failed"));
        assert_eq!(
            unknown.details,
            Some(json!({"from": null, "to": "faux/faux-2", "reason": "fallback"}))
        );
    }

    #[test]
    fn flush_writes_each_pending_note_once_in_order() {
        let mut pending = PendingModelSwitchMarkers::default();
        assert!(pending.is_empty());
        pending.record(&details(ModelSwitchReason::Fallback), 1);
        pending.record(&details(ModelSwitchReason::FallbackRevert), 2);
        let mut written = Vec::new();
        pending.flush(|message| written.push(message.timestamp));
        assert_eq!(written, vec![1, 2]);
        assert!(pending.is_empty());
        pending.flush(|_| panic!("nothing pending"));
    }
}
