//! Admission of one claimed row.
//!
//! Upstream counterpart: `thread/gateway/drain-admit.ts`. The lane is decided again here, from the session's phase and
//! turn read in the same synchronous step as the admission, so nothing can change between the decision and the engine
//! call: the decision made before the claim is only the lane the claim records. A row that joins a held-back start,
//! while the session is still idle, goes to the steering queue without starting it, so the start's run takes it before
//! its first provider request (steer-all). An auto row the engine still answers `turn_conflict` waits for the next
//! pass; only an explicit steer, which names its turn, is refused.

use super::adapter::{
    Admission, AdmitExternalMessageInput, ExternalAdmissionKind, GatewayAdmissionKind,
    RuntimePhase, WhenIdle,
};
use super::decision::{
    DeliveryDecision, Expect, RefusalKind, TargetState, decide_delivery, effective_lane_of,
};
use super::drain::{DrainOutputs, InboxDrain, admission_text, kind_label};
use super::provenance::delivery_sender;
use super::store_ops::{StoreError, engine_key};
use super::types::{
    DeliveryRow, EffectiveLane, GatewayDeliveryMode, OutcomeRecord, RecordOutcomeRequest,
    RefusalReason,
};

/// Whether the pass goes on to its next row or ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AdmitStep {
    Next,
    Stop,
}

impl InboxDrain {
    fn record(&self, row: &DeliveryRow, outcome: OutcomeRecord) -> Result<(), StoreError> {
        self.options.store.record_outcome(&RecordOutcomeRequest {
            now: self.now(),
            delivery_id: row.delivery_id.clone(),
            self_identity: self.identity(),
            outcome,
        })?;
        Ok(())
    }

    fn refuse_claimed(
        &self,
        out: &mut DrainOutputs,
        row: &DeliveryRow,
        kind: RefusalKind,
    ) -> Result<AdmitStep, StoreError> {
        let (reason, gateway_kind) = match kind {
            RefusalKind::NotSteerable => (
                RefusalReason::NotSteerable,
                GatewayAdmissionKind::NotSteerable,
            ),
            RefusalKind::TurnConflict => (
                RefusalReason::TurnConflict,
                GatewayAdmissionKind::TurnConflict,
            ),
        };
        self.record(row, OutcomeRecord::Refused { reason })?;
        out.admitted.push(Admission {
            delivery_id: row.delivery_id.clone(),
            kind: ExternalAdmissionKind::TurnConflict,
        });
        out.outcomes.push((row.delivery_id.clone(), gateway_kind));
        Ok(AdmitStep::Next)
    }

    /// Admits one claimed row; `AdmitStep::Stop` ends the pass. `joins_start`: the row follows a held-back start of the
    /// same pass.
    pub(super) fn admit_claimed(
        &self,
        out: &mut DrainOutputs,
        row: &DeliveryRow,
        claimed: &DeliveryRow,
        joins_start: bool,
    ) -> Result<AdmitStep, StoreError> {
        // upstream `reservedTurns`: a promised follow-up opens its own seat only on an engine that takes one.
        let reserved = self
            .options
            .runtime
            .reserve_turns_through
            .as_ref()
            .and(claimed.reserved_turn_epoch);
        self.admit_claimed_at(out, row, claimed, joins_start, reserved)
    }

