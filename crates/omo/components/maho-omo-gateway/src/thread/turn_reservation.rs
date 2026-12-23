//! Turn ids promised to follow-ups (#15871, FAP).
//!
//! Upstream counterpart: `thread/gateway/turn-reservation.ts`. A follow-up queued for a session is promised the next
//! id above every id the session reported issuing and every id already promised to any of its deliveries, inside the
//! enqueue's own transaction, so two senders never promise one id, and starts each follow-up at its own id. This
//! fork's engine takes no `reserveTurnsThrough` floor (upstream's drain tells its engine the reserved-through id so
//! no other run takes a promised id), so when a run does take one the drain rereserves the follow-up onto the next
//! free id in the same step instead of the sender keeping a stale promise.

use super::constants::QUEUED_TTL_MS;
use super::store_ops::{
    SqlAccess, StoreContext, StoreError, row_i64, transaction, v_i64, v_opt_str, v_str,
};

/// The upsert that records a session's issued id: it writes only when the id rises, so a pass that learns nothing new
/// still writes nothing; `next_seq` is set only for a session not yet seen.
pub const NOTE_TURN_ISSUED_SQL: &str = "INSERT INTO session_meta (durable_id, next_seq, turn_epoch_issued) \
  VALUES (?, (SELECT COALESCE(MAX(seq), 0) + 1 FROM deliveries WHERE target_durable_id = ?), ?) \
  ON CONFLICT(durable_id) DO UPDATE SET turn_epoch_issued = excluded.turn_epoch_issued \
  WHERE COALESCE(turn_epoch_issued, 0) < excluded.turn_epoch_issued";

/// The highest turn id this session reported issuing (`session_meta.turn_epoch_issued`), or 0 when the store has
/// no session_meta row yet.
pub(crate) fn turn_epoch_issued(
    ctx: &StoreContext,
    target_durable_id: &str,
) -> Result<i64, StoreError> {
    let row = ctx.one(
        "SELECT COALESCE(turn_epoch_issued, 0) AS issued FROM session_meta WHERE durable_id = ?",
        &[v_str(target_durable_id)],
    )?;
    Ok(row.as_ref().map_or(0, |row| row_i64(row, "issued")))
}

/// The next turn id a follow-up for `target_durable_id` is promised: one above the highest id the session reported
/// issuing and the highest one already promised to any of its deliveries.
pub fn reserve_turn(ctx: &StoreContext, target_durable_id: &str) -> Result<i64, StoreError> {
    let row = ctx.one(
        "SELECT \
           COALESCE((SELECT turn_epoch_issued FROM session_meta WHERE durable_id = ?), 0) AS issued, \
           COALESCE((SELECT MAX(reserved_turn_epoch) FROM deliveries WHERE target_durable_id = ?), 0) AS reserved",
        &[v_str(target_durable_id), v_str(target_durable_id)],
    )?;
    let issued = row.as_ref().map_or(0, |row| row_i64(row, "issued"));
    let reserved = row.as_ref().map_or(0, |row| row_i64(row, "reserved"));
    Ok(issued.max(reserved) + 1)
}

/// The engine refused a follow-up's promised id because a run already took it (a run began before the store learned
/// of it): the session's issued id is recorded and the follow-up is promised the next free id, in one transaction.
pub fn rereserve_turn(
    ctx: &StoreContext,
    delivery_id: &str,
    target_durable_id: &str,
    issued: i64,
) -> Result<i64, StoreError> {
    transaction(ctx, "rereserve_turn", || {
        if issued > 0 {
            ctx.run(
                NOTE_TURN_ISSUED_SQL,
                &[
                    v_str(target_durable_id),
                    v_str(target_durable_id),
                    v_i64(issued),
                ],
            )?;
        }
        let next = reserve_turn(ctx, target_durable_id)?;
        ctx.run(
            "UPDATE deliveries SET reserved_turn_epoch = ? WHERE delivery_id = ?",
            &[v_i64(next), v_str(delivery_id)],
        )?;
        Ok(next)
    })
}

