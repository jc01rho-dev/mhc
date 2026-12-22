//! The follow-ups waiting for their own turn, listed on a read (FAP, #15871).
//!
//! Upstream counterpart: `thread/tools/queued-turns.ts`. A read lists the waiting ones from this device's gateway
//! store; a store that cannot be read leaves the read whole and says why, as its parentage does.

use serde_json::Value;

use super::contracts_results::{QueuedTurn, QueuedTurnStatus};
use super::store_api::GatewayStoreApi;
use super::types::{DeliveryRow, DeliveryState, GatewayDeliveryMode};

/// The waiting follow-ups among `rows`: a follow-up row promised a turn id, still queued or admitting, in seq order.
pub fn queued_turns_of(rows: &[DeliveryRow]) -> Vec<QueuedTurn> {
    let mut waiting: Vec<&DeliveryRow> = rows
        .iter()
        .filter(|row| {
            row.mode_requested == GatewayDeliveryMode::FollowUp
                && row.reserved_turn_epoch.is_some()
                && matches!(row.state, DeliveryState::Queued | DeliveryState::Admitting)
        })
        .collect();
    waiting.sort_by_key(|row| row.seq);
    waiting
        .into_iter()
        .map(|row| QueuedTurn {
            turn_id: row.reserved_turn_epoch.expect("filtered").to_string(),
            status: QueuedTurnStatus::Queued,
            delivery_id: row.delivery_id.clone(),
        })
        .collect()
}

/// A read's answer with `queued_turns` when the read thread waits on follow-ups on this device; a store error
/// leaves the read whole and names why.
pub fn with_queued_turns(store: &dyn GatewayStoreApi, read: Value) -> Value {
    let Some(thread) = read
        .get("thread")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return read;
    };
    match store.list(
        Some(&thread),
        None,
        Some(&[DeliveryState::Queued, DeliveryState::Admitting]),
    ) {
        Ok(rows) => {
            let queued = queued_turns_of(&rows);
            if queued.is_empty() {
                return read;
            }
            let mut read = read;
            if let Some(object) = read.as_object_mut() {
                object.insert(
                    "queued_turns".into(),
                    serde_json::to_value(queued).unwrap_or(Value::Null),
                );
            }
            read
        }
        Err(error) => {
            let mut read = read;
            if let Some(object) = read.as_object_mut() {
                object.insert(
                    "queued_turns_error".into(),
                    Value::String(error.to_string()),
                );
            }
            read
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::types::{
        DeliveryRow, EffectiveLane, EnvelopeOrigin, StoredDeliveryEnvelope,
    };

    fn row(
        mode: GatewayDeliveryMode,
        reserved: Option<i64>,
        state: DeliveryState,
        seq: i64,
    ) -> DeliveryRow {
        DeliveryRow {
            delivery_id: format!("d-{seq}"),
            target_durable_id: "dur-peer".into(),
            seq,
            sender: "session:sender".into(),
            sender_turn: None,
            envelope: StoredDeliveryEnvelope {
                provenance: None,
                origin: EnvelopeOrigin::Session {
                    session: "sender".into(),
                },
                actor: String::new(),
                via: Vec::new(),
                root_id: "r-1".into(),
                hop: 0,
                delivery_id: format!("d-{seq}"),
                notice: None,
            },
            body: "hi".into(),
            bytes: 2,
            mode_requested: mode,
            mode_effective: Some(EffectiveLane::FollowUp),
            expected_turn_id: None,
            state,
            reason: None,
            admitted_by: None,
            claimed_at: None,
            attempt: 0,
            admission_kind: None,
            wait_kind: None,
            turn_epoch: None,
            root_id: "r-1".into(),
            hop: 0,
            created_at: 0,
            updated_at: 0,
            expires_at: 0,
            ledger_id: None,
            verbatim_text: None,
            verbatim_display_text: None,
            collapse_key: None,
            reserved_turn_epoch: reserved,
        }
    }

    #[test]
    fn only_waiting_promised_follow_ups_are_listed_in_seq_order() {
        let rows = vec![
            row(
                GatewayDeliveryMode::FollowUp,
                Some(7),
                DeliveryState::Queued,
                3,
            ),
            row(
                GatewayDeliveryMode::FollowUp,
                Some(5),
                DeliveryState::Admitting,
                1,
            ),
            row(
                GatewayDeliveryMode::FollowUp,
                Some(6),
                DeliveryState::Admitted,
                2,
            ),
            row(
                GatewayDeliveryMode::Steer,
                Some(8),
                DeliveryState::Queued,
                4,
            ),
            row(
                GatewayDeliveryMode::FollowUp,
                None,
                DeliveryState::Queued,
                5,
            ),
        ];
        let queued = queued_turns_of(&rows);
        assert_eq!(queued.len(), 2);
        assert_eq!(queued[0].turn_id, "5");
        assert_eq!(queued[1].turn_id, "7");
        assert_eq!(queued[0].delivery_id, "d-1");
        assert_eq!(queued[0].status, QueuedTurnStatus::Queued);
    }
}
