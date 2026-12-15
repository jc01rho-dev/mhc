//! senpi `tool-search/activation-history.ts` (senpi#7600): the promotions a session's history holds, folded once per
//! generation by the session itself.
//!
//! The state holds parsed markers only, keyed by promotion identity in first-seen order (v2 by name and registration
//! id, legacy by name), never an entry or its text: a tool result that merely quotes the marker text does not stay
//! resident, and the state grows with distinct promotions rather than with markers written. The session keeps it for
//! as long as its history, so a later extension generation folds only the entries appended since.
use crate::engine::marker::ParsedActivationMarker;
use serde_json::{Value, json};

/// The identity a promotion is remembered by, in first-seen order.
const PROMOTIONS_KEY: &str = "promotions";

/// The fold's `'static` address keys its state in the session's history memo (upstream: the exported reducer object).
/// Nothing is read from it; it exists to be stable, and it is not a zero-sized type so the linker cannot fold its
/// address onto another static's.
pub struct ActivationMarkers {
    pub identity: u8,
}
pub static ACTIVATION_MARKERS: ActivationMarkers = ActivationMarkers { identity: 0 };

/// The key the fold's state lives under: its own address, like a `'static` reducer's.
pub fn activation_markers_key() -> usize {
    std::ptr::from_ref(&ACTIVATION_MARKERS) as usize
}

/// Whether one history entry can hold a marker at all; an entry that cannot is skipped without serializing it.
pub fn may_hold_activation_marker_entry(entry: &Value) -> bool {
    crate::engine::marker_candidates::may_hold_activation_marker(entry)
}

/// The fold's initial state: no promotions.
pub fn activation_markers_initial() -> Value {
    json!({PROMOTIONS_KEY: []})
}

/// Add the promotions one history entry holds. A marker is parsed only from an entry that can hold one, and its
/// identity keys the state, so writing the same promotion twice keeps its first position.
pub fn activation_markers_add(state: &mut Value, entry: &Value) {
    if !may_hold_activation_marker_entry(entry) {
        return;
    }
    for marker in crate::engine::marker::parse_activation_markers(std::slice::from_ref(entry)) {
        match marker {
            ParsedActivationMarker::V2(activations) => {
                for activation in activations {
                    let identity = json!([activation.name, activation.registration_id]);
                    let held = json!({"version": 2, "activations": [{
                        "name": activation.name,
                        "registrationId": activation.registration_id,
                    }]});
                    insert_promotion(state, &identity.to_string(), held);
                }
            }
            ParsedActivationMarker::V1(names) => {
                for name in names {
                    let identity = json!(["legacy", name]);
                    let held = json!({"version": 1, "names": [name]});
                    insert_promotion(state, &identity.to_string(), held);
                }
            }
        }
    }
}

/// Keyed by the promotion's identity: a later marker for the same promotion replaces its parsed form.
fn insert_promotion(state: &mut Value, key: &str, marker: Value) {
    let Some(promotions) = state.get_mut(PROMOTIONS_KEY).and_then(Value::as_array_mut) else {
        return;
    };
    match promotions.iter_mut().find(|held| {
        held.get("key")
            .and_then(Value::as_str)
            .is_some_and(|held| held == key)
    }) {
        Some(existing) => {
            if let Some(existing) = existing.as_object_mut() {
                existing.insert("marker".into(), marker);
            }
        }
        None => promotions.push(json!({"key": key, "marker": marker})),
    }
}

