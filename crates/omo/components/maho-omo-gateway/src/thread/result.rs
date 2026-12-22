//! A delivery result read back from its row.
//!
//! Upstream counterpart: `thread/gateway/result.ts`.

use super::errors::{ThreadToolFailure, pair_loop_guard_next_action};
use super::operation_errors::{ThreadOperationErrorCode, thread_operation_failure};
use super::types::{
    DeliveryRow, DeliveryState, DeliveryWait, GatewayDeliveryDelivery, GatewayDeliveryResult,
    GatewayEndpointKind,
};

/// How a refused row's reason maps onto the tool taxonomy.
pub fn refusal_mapping(reason: Option<&str>) -> (&'static str, &'static str) {
    match reason {
        Some("not_steerable") => (
            "not_steerable",
            "Send with delivery auto or follow_up; a steer needs a running turn.",
        ),
        Some("turn_conflict") => (
            "turn_conflict",
            "Read the target again and retry with its current turn id, or send with delivery auto.",
        ),
        Some("expired") => (
            "not_resumable",
            "The target did not take the message within its lifetime; send it again if it still matters.",
        ),
        Some("sender_not_admitted") => (
            "not_resumable",
            "The sending device is no longer admitted to this account; sign it in again, then send again.",
        ),
        Some("target_closed") => (
            "not_resumable",
            "The thread was closed before it read this message; reopen it (tool.thread_create({ thread }) in an eval cell) and send again if it still matters.",
        ),
        Some("superseded") => (
            "not_resumable",
            "A newer message from the same sender with the same collapse_key replaced this one before the target read it; nothing to do.",
        ),
        _ => ("internal_error", "Call thread_list and check the target."),
    }
}

fn error(
    code: &str,
    message: String,
    next_action: &str,
    delivery_id: &str,
) -> GatewayDeliveryResult {
    GatewayDeliveryResult::Error {
        error: ThreadToolFailure {
            code: ThreadOperationErrorCode::parse(code)
                .unwrap_or_else(|| panic!("not a thread operation error code: {code}"))
                .into(),
            message,
            next_action: next_action.to_owned(),
            details: Some(serde_json::json!({ "delivery_id": delivery_id })),
            uncertain: None,
            template: None,
        },
    }
}

/// What a row the receiver admitted to its queue waits on, if anything: the hold it was kept under, or the approval its
/// receiver was parked on (`admittedWait`). A row carries no stamped sender device here, so the wait names none.
pub fn admitted_wait(row: &DeliveryRow) -> Option<DeliveryWait> {
    let kind = if row.admission_kind.as_deref() == Some("held") {
        Some("hold")
    } else {
        row.wait_kind.as_deref()
    };
    kind.map(|kind| DeliveryWait {
        kind: kind.to_owned(),
        device: None,
    })
}

/// `resultFromRow`: the outcome the sender reads, read back from the target's row.
pub fn result_from_row(
    row: &DeliveryRow,
    queue_position: i64,
    endpoint_kind: Option<GatewayEndpointKind>,
    deduplicated: bool,
    offline: bool,
) -> GatewayDeliveryResult {
    result_from_row_with_wait(
        row,
        queue_position,
        endpoint_kind,
        deduplicated,
        offline,
        None,
    )
}