    fn admit_claimed_at(
        &self,
        out: &mut DrainOutputs,
        row: &DeliveryRow,
        claimed: &DeliveryRow,
        joins_start: bool,
        mut reserved: Option<i64>,
    ) -> Result<AdmitStep, StoreError> {
        let runtime = &self.options.runtime;
        // A follow-up promised its own turn opens it alone, whatever the live table would say (#15871).
        let decision = if reserved.is_some() {
            DeliveryDecision::Admit {
                deliver_as: GatewayDeliveryMode::FollowUp,
                expected_turn_id: None,
                expect: Expect::Started,
            }
        } else {
            decide_delivery(
                TargetState::Phase((runtime.phase)()),
                row.mode_requested,
                row.expected_turn_id,
                Some((runtime.admission_gate)().turn_epoch),
            )
        };
        let (deliver_as, decided_turn, expect) = match decision {
            DeliveryDecision::Admit {
                deliver_as,
                expected_turn_id,
                expect,
            } => (deliver_as, expected_turn_id, expect),
            DeliveryDecision::Refuse { reason } => return self.refuse_claimed(out, row, reason),
            DeliveryDecision::QueuedOffline => {
                return self.refuse_claimed(out, row, RefusalKind::TurnConflict);
            }
        };
        // Only a row the live decision would start joins the held start: a turn-pinned steer or anything else keeps
        // its own lane. A promised follow-up never joins: it opens its own turn alone (#15871).
        let joins = reserved.is_none() && joins_start && expect == Expect::Started;
        // A promised follow-up opens its own turn: it keeps the lane its sender was answered (a start when the
        // session was idle, a follow-up when it waited for this turn).
        let lane = if reserved.is_some() {
            if row.mode_effective == Some(EffectiveLane::FollowUp) {
                EffectiveLane::FollowUp
            } else {
                EffectiveLane::Start
            }
        } else if joins {
            EffectiveLane::Steer
        } else {
            effective_lane_of(deliver_as, expect)
        };
        // A row taken in from another device is admitted under the engine's ledger key with the sender's text as
        // written, so the engine's own dedupe also covers the same delivery arriving live (omo#13037, design 5.5).
        let engine_id = engine_key(claimed).to_owned();
        let mut shown = claimed.clone();
        shown.mode_effective = Some(lane);
        let (text, display_text) = admission_text(&shown);
        let admit_once = |reserved: Option<i64>| {
            (runtime.admit_external_message)(AdmitExternalMessageInput {
                delivery_id: engine_id.clone(),
                text: text.clone(),
                deliver_as: if joins {
                    GatewayDeliveryMode::Steer
                } else {
                    deliver_as
                },
                expected_turn_id: if joins { None } else { decided_turn },
                when_idle: joins.then_some(WhenIdle::Queue),
                sender: Some(delivery_sender(claimed)),
                display_text: Some(display_text.clone()),
                start_turn_epoch: reserved,
            })
        };
        // Every attempt runs the same outcome handling: a reserved row whose promised id a run already took is
        // re-promised and retried in this same step, and a retry that comes back busy/held is held like the first
        // attempt, never recorded admitted though the engine took nothing.
        // A reserved row the engine keeps answering turn_conflict is re-promised at most this many times in one
        // drain step; past it the row waits held for the next pass instead of looping forever.
        const MAX_RERESERVE_ATTEMPTS: usize = 3;
        let mut rereserve_attempts = 0usize;
        let mut result = match admit_once(reserved) {
            Ok(result) => result,
            Err(error) => {
                self.record(row, OutcomeRecord::Requeue)?;
                self.log(&format!(
                    "admission closed for {}: {error}",
                    self.options.durable_id
                ));
                return Ok(AdmitStep::Stop);
            }
        };
        loop {
            // senpi#7890: `busy` enqueued nothing; the delivery stays with its sender, so it waits for the next
            // drain. A reserved follow-up the session cannot open alone now waits in the store for the next idle
            // pass (#15871): the row is held instead of refused, under its promised id. `held` is not this: the
            // engine took the delivery under a hold, so it is recorded admitted below like upstream.
            if result.kind == ExternalAdmissionKind::Busy && reserved.is_none() {
                self.record(row, OutcomeRecord::Requeue)?;
                self.log(&format!(
                    "admission closed for {}: engine is busy",
                    self.options.durable_id
                ));
                return Ok(AdmitStep::Stop);
            }
            if result.kind == ExternalAdmissionKind::Busy && reserved.is_some() {
                self.record(row, OutcomeRecord::Requeue)?;
                let wait_kind =
                    ((runtime.phase)() == RuntimePhase::WaitingQuestion).then_some("approval");
                self.options
                    .store
                    .hold_queued(self.now(), &row.delivery_id, wait_kind)?;
                self.notice_queued(row);
                out.admitted.push(Admission {
                    delivery_id: row.delivery_id.clone(),
                    kind: ExternalAdmissionKind::Queued,
                });
                return Ok(AdmitStep::Next);
            }
            if result.kind == ExternalAdmissionKind::HeldDraft {
                self.record(row, OutcomeRecord::Requeue)?;
                if let Ok(mut held) = self.held.lock() {
                    held.insert(
                        row.delivery_id.clone(),
                        (runtime.admission_gate)().editor_revision,
                    );
                }
                self.notice_queued(row);
                out.admitted.push(Admission {
                    delivery_id: row.delivery_id.clone(),
                    kind: ExternalAdmissionKind::HeldDraft,
                });
                out.outcomes
                    .push((row.delivery_id.clone(), GatewayAdmissionKind::HeldDraft));
                return Ok(AdmitStep::Stop);
            }
            if result.kind != ExternalAdmissionKind::TurnConflict {
                break;
            }
            // A run took the promised id before the store learned of it: promise the next free id and start there,
            // in this same step, so the follow-up keeps its place ahead of every later one (#15871). A reserved
            // turn start needs the engine's `start_turn_epoch` seat; when this engine cannot seat it, the conflict
            // stands and is handled below.
            if reserved.is_none() {
                break;
            }
            if rereserve_attempts >= MAX_RERESERVE_ATTEMPTS {
                self.record(row, OutcomeRecord::Requeue)?;
                let wait_kind =
                    ((runtime.phase)() == RuntimePhase::WaitingQuestion).then_some("approval");
                self.options
                    .store
                    .hold_queued(self.now(), &row.delivery_id, wait_kind)?;
                self.notice_queued(row);
                out.admitted.push(Admission {
                    delivery_id: row.delivery_id.clone(),
                    kind: ExternalAdmissionKind::Queued,
                });
                return Ok(AdmitStep::Next);
            }
            rereserve_attempts += 1;
            let issued = result.turn_epoch.max((runtime.admission_gate)().turn_epoch);
            // Upstream wraps the re-promise and its retry in the same try as the first admit: a store failure
            // there requeues the row and closes this pass, logged like every other admission failure, instead of
            // falling through to the conflict handling with the promised id silently unadvanced.
            let next = match self.options.store.rereserve_turn(
                &row.delivery_id,
                &self.options.durable_id,
                issued,
            ) {
                Ok(next) => next,
                Err(error) => {
                    self.log(&format!(
                        "admission closed for {}: failed to re-promise turn: {error}",
                        self.options.durable_id
                    ));
                    if let Err(record_error) = self.record(row, OutcomeRecord::Requeue) {
                        self.log(&format!(
                            "admission closed for {}: failed to requeue after re-promise failure: {record_error}",
                            self.options.durable_id
                        ));
                    }
                    return Ok(AdmitStep::Stop);
                }
            };
            reserved = Some(next);
            // upstream: the engine learns the new promise before the retry opens it.
            if let Some(reserve) = &runtime.reserve_turns_through {
                reserve(next);
            }
            result = match admit_once(reserved) {
                Ok(retried) => retried,
                Err(error) => {
                    self.record(row, OutcomeRecord::Requeue)?;
                    self.log(&format!(
                        "admission closed for {}: {error}",
                        self.options.durable_id
                    ));
                    return Ok(AdmitStep::Stop);
                }
            };
        }
        if result.kind == ExternalAdmissionKind::TurnConflict {
            if row.mode_requested == GatewayDeliveryMode::Auto {
                self.record(row, OutcomeRecord::Requeue)?;
            } else {
                self.record(
                    row,
                    OutcomeRecord::Refused {
                        reason: RefusalReason::TurnConflict,
                    },
                )?;
                out.admitted.push(Admission {
                    delivery_id: row.delivery_id.clone(),
                    kind: ExternalAdmissionKind::TurnConflict,
                });
                out.outcomes
                    .push((row.delivery_id.clone(), GatewayAdmissionKind::TurnConflict));
            }
            return Ok(AdmitStep::Next);
        }
        // A row queued to join the start runs in that start's turn, which is what a steered row tells its sender.
        let kind = if joins && result.kind == ExternalAdmissionKind::Queued {
            ExternalAdmissionKind::Steered
        } else {
            result.kind
        };
        if kind == ExternalAdmissionKind::Queued {
            self.notice_queued(claimed);
        }
        let written = result.kind == ExternalAdmissionKind::AlreadyAdmitted
            && (runtime.list_admitted_deliveries)()
                .emitted
                .contains(&engine_id);
        // A delivery queued while the session waits on a question waits on that approval (omo#13014).
        let wait_kind = (kind == ExternalAdmissionKind::Queued
            && (runtime.phase)() == RuntimePhase::WaitingQuestion)
            .then(|| "approval".to_owned());
        let admission_kind = kind_label(kind).to_owned();
        self.record(
            row,
            if written {
                OutcomeRecord::Applied {
                    admission_kind,
                    wait_kind,
                    turn_epoch: result.turn_epoch,
                    mode_effective: Some(lane),
                }
            } else {
                OutcomeRecord::Admitted {
                    admission_kind,
                    wait_kind,
                    turn_epoch: result.turn_epoch,
                    mode_effective: Some(lane),
                }
            },
        )?;
        out.admitted.push(Admission {
            delivery_id: row.delivery_id.clone(),
            kind,
        });
        out.outcomes.push((
            row.delivery_id.clone(),
            GatewayAdmissionKind::from_external(kind),
        ));
        if matches!(
            kind,
            ExternalAdmissionKind::Started
                | ExternalAdmissionKind::Steered
                | ExternalAdmissionKind::Queued
        ) && let Some(on_admitted) = &self.options.on_admitted
        {
            on_admitted(&row.delivery_id, kind_label(kind));
        }
        // #15221 row 25: a sub-session notice admitted into this session goes on to its openers, once per
        // notice; the row's envelope marker (the header's `notice=`) is the only marker code reads, and the row's
        // own body is the text passed on, whichever device the row was taken in from.
        if let Some(notice) = claimed.envelope.notice.as_deref()
            && let Some(forward) = &self.options.on_notice_admitted
        {
            forward(notice, &claimed.body);
        }
        Ok(AdmitStep::Next)
    }
}

#[cfg(test)]
#[path = "drain_admit_tests.rs"]
mod tests;
