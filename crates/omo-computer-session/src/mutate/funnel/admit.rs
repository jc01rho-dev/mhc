//! Resolve the route, admit the call and commit its lease and reservations.

use std::hash::{BuildHasher, Hasher};

use omo_computer_core::backend::Route;
use omo_computer_core::params::ReportMode;
use omo_computer_safety::Gate;

use super::super::record::target_id;
use super::super::route::Unrouted;
use super::{binding, Admitted, Mutation, Record, Refused};
use crate::grant::Plan;
use crate::session_state::{route_refusal, sample};
use crate::{Session, NOT_OPEN};

impl Session {
    pub(super) fn admit_mutation<'a>(
        &mut self,
        mut mutation: Mutation<'a>,
    ) -> Result<(Plan, Admitted<'a>), Refused> {
        let (report_mode, tag, policy, ceiling) = {
            let opened = self.opened.as_ref().ok_or(NOT_OPEN)?;
            (
                opened.report_mode,
                opened.tag,
                opened.settings.policy,
                opened.settings.pause_ceiling_ms,
            )
        };
        let object = report_mode == ReportMode::Object;
        let hold_limits = self.hold_limits();
        self.funnel.audit().admit()?;
        let call_id = mutation.call_id.clone().unwrap_or_else(mint_call_id);
        self.reconcile_stop();
        let mut epoch = self.guard.supervisor().stop_epoch();
        let target = target_id(&mutation.call.target);
        let secure = self.funnel.secure.secure(self.backend.as_ref(), target);
        let mut record = Record::new(&self.funnel, &mutation, &call_id, secure);
        if let Some(blocked) = self.funnel.cell.blocked() {
            let mut out = Refused::from(blocked);
            out.detail = self
                .funnel
                .cell
                .snapshot()
                .map(|packet| Box::new(serde_json::json!({ "observation": packet })));
            return Err(self.refuse_stamped(record, Some("Cell".to_owned()), out, object));
        }
        // Review M1 of #13788: a route refused at the call site (a background call that names no
        // window) is refused here, after NOT_OPEN and with its audit line and session stamp,
        // before a plan is made for a route that does not exist.
        let (route, escalation) = match self.select_route(&mutation, epoch) {
            Ok(chosen) => chosen,
            Err(unrouted) => {
                return Err(self.refuse_unrouted(record, &mutation, object, unrouted));
            }
        };
        mutation.route = Ok(route.clone());
        record.resolved_route(&route);
        let call = (mutation.method, &mutation.call.target, route.clone());
        let mut plan = self.funnel.control.plan(self.backend.as_mut(), call, epoch);
        let pausing = object.then_some(ceiling);
        let admission = match self.admit_call(&mutation.call, route.clone(), plan.stages, pausing) {
            Ok(admission) => admission,
            Err(blocked) => {
                let detail = match blocked.stage.as_str() {
                    "Consent" => plan.consent_detail.clone(),
                    "Lease" => plan.lease_detail.clone(),
                    _ => None,
                };
                let mut refused = self.stamp(*blocked.refused, object);
                refused.detail = detail.map(Box::new);
                return Err(self.refuse(record, Some(blocked.stage), refused));
            }
        };
        if let Some(frame) = mutation.frame_refusal {
            return Err(self.refuse(record, Some("Frame".to_owned()), frame.refusal().into()));
        }
        // Review L5 of #13355: a null-mode call behaves as v1 and never waits on a busy target.
        let busy = if object {
            self.busy_before_send(target)
        } else {
            Ok(0)
        };
        let waited_ms = match busy {
            Ok(waited_ms) => waited_ms,
            Err(busy) => {
                return Err(self.refuse_stamped(record, Some("Busy".to_owned()), busy, object));
            }
        };
        // The busy wait let time pass after the gate: a stop, a lock or a lost permission
        // during it must still refuse, so a wait that took time is admitted again before
        // anything is taken or sent. A target that was not busy keeps the single gate pass.
        if waited_ms > 0 {
            // R70s(1), the fold: a stop during the wait ends the lease through the funnel, the
            // epoch is read fresh, the plan (consent, lease, reservations) is made again, and the
            // gate admits the call again on that new plan before anything is taken or sent.
            match self.readmit(&mutation, &route) {
                Ok(fresh) => (plan, epoch) = fresh,
                Err(refused) => {
                    let (stage, out) = *refused;
                    return Err(self.refuse_stamped(record, Some(stage), out, object));
                }
            }
        }
        if let Err(out) = self
            .funnel
            .control
            .commit(self.backend.as_mut(), &plan, epoch)
        {
            return Err(self.refuse(record, Some("Lease".to_owned()), out));
        }
        let identity_unavailable = binding::bind_audit(&mut record, plan.audit_binding.as_ref());
        let admitted = Admitted {
            mutation,
            record,
            call_id,
            report_mode,
            tag,
            admission,
            policy,
            hold_limits,
            identity_unavailable,
            pausing,
            route,
            escalation,
        };
        Ok((plan, admitted))
    }

    /// A call no route serves answers the refusal of the gate that stopped it: the fixed gate
    /// order runs the earlier gates first (a stop latch, the lock, the target, the OS
    /// permission, consent), so a route refusal never masks one of them. A foreground plan is
    /// tried only for an unpinned call that acquiring control could serve, and a session state
    /// that refuses the foreground (deactivated, display asleep) answers before the hint.
    fn refuse_unrouted(
        &mut self,
        record: Record,
        mutation: &Mutation<'_>,
        object: bool,
        unrouted: Unrouted,
    ) -> Refused {
        self.reconcile_stop();
        let epoch = self.guard.supervisor().stop_epoch();
        let mut plan = self
            .funnel
            .control
            .consent_plan(self.backend.as_mut(), &mutation.call.target);
        let acquirable = mutation.delivery.is_none() && unrouted.may_acquire(mutation.method);
        if acquirable {
            let call = (mutation.method, &mutation.call.target, Route::ForegroundHid);
            let foreground = self.funnel.control.plan(self.backend.as_mut(), call, epoch);
            plan.stages = foreground.stages;
            plan.consent_detail = foreground.consent_detail;
        }
        let admitted = self
            .guard
            .admit_on_with(self.backend.as_mut(), &mutation.call, plan.stages);
        let (stage, refusal) = match admitted {
            Err(blocked) if blocked.gate < unrouted.gate => (blocked.gate, blocked.refusal),
            _ => {
                let held = acquirable
                    .then(|| sample(self.backend.as_ref()))
                    .and_then(|state| route_refusal(&state, Route::ForegroundHid));
                (unrouted.gate, held.unwrap_or(unrouted.refusal))
            }
        };
        let detail = match stage {
            Gate::Consent => plan.consent_detail,
            _ => None,
        };
        let mut out = Refused {
            detail: detail.map(Box::new),
            ..refusal.into()
        };
        if stage == Gate::Route
            && acquirable
            && out.refusal.code == omo_computer_core::error::EngineCode::BackgroundUnavailable
        {
            out.detail = Some(Box::new(
                serde_json::json!({"nextCall":"computer.control.acquire({ reason })"}),
            ));
        }
        self.refuse_stamped(record, Some(format!("{stage:?}")), out, object)
    }
}

fn mint_call_id() -> String {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    format!("engine-{:016x}", hasher.finish())
}
