//! `thread_retract`: withdraw a queued follow-up by its promised turn id (FAP, #15871).
//!
//! Upstream counterpart: `thread/control/retract.ts`. The retract and the receiver's drain take a queued row by the
//! same claim (`refuse_queued` refuses only a row still queued), so exactly one of them gets it: a turn that started
//! first answers `too_late` with its status. Only the follow-up's own sender may withdraw it.

use serde_json::{Value, json};

use crate::thread::contracts_results::ThreadRetractOk;
use crate::thread::errors::thread_tool_failure;
use crate::thread::store_api::GatewayStoreApi;
use crate::thread::types::{DeliveryRow, DeliveryState, RefusalReason};

use super::operations::error_json;

fn status_of(row: &DeliveryRow) -> &'static str {
    match row.state {
        DeliveryState::Queued => "queued",
        DeliveryState::Admitting | DeliveryState::Admitted | DeliveryState::Uncertain => "running",
        DeliveryState::Applied => "completed",
        DeliveryState::Refused => "canceled",
    }
}

fn answer(thread: &str, turn_id: &str, retracted: bool, latest: &DeliveryRow) -> Value {
    let mut value = serde_json::to_value(ThreadRetractOk {
        thread: thread.to_owned(),
        turn_id: turn_id.to_owned(),
        retracted,
        reason: if retracted { "retracted" } else { "too_late" }.to_owned(),
        status: status_of(latest).to_owned(),
    })
    .unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert("kind".into(), json!("ok"));
    }
    value
}