pub fn result_from_row_with_wait(
    row: &DeliveryRow,
    queue_position: i64,
    endpoint_kind: Option<GatewayEndpointKind>,
    deduplicated: bool,
    offline: bool,
    session_wait: Option<DeliveryWait>,
) -> GatewayDeliveryResult {
    let effective_mode = row
        .mode_effective
        .map(|lane| lane.as_str().to_owned())
        .unwrap_or_else(|| row.mode_requested.as_str().to_owned());
    let ok = |delivery: GatewayDeliveryDelivery| GatewayDeliveryResult::Ok {
        thread_id: row.target_durable_id.clone(),
        delivery_id: row.delivery_id.clone(),
        message_seq: row.seq,
        delivery,
        effective_mode: effective_mode.clone(),
        endpoint_kind,
        deduplicated,
        collapsed: false,
        outcome: None,
    };
    // A follow-up's promised turn id (#15871): carried on its receipt while it waits.
    let promised = row.reserved_turn_epoch.map(|epoch| epoch.to_string());
    if matches!(row.state, DeliveryState::Admitted | DeliveryState::Applied) {
        if let Some(wait) = session_wait.or_else(|| admitted_wait(row)) {
            return ok(GatewayDeliveryDelivery::FollowUp {
                queue_position: queue_position.max(1),
                waiting_on: Some(wait),
                turn_id: promised,
            });
        }
        return match row.admission_kind.as_deref() {
            Some("started") => ok(GatewayDeliveryDelivery::NewTurn {
                turn_id: (row.turn_epoch.unwrap_or(0)).to_string(),
            }),
            Some("steered") => ok(GatewayDeliveryDelivery::Steer {
                turn_id: (row.turn_epoch.unwrap_or(0)).to_string(),
            }),
            _ => ok(GatewayDeliveryDelivery::FollowUp {
                queue_position: queue_position.max(1),
                waiting_on: None,
                turn_id: promised,
            }),
        };
    }
    if row.state == DeliveryState::Refused {
        let (code, next) = refusal_mapping(row.reason.as_deref());
        return error(
            code,
            format!(
                "Delivery {} was refused: {}.",
                row.delivery_id,
                row.reason.as_deref().unwrap_or("unknown")
            ),
            next,
            &row.delivery_id,
        );
    }
    if row.state == DeliveryState::Uncertain {
        return error(
            "idempotency_uncertain",
            format!(
                "Delivery {} may or may not have reached the target.",
                row.delivery_id
            ),
            "Read the target transcript before deciding whether to send again.",
            &row.delivery_id,
        );
    }
    if offline {
        return ok(GatewayDeliveryDelivery::QueuedOffline {
            queue_position: queue_position.max(1),
            reason: None,
            turn_id: promised,
        });
    }
    ok(GatewayDeliveryDelivery::FollowUp {
        queue_position: queue_position.max(1),
        waiting_on: session_wait,
        turn_id: promised,
    })
}

/// The next action for a store refusal code, as the engine reports it.
pub fn engine_next_action(code: &str) -> &'static str {
    match code {
        "loop_detected" => {
            "Stop relaying here: a direct reply to the session that messaged you is a cycle. That session reads your answer with thread_read."
        }
        "overloaded" => "Wait before sending to this session again.",
        "queue_full" => {
            "Read details.reason: the target is not taking its queue. A steer has its own reserve; send repeats with one collapse_key so each replaces the last."
        }
        "idempotency_conflict" => "Retry with a new idempotency_key.",
        "idempotency_in_progress" => "Wait for the earlier call to settle, then retry.",
        "idempotency_uncertain" => {
            "Read the target transcript before deciding whether to send again; the gateway never resends."
        }
        "invalid_arguments" => "Fix the arguments and send again.",
        _ => "Call thread_list and retry after checking the target.",
    }
}

/// What to do about a full backlog whose target nobody runs: nothing drains it until the target resumes (omo#14466).
const QUEUE_FULL_NOT_RUNNING: &str = "The target is not running, so nothing takes its queue until it resumes. Resume it, or send again after details.frees_at, when its oldest queued message expires and frees a slot.";

fn detail<'a>(details: Option<&'a serde_json::Value>, key: &str) -> Option<&'a serde_json::Value> {
    details.and_then(|details| details.get(key))
}

