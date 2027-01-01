//! One active host binding. Neither a different call ID nor an implicit AX read starts a cell.
use omo_computer_core::backend::{Refusal, WindowFilter};
use omo_computer_core::error::{EngineCode, Reason};
use omo_computer_core::observation::Observation;
use omo_computer_core::params::ReportMode;
use omo_computer_core::report::{Delivery, Effect};
use omo_computer_core::results::ExecReply;
use serde_json::json;

use super::Refused;
use crate::grant::is_global_target;
use crate::observe::{observe, Request};
use crate::Session;

#[derive(Default)]
pub(super) enum Cell {
    #[default]
    Ready,
    /// Input stays blocked until a matching observation or a new binding.
    ///
    /// `window` is the target an observation can name; `None` marks a committed call on no
    /// window, which only a new binding or a new session can resume. `snapshot` is the fresh AX
    /// read taken when an `Ok` report stopped a window target. `ActionReport` cannot carry that
    /// packet: its `observation` member is the fixed `UntrustedText` marker and `evidence[]`
    /// accepts only typed read-backs (`suspected_noop` rejects observation entries), so the read
    /// travels in `detail["observation"]` of the next `ControlRequired{needs_observe}` refusal,
    /// the contract an eligible error uses.
    Stopped {
        window: Option<String>,
        snapshot: Option<Box<Observation>>,
    },
}

impl Cell {
    /// The refusal a stopped cell answers, with the read taken when it stopped.
    pub(super) fn refusal(&self) -> Option<Refused> {
        let Self::Stopped { snapshot, .. } = self else {
            return None;
        };
        let refusal = Refusal::new(EngineCode::ControlRequired, Reason::NeedsObserve);
        Some(Refused {
            detail: snapshot
                .as_ref()
                .map(|packet| Box::new(json!({ "observation": packet }))),
            ..refusal.into()
        })
    }
}

fn stops(effect: Effect, delivery: Delivery) -> bool {
    matches!(
        effect,
        Effect::Refused | Effect::Partial | Effect::SuspectedNoop
    ) || matches!(
        delivery,
        Delivery::DeliveryUncertain | Delivery::Unknown | Delivery::NotDelivered
    )
}

impl Session {
    pub(crate) fn observed_target(&mut self, target: &str) {
        if matches!(
            &self.funnel.cell,
            Cell::Stopped { window: Some(window), .. } if window == target
        ) {
            self.funnel.cell = Cell::Ready;
        }
    }

    /// A new binding or a new session starts a fresh cell.
    pub(crate) fn reset_cell(&mut self) {
        self.funnel.cell = Cell::Ready;
    }

    pub(crate) fn missing_point(&mut self, target: Option<&str>) -> Refused {
        if let Some(blocked) = self.funnel.cell.refusal() {
            // Only an object-mode cell stops, so the refusal carries the session state.
            return self.stamp(blocked, true);
        }
        if self.object_cell() {
            if let Some(window) = self.observable(target) {
                self.funnel.cell = Cell::Stopped {
                    window: Some(window.to_owned()),
                    snapshot: None,
                };
            }
        }
        crate::session::POINT_REQUIRED.into()
    }

    /// The window whose observation could clear a stop after a call that sent nothing on
    /// `target`. No target, a desktop or a display names none, and neither does a window the
    /// backend neither lists nor reports as exited: a stop on those would wedge the session. A
    /// closed window still counts: observing it answers `WindowNotFound`, which ends its stop.
    /// A listing that fails proves nothing, so the window still counts.
    fn observable<'a>(&mut self, target: Option<&'a str>) -> Option<&'a str> {
        let window = target.filter(|id| !is_global_target(Some(id)))?;
        if crate::liveness::exited(self.backend.as_ref(), Some(window)).is_some() {
            return Some(window);
        }
        let unlisted = self
            .backend
            .windows(&WindowFilter::default())
            .is_ok_and(|list| list.windows.iter().all(|info| info.id != window));
        (!unlisted).then_some(window)
    }

    fn object_cell(&self) -> bool {
        self.opened
            .as_ref()
            .is_some_and(|open| open.report_mode == ReportMode::Object)
    }

    pub(super) fn cell_result(
        &mut self,
        target: Option<&str>,
        mut result: Result<ExecReply, Refused>,
        sent: bool,
    ) -> Result<ExecReply, Refused> {
        if matches!(self.funnel.cell, Cell::Stopped { .. }) || !self.object_cell() {
            return result;
        }
        let report_stops = match &result {
            Ok(ExecReply(Some(report))) => stops(report.effect(), report.disposition().delivery()),
            Ok(ExecReply(None)) | Err(_) => false,
        };
        if result.is_ok() && !report_stops {
            return result;
        }
        if !sent && self.observable(target).is_none() {
            return result;
        }
        // A committed call on a desktop or a display is one on no window.
        let target = target.filter(|id| !is_global_target(Some(id)));
        let snapshot = report_stops
            .then(|| target.and_then(|window| self.fresh_snapshot(window)))
            .flatten()
            .map(Box::new);
        self.funnel.cell = Cell::Stopped {
            window: target.map(str::to_owned),
            snapshot,
        };
        if let (Some(window), Err(error)) = (target, &mut result) {
            self.attach_snapshot(window, error);
        }
        result
    }

    // Only enrich known post-gate errors and Ok stops. Do not read past consent, stop or secure
    // refusals. Never replace the original error or its unsafe retry disposition.
    fn fresh_snapshot(&mut self, window: &str) -> Option<Observation> {
        if self.guard.latch().is_some()
            || self
                .funnel
                .secure
                .secure(self.backend.as_ref(), Some(window))
        {
            return None;
        }
        let reader = self.backend.ax_reader()?;
        observe(&mut self.refs, reader, &Request::of(window)).ok()
    }

    fn attach_snapshot(&mut self, window: &str, error: &mut Refused) {
        if !matches!(
            error.refusal.code,
            EngineCode::InvalidCoordinateFrame | EngineCode::InputFailed
        ) {
            return;
        }
        let Some(packet) = self.fresh_snapshot(window) else {
            return;
        };
        let detail = error.detail.get_or_insert_with(|| Box::new(json!({})));
        if let Some(fields) = detail.as_object_mut() {
            fields.insert("observation".into(), json!(packet));
        }
    }
}

#[test]
fn stop_effects_are_distinct_from_unverified_delivery() {
    for effect in [Effect::Partial, Effect::Refused, Effect::SuspectedNoop] {
        assert!(stops(effect, Delivery::DeliveredUnverified));
    }
    for delivery in [Delivery::Unknown, Delivery::DeliveryUncertain] {
        assert!(stops(Effect::Unverifiable, delivery));
    }
    assert!(!stops(Effect::Unverifiable, Delivery::DeliveredUnverified));
}