/// Withdraws a follow-up that has not started its turn. `sender` is the caller's sender principal, as its own
/// sends recorded it (`session:<durable id>`).
pub fn retract_queued_turn(
    store: &dyn GatewayStoreApi,
    thread: &str,
    turn_id: &str,
    sender: &str,
) -> Result<Value, crate::thread::store_ops::StoreError> {
    let rows = store.list(Some(thread), None, None)?;
    let row = rows.iter().find(|candidate| {
        candidate
            .reserved_turn_epoch
            .is_some_and(|epoch| epoch.to_string() == turn_id)
    });
    // FAP: a steer joined the running turn, so there is no queued turn to withdraw; interrupting it is the remedy.
    if row.is_none()
        && rows.iter().any(|candidate| {
            candidate.admission_kind.as_deref() == Some("steered")
                && candidate
                    .turn_epoch
                    .is_some_and(|epoch| epoch.to_string() == turn_id)
        })
    {
        return Ok(error_json(thread_tool_failure(
            "invalid_arguments",
            format!("Turn {turn_id} of thread {thread} is a steer, not a queued turn."),
            "A steer goes into the running turn: interrupt that turn instead (tool.thread_interrupt({ thread, turn_id }) in an eval cell).",
            Some(
                json!({ "thread": thread, "turn_id": turn_id, "reason": "steer_not_retractable" }),
            ),
        )));
    }
    let Some(row) = row else {
        return Ok(error_json(thread_tool_failure(
            "not_found",
            format!("Thread {thread} holds no follow-up promised turn {turn_id}."),
            "Read the thread (tool.thread_read() in an eval cell): queued_turns lists the turns that can still be withdrawn.",
            Some(json!({ "thread": thread, "turn_id": turn_id })),
        )));
    };
    if row.sender != sender {
        return Ok(error_json(thread_tool_failure(
            "scope_denied",
            format!(
                "Turn {turn_id} of thread {thread} was queued by another sender; only its sender can withdraw it."
            ),
            "Ask the session that sent it to withdraw it, or interrupt the turn once it starts.",
            Some(json!({ "thread": thread, "turn_id": turn_id, "reason": "not_sender" })),
        )));
    }
    if store.refuse_queued(store.now(), &row.delivery_id, RefusalReason::Retracted)? {
        let mut refused = row.clone();
        refused.state = DeliveryState::Refused;
        return Ok(answer(thread, turn_id, true, &refused));
    }
    let latest = store
        .delivery_view(&row.delivery_id)?
        .map(|view| view.row)
        .unwrap_or_else(|| row.clone());
    let retracted =
        latest.state == DeliveryState::Refused && latest.reason.as_deref() == Some("retracted");
    Ok(answer(thread, turn_id, retracted, &latest))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::thread::store::{GatewayStoreOptions, create_gateway_store};
    use crate::thread::store_api::GatewayStoreApi;
    use crate::thread::types::{
        DeliveryRow, EnqueueOutcome, EnqueueRequest, EnvelopeOrigin, GatewayDeliveryMode,
        Provenance, ReceiptRef,
    };

    use super::retract_queued_turn;

    fn store() -> (tempfile::TempDir, Arc<dyn GatewayStoreApi>) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store: Arc<dyn GatewayStoreApi> = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        (dir, store)
    }

    fn enqueue_follow_up(store: &dyn GatewayStoreApi, id: &str, sender: &str) -> DeliveryRow {
        let outcome = store
            .enqueue(&EnqueueRequest {
                provenance: Provenance {
                    workspace: "w".into(),
                    project: "p".into(),
                    lane: None,
                    session: None,
                },
                now: 1_000,
                delivery_id: id.into(),
                target_durable_id: "receiver".into(),
                sender_principal: sender.into(),
                rate_principal: None,
                sender_node: "sender".into(),
                sender_turn: None,
                cause_delivery_id: None,
                claimed_root_id: None,
                origin: EnvelopeOrigin::Session {
                    session: "sender".into(),
                },
                actor: "planner".into(),
                body: id.into(),
                mode: GatewayDeliveryMode::FollowUp,
                expected_turn_id: None,
                receipt: ReceiptRef {
                    idempotency_key: id.into(),
                    args_hash: id.into(),
                },
                endpoint_kind: None,
                collapse_key: None,
                notice: None,
            })
            .expect("enqueue");
        match outcome {
            EnqueueOutcome::Inserted { row, .. } => *row,
            other => panic!("expected inserted, got {other:?}"),
        }
    }

    #[test]
    fn only_the_follow_ups_own_sender_can_withdraw_it() {
        let (_dir, store) = store();
        let row = enqueue_follow_up(store.as_ref(), "d-1", "session:sender");
        let turn_id = row.reserved_turn_epoch.expect("promised").to_string();

        let intruder =
            retract_queued_turn(store.as_ref(), "receiver", &turn_id, "session:intruder")
                .expect("retract");
        assert_eq!(intruder["kind"], "error");
        assert_eq!(intruder["error"]["code"], "scope_denied");
        assert_eq!(intruder["error"]["details"]["reason"], "not_sender");

        let withdrawn = retract_queued_turn(store.as_ref(), "receiver", &turn_id, "session:sender")
            .expect("retract");
        assert_eq!(withdrawn["kind"], "ok");
        assert_eq!(withdrawn["retracted"], true);
        assert_eq!(withdrawn["reason"], "retracted");
        assert_eq!(withdrawn["status"], "canceled");
    }

    #[test]
    fn a_second_retract_of_the_same_turn_is_idempotent_canceled() {
        let (_dir, store) = store();
        let row = enqueue_follow_up(store.as_ref(), "d-1", "session:sender");
        let turn_id = row.reserved_turn_epoch.expect("promised").to_string();

        let first = retract_queued_turn(store.as_ref(), "receiver", &turn_id, "session:sender")
            .expect("retract");
        assert_eq!(first["retracted"], true);

        let second = retract_queued_turn(store.as_ref(), "receiver", &turn_id, "session:sender")
            .expect("retract");
        assert_eq!(second["kind"], "ok");
        assert_eq!(
            second["retracted"], true,
            "re-retract reads the refused row"
        );
        assert_eq!(second["status"], "canceled");
    }

    #[test]
    fn a_turn_that_already_started_answers_too_late() {
        let (_dir, store) = store();
        let row = enqueue_follow_up(store.as_ref(), "d-1", "session:sender");
        let turn_id = row.reserved_turn_epoch.expect("promised").to_string();
        // The drain claimed the row: the retract loses the race and reports its running status.
        store
            .claim(&crate::thread::types::ClaimRequest {
                now: 1_001,
                delivery_id: "d-1".into(),
                incarnation: None,
                self_identity: store.identity().expect("identity"),
                lane: crate::thread::types::EffectiveLane::Start,
            })
            .expect("claim");

        let answer = retract_queued_turn(store.as_ref(), "receiver", &turn_id, "session:sender")
            .expect("retract");
        assert_eq!(answer["kind"], "ok");
        assert_eq!(answer["retracted"], false);
        assert_eq!(answer["reason"], "too_late");
        assert_eq!(answer["status"], "running");
    }

    #[test]
    fn a_steer_turn_is_not_retractable() {
        let (_dir, store) = store();
        enqueue_follow_up(store.as_ref(), "d-1", "session:sender");
        // Turn the row into a steer that joined turn 9: claim it, then record the steered admission.
        let claimed = store
            .claim(&crate::thread::types::ClaimRequest {
                now: 1_001,
                delivery_id: "d-1".into(),
                incarnation: None,
                self_identity: store.identity().expect("identity"),
                lane: crate::thread::types::EffectiveLane::Steer,
            })
            .expect("claim");
        assert!(matches!(
            claimed,
            crate::thread::types::ClaimOutcome::Claimed { .. }
        ));
        store
            .record_outcome(&crate::thread::types::RecordOutcomeRequest {
                now: 1_002,
                delivery_id: "d-1".into(),
                self_identity: store.identity().expect("identity"),
                outcome: crate::thread::types::OutcomeRecord::Admitted {
                    admission_kind: "steered".into(),
                    wait_kind: None,
                    turn_epoch: 9,
                    mode_effective: Some(crate::thread::types::EffectiveLane::Steer),
                },
            })
            .expect("record steered");
        let answer = retract_queued_turn(store.as_ref(), "receiver", "9", "session:sender")
            .expect("retract");
        assert_eq!(answer["kind"], "error");
        assert_eq!(answer["error"]["code"], "invalid_arguments");
        assert_eq!(
            answer["error"]["details"]["reason"],
            "steer_not_retractable"
        );
    }

    #[test]
    fn an_unknown_turn_id_is_not_found() {
        let (_dir, store) = store();
        enqueue_follow_up(store.as_ref(), "d-1", "session:sender");
        let answer = retract_queued_turn(store.as_ref(), "receiver", "999", "session:sender")
            .expect("retract");
        assert_eq!(answer["error"]["code"], "not_found");
    }
}