/// The failure an engine reports for a code. A refusal whose details say how to recover gets the next action that
/// reads them: the pair loop guard's wait, and the full backlog of a target nobody runs.
pub fn engine_failure(
    code: &str,
    message: impl Into<String>,
    details: Option<serde_json::Value>,
) -> ThreadToolFailure {
    let next_action = match code {
        "pair_loop_guard" => pair_loop_guard_next_action(
            detail(details.as_ref(), "retry_after_ms")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0),
        ),
        "queue_full"
            if detail(details.as_ref(), "target_running").and_then(serde_json::Value::as_bool)
                == Some(false) =>
        {
            QUEUE_FULL_NOT_RUNNING.to_owned()
        }
        _ => engine_next_action(code).to_owned(),
    };
    thread_operation_failure(code, message, next_action, details)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::types::{EnvelopeOrigin, GatewayDeliveryMode, StoredDeliveryEnvelope};

    fn row(
        state: DeliveryState,
        admission_kind: Option<&str>,
        turn_epoch: Option<i64>,
    ) -> DeliveryRow {
        DeliveryRow {
            delivery_id: "d-1".into(),
            target_durable_id: "receiver".into(),
            seq: 3,
            sender: "session:sender".into(),
            sender_turn: None,
            envelope: StoredDeliveryEnvelope {
                provenance: None,
                origin: EnvelopeOrigin::Session {
                    session: "sender".into(),
                },
                actor: "planner".into(),
                via: vec![],
                root_id: "root".into(),
                hop: 1,
                delivery_id: "d-1".into(),
                notice: None,
            },
            body: "hi".into(),
            bytes: 2,
            mode_requested: GatewayDeliveryMode::Auto,
            mode_effective: None,
            expected_turn_id: None,
            state,
            reason: None,
            admitted_by: None,
            claimed_at: None,
            attempt: 0,
            admission_kind: admission_kind.map(str::to_owned),
            wait_kind: None,
            turn_epoch,
            root_id: "root".into(),
            hop: 1,
            created_at: 1,
            updated_at: 1,
            expires_at: 9,
            ledger_id: None,
            verbatim_text: None,
            verbatim_display_text: None,
            collapse_key: None,
            reserved_turn_epoch: None,
        }
    }

    #[test]
    fn a_turn_begun_on_an_idle_session_reports_the_start_lane() {
        let mut started = row(DeliveryState::Admitted, Some("started"), Some(2));
        started.mode_effective = Some(crate::thread::types::EffectiveLane::Start);
        match result_from_row(&started, 1, None, false, false) {
            GatewayDeliveryResult::Ok {
                delivery,
                effective_mode,
                collapsed,
                ..
            } => {
                assert_eq!(
                    delivery,
                    GatewayDeliveryDelivery::NewTurn {
                        turn_id: "2".into()
                    }
                );
                assert_eq!(effective_mode, "start");
                assert!(!collapsed);
            }
            other => panic!("expected ok, got {other:?}"),
        }
    }

    #[test]
    fn a_row_a_newer_collapse_key_repeat_replaced_reads_not_resumable() {
        let mut superseded = row(DeliveryState::Refused, None, None);
        superseded.reason = Some("superseded".into());
        match result_from_row(&superseded, 0, None, true, false) {
            GatewayDeliveryResult::Error { error } => {
                assert_eq!(error.code.as_str(), "not_resumable");
                assert!(error.message.contains("was refused: superseded"));
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn an_admitted_row_reports_its_lane() {
        match result_from_row(
            &row(DeliveryState::Admitted, Some("steered"), Some(7)),
            1,
            Some(GatewayEndpointKind::RpcHost),
            false,
            false,
        ) {
            GatewayDeliveryResult::Ok {
                delivery,
                message_seq,
                effective_mode,
                ..
            } => {
                assert_eq!(
                    delivery,
                    GatewayDeliveryDelivery::Steer {
                        turn_id: "7".into()
                    }
                );
                assert_eq!(message_seq, 3);
                assert_eq!(effective_mode, "auto");
            }
            other => panic!("expected ok, got {other:?}"),
        }
    }

    #[test]
    fn a_queued_row_reports_a_position_of_at_least_one() {
        match result_from_row(
            &row(DeliveryState::Queued, None, None),
            0,
            None,
            false,
            true,
        ) {
            GatewayDeliveryResult::Ok { delivery, .. } => assert_eq!(
                delivery,
                GatewayDeliveryDelivery::QueuedOffline {
                    queue_position: 1,
                    reason: None,
                    turn_id: None,
                }
            ),
            other => panic!("expected ok, got {other:?}"),
        }
    }

    #[test]
    fn held_admission_and_session_wait_report_hold_before_started() {
        let held = row(DeliveryState::Admitted, Some("held"), Some(0));
        match result_from_row(&held, 1, None, false, false) {
            GatewayDeliveryResult::Ok { delivery, .. } => assert_eq!(
                delivery,
                GatewayDeliveryDelivery::FollowUp {
                    queue_position: 1,
                    waiting_on: Some(DeliveryWait {
                        kind: "hold".to_owned(),
                        device: None,
                    }),
                    turn_id: None,
                }
            ),
            other => panic!("expected queued hold, got {other:?}"),
        }

        let started = row(DeliveryState::Admitted, Some("started"), Some(1));
        let wait = DeliveryWait {
            kind: "hold".to_owned(),
            device: Some("dev-here".to_owned()),
        };
        match result_from_row_with_wait(&started, 1, None, false, false, Some(wait.clone())) {
            GatewayDeliveryResult::Ok { delivery, .. } => assert_eq!(
                delivery,
                GatewayDeliveryDelivery::FollowUp {
                    queue_position: 1,
                    waiting_on: Some(wait),
                    turn_id: None,
                }
            ),
            other => panic!("expected queued hold ahead of started, got {other:?}"),
        }
        assert!(matches!(
            result_from_row(&started, 1, None, false, false),
            GatewayDeliveryResult::Ok {
                delivery: GatewayDeliveryDelivery::NewTurn { .. },
                ..
            }
        ));
    }

    #[test]
    fn a_refused_row_maps_its_reason() {
        let mut refused = row(DeliveryState::Refused, None, None);
        refused.reason = Some("expired".into());
        match result_from_row(&refused, 0, None, false, false) {
            GatewayDeliveryResult::Error { error } => {
                assert_eq!(error.code.as_str(), "not_resumable");
                assert!(error.message.contains("was refused: expired"));
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn a_row_its_closed_session_handed_back_reads_not_delivered() {
        let mut returned = row(DeliveryState::Refused, Some("queued"), Some(1));
        returned.reason = Some("target_closed".into());
        match result_from_row(&returned, 0, None, false, false) {
            GatewayDeliveryResult::Error { error } => {
                assert_eq!(error.code.as_str(), "not_resumable");
                assert!(error.message.contains("was refused: target_closed"));
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn a_refusal_that_names_its_recovery_gets_the_next_action_reading_it() {
        let guard = engine_failure(
            "pair_loop_guard",
            "loop",
            Some(serde_json::json!({ "retry_after_ms": 5_000 })),
        );
        assert_eq!(guard.next_action, pair_loop_guard_next_action(5_000));
        let stopped = engine_failure(
            "queue_full",
            "full",
            Some(serde_json::json!({ "target_running": false })),
        );
        assert_eq!(stopped.next_action, QUEUE_FULL_NOT_RUNNING);
        let running = engine_failure(
            "queue_full",
            "full",
            Some(serde_json::json!({ "target_running": true })),
        );
        assert_eq!(running.next_action, engine_next_action("queue_full"));
    }

    #[test]
    fn an_uncertain_row_is_never_resent() {
        match result_from_row(
            &row(DeliveryState::Uncertain, None, None),
            0,
            None,
            false,
            false,
        ) {
            GatewayDeliveryResult::Error { error } => {
                assert_eq!(error.code.as_str(), "idempotency_uncertain")
            }
            other => panic!("expected error, got {other:?}"),
        }
    }
}