/// The parsed markers the session's fold holds, in first-seen order.
pub fn activation_markers_of(state: &Value) -> Vec<ParsedActivationMarker> {
    state
        .get(PROMOTIONS_KEY)
        .and_then(Value::as_array)
        .map(|promotions| {
            promotions
                .iter()
                .filter_map(|held| held.get("marker"))
                .filter_map(|marker| {
                    serde_json::from_value::<HeldMarker>(marker.clone())
                        .ok()
                        .and_then(HeldMarker::into_parsed)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The on-state shape of a parsed marker; the marker enum itself is not serializable into the memo.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum HeldMarker {
    V2 {
        version: u8,
        activations: Vec<crate::engine::marker::ToolActivationIdentity>,
    },
    V1 {
        version: u8,
        names: Vec<String>,
    },
}

impl HeldMarker {
    fn into_parsed(self) -> Option<ParsedActivationMarker> {
        match self {
            Self::V2 {
                version: 2,
                activations,
            } if !activations.is_empty() => Some(ParsedActivationMarker::V2(activations)),
            Self::V1 { version: 1, names } if !names.is_empty() => {
                Some(ParsedActivationMarker::V1(names))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::marker::{
        LEGACY_TOOL_SEARCH_ACTIVATION_MARKER, ToolActivationIdentity, emit_activation_marker,
    };

    fn fold(entries: &[Value]) -> Value {
        let mut state = activation_markers_initial();
        for entry in entries {
            activation_markers_add(&mut state, entry);
        }
        state
    }

    fn v2(name: &str) -> String {
        emit_activation_marker(&[ToolActivationIdentity {
            name: name.into(),
            registration_id: format!("/ext/{name}"),
        }])
        .expect("marker")
    }

    #[test]
    fn the_fold_keeps_each_promotion_once_in_first_seen_order() {
        let state = fold(&[
            json!({"message": {"content": format!("kept {}", v2("mcp_a"))}}),
            json!({"message": {"content": format!("{LEGACY_TOOL_SEARCH_ACTIVATION_MARKER} mcp_legacy")}}),
            json!({"message": {"content": format!("again {}", v2("mcp_a"))}}),
        ]);
        let markers = activation_markers_of(&state);
        assert_eq!(markers.len(), 2);
        assert!(
            matches!(&markers[0], ParsedActivationMarker::V2(activations)
                if activations.len() == 1 && activations[0].name == "mcp_a")
        );
        assert!(matches!(&markers[1], ParsedActivationMarker::V1(names)
                if names == &vec!["mcp_legacy".to_owned()]));
    }

    #[test]
    fn an_entry_that_cannot_hold_a_marker_adds_nothing() {
        assert!(!may_hold_activation_marker_entry(
            &json!({"text": "[tool_search] activated"})
        ));
        assert!(may_hold_activation_marker_entry(&json!({
            "text": format!("{LEGACY_TOOL_SEARCH_ACTIVATION_MARKER} mcp_a")
        })));
        let state = fold(&[json!({"text": "[tool_search] activated"})]);
        assert!(activation_markers_of(&state).is_empty());
    }

    #[test]
    fn the_state_holds_parsed_promotions_not_the_entries_that_carried_them() {
        let quoted = json!({"content": format!("{}\n{}", v2("mcp_a"), "x".repeat(5000))});
        let state = fold(&[quoted]);
        assert!(
            !state.to_string().contains("xxxxxxxxxx"),
            "an entry never stays resident"
        );
        assert_eq!(activation_markers_of(&state).len(), 1);
    }

    #[test]
    fn the_fold_is_keyed_by_its_own_address() {
        assert_ne!(activation_markers_key(), 0);
        assert_eq!(activation_markers_key(), activation_markers_key());
    }

    #[test]
    fn a_fold_continued_from_a_prior_state_matches_the_whole_fold() {
        let entries = [
            json!({"message": {"content": format!("first {}", v2("mcp_a"))}}),
            json!({"message": {"content": "kept"}}),
            json!({"message": {"content": format!("later {}", v2("mcp_b"))}}),
        ];
        let whole = fold(&entries);
        let mut continued = fold(&entries[..2]);
        for entry in &entries[2..] {
            activation_markers_add(&mut continued, entry);
        }
        assert_eq!(
            continued, whole,
            "the session keeps the state and folds only the entries appended since"
        );
        assert_eq!(activation_markers_of(&continued).len(), 2);
    }
}