/// A live receiver holds a follow-up in order behind its running turn or the question it waits on: the row does not
/// expire while it is held, and a receiver parked on a question names that wait, as a delivery it took in would. It
/// writes only when the wait changes or half the queued lifetime has passed, so repeated passes do not rewrite the row.
pub fn hold_queued(
    ctx: &StoreContext,
    now: i64,
    delivery_id: &str,
    wait_kind: Option<&str>,
) -> Result<bool, StoreError> {
    transaction(ctx, "hold_queued", || {
        let expires_at = now.saturating_add(QUEUED_TTL_MS);
        let wait = wait_kind.map(str::to_owned);
        let written = ctx.run(
            "UPDATE deliveries SET expires_at = ?, wait_kind = ?, mode_effective = 'follow_up' \
             WHERE delivery_id = ? AND state = 'queued' \
             AND (wait_kind IS NOT ? OR expires_at <= ? OR mode_effective IS NOT 'follow_up')",
            &[
                v_i64(expires_at),
                v_opt_str(wait.clone()),
                v_str(delivery_id),
                v_opt_str(wait.clone()),
                v_i64(now.saturating_add(QUEUED_TTL_MS / 2)),
            ],
        )?;
        Ok(written > 0)
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::thread::store::{GatewayStoreOptions, create_gateway_store};
    use crate::thread::store_api::GatewayStoreApi;
    use crate::thread::types::{
        DeliveryState, EnqueueOutcome, EnqueueRequest, EnvelopeOrigin, GatewayDeliveryMode,
        Provenance, ReceiptRef,
    };

    fn fixture() -> (tempfile::TempDir, Arc<dyn GatewayStoreApi>) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store: Arc<dyn GatewayStoreApi> = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        (dir, store)
    }

    fn enqueue(store: &dyn GatewayStoreApi, id: &str, mode: GatewayDeliveryMode) {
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
                sender_principal: "session:sender".into(),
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
                mode,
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
        assert!(
            matches!(outcome, EnqueueOutcome::Inserted { .. }),
            "{outcome:?}"
        );
    }

    fn reserved(store: &dyn GatewayStoreApi, id: &str) -> Option<i64> {
        store
            .delivery_view(id)
            .expect("view")
            .and_then(|view| view.row.reserved_turn_epoch)
    }

    #[test]
    fn follow_ups_get_distinct_promised_turns_and_other_modes_get_none() {
        let (_dir, store) = fixture();
        enqueue(store.as_ref(), "d-1", GatewayDeliveryMode::FollowUp);
        enqueue(store.as_ref(), "d-2", GatewayDeliveryMode::FollowUp);
        enqueue(store.as_ref(), "d-3", GatewayDeliveryMode::Auto);

        let first = reserved(store.as_ref(), "d-1").expect("first promised");
        let second = reserved(store.as_ref(), "d-2").expect("second promised");
        assert_eq!(second, first + 1, "two senders never promise one id");
        assert_eq!(
            reserved(store.as_ref(), "d-3"),
            None,
            "only follow-ups are promised"
        );
    }

    #[test]
    fn rereserve_records_the_issued_id_and_promises_the_next_free_one() {
        let (_dir, store) = fixture();
        enqueue(store.as_ref(), "d-1", GatewayDeliveryMode::FollowUp);
        let promised = reserved(store.as_ref(), "d-1").expect("promised");

        let next = store
            .rereserve_turn("d-1", "receiver", promised + 4)
            .expect("rereserve");
        assert!(next > promised + 4, "next promise clears every issued id");
        assert_eq!(reserved(store.as_ref(), "d-1"), Some(next));

        // A later enqueue never reuses an issued or promised id.
        enqueue(store.as_ref(), "d-2", GatewayDeliveryMode::FollowUp);
        assert!(reserved(store.as_ref(), "d-2").expect("promised") > next);
    }

    #[test]
    fn hold_queued_writes_only_when_the_wait_changes_or_half_lifetime_passes() {
        use crate::thread::constants::QUEUED_TTL_MS;
        let (_dir, store) = fixture();
        enqueue(store.as_ref(), "d-1", GatewayDeliveryMode::FollowUp);
        let expires_at = |store: &dyn GatewayStoreApi| {
            store
                .delivery_view("d-1")
                .expect("view")
                .expect("row")
                .row
                .expires_at
        };

        // The first hold sets the follow_up lane (a fresh row has none) and renews the expiry from `now`.
        assert!(store.hold_queued(1_001, "d-1", None).expect("hold"));
        let held = store.delivery_view("d-1").expect("view").expect("row").row;
        assert_eq!(
            held.mode_effective,
            Some(crate::thread::types::EffectiveLane::FollowUp)
        );
        assert_eq!(held.expires_at, 1_001 + QUEUED_TTL_MS);

        // An identical pass inside the first half of the lifetime writes nothing.
        assert!(!store.hold_queued(1_002, "d-1", None).expect("hold"));
        assert_eq!(expires_at(store.as_ref()), 1_001 + QUEUED_TTL_MS);

        // A changed wait writes at once.
        assert!(
            store
                .hold_queued(1_003, "d-1", Some("approval"))
                .expect("hold")
        );
        let approval = store.delivery_view("d-1").expect("view").expect("row").row;
        assert_eq!(approval.wait_kind.as_deref(), Some("approval"));
        assert_eq!(approval.expires_at, 1_003 + QUEUED_TTL_MS);

        // Once half the lifetime has passed, the same wait renews the expiry; the row stays queued.
        let later = 1_003 + QUEUED_TTL_MS / 2;
        assert!(
            store
                .hold_queued(later, "d-1", Some("approval"))
                .expect("hold")
        );
        let renewed = store.delivery_view("d-1").expect("view").expect("row").row;
        assert_eq!(renewed.state, DeliveryState::Queued);
        assert_eq!(renewed.expires_at, later + QUEUED_TTL_MS);
    }
}
