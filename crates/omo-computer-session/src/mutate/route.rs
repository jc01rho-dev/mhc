//! How a verb's input reaches the OS: the route a call takes and the key events it sends.

mod ladder;

use super::Mutation;
use crate::grant::GrantKind;
use crate::intervention::user_active_in_target;
use crate::Session;

use omo_computer_core::backend::{InputEvent, Refusal, Route, WindowFilter};
use omo_computer_core::error::{EngineCode, Reason};
use omo_computer_core::methods::Method;
use omo_computer_core::params::{Delivery, ReportMode};
use omo_computer_core::report::Escalation;
use omo_computer_safety::Gate;

pub(crate) fn key_event(key: &str, down: bool) -> InputEvent {
    InputEvent::Key {
        key: key.to_owned(),
        down,
    }
}

/// A call aimed at a window goes to that window in the background unless it asks for the
/// foreground; a call with no target can only reach the foreground, and one that asks for the
/// background without naming its window (no target, `desktop` in any case, or a `display:<id>`) is refused before anything is sent (row 21a, IS-2).
///
/// # Errors
/// `BackgroundUnavailable{target_unknown}` (next call `computer.window(sel)`).
pub(crate) fn route_for(
    target: Option<&str>,
    delivery: Option<Delivery>,
) -> Result<Route, Refusal> {
    if delivery == Some(Delivery::Foreground) {
        return Ok(Route::ForegroundHid);
    }
    match target.filter(|id| !crate::grant::is_global_target(Some(id))) {
        Some(window) => Ok(Route::BackgroundWindow {
            window: window.to_owned(),
        }),
        None if delivery == Some(Delivery::Background) => Err(UNADDRESSED_BACKGROUND),
        None => Ok(Route::ForegroundHid),
    }
}

/// A background call that names no window.
pub(crate) const UNADDRESSED_BACKGROUND: Refusal =
    Refusal::new(EngineCode::BackgroundUnavailable, Reason::TargetUnknown);

/// The verbs that act through the accessibility provider instead of synthesized input.
const fn is_ax_semantic(method: Method) -> bool {
    matches!(
        method,
        Method::AxPerform | Method::AxSetValue | Method::MenuSelect
    )
}

/// A call no route serves, with the gate that refused it. The gate's fixed order decides which
/// refusal answers: only a gate before this one may outrank it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Unrouted {
    pub gate: Gate,
    pub refusal: Refusal,
}

impl Unrouted {
    /// A route refusal the caller's own `control.acquire` could serve: a foreground plan outranks
    /// it, so the answer names that call and carries no hint when the foreground would refuse too.
    pub(super) const fn may_acquire(&self, method: Method) -> bool {
        !matches!(self.gate, Gate::Target) && !is_ax_semantic(method)
    }

    /// The refusal of a call whose route was not even chosen: the session is not open, or a
    /// listing the route reads failed its own gate.
    pub(super) fn of(gate: Gate, refusal: Refusal) -> Self {
        Self { gate, refusal }
    }
}

/// The route one call takes, chosen from the backend's state now, or the refusal and the gate that
/// stopped it: a failed listing or a vanished window is the Target gate's, a ladder refusal the
/// Route gate's. Never a goal of its own: the caller runs the gates in their fixed order.
impl Session {
    pub(super) fn select_route(
        &mut self,
        mutation: &Mutation<'_>,
        epoch: u64,
    ) -> Result<(Route, Option<Escalation>), Unrouted> {
        let route = match mutation.route.clone() {
            Ok(route) => route,
            Err(refusal) => {
                return Err(Unrouted::of(
                    if refusal == UNADDRESSED_BACKGROUND {
                        Gate::Route
                    } else {
                        Gate::Target
                    },
                    refusal,
                ));
            }
        };
        let Route::BackgroundWindow { window } = &route else {
            return Ok((route, None));
        };
        let Some(opened) = self.opened.as_ref() else {
            return Err(Unrouted::of(Gate::Target, UNADDRESSED_BACKGROUND));
        };
        let listing = self
            .backend
            .windows(&WindowFilter::default())
            .map_err(|refusal| Unrouted::of(Gate::Target, refusal))?;
        let Some(info) = listing.windows.iter().find(|w| w.id == *window) else {
            return Err(Unrouted::of(
                Gate::Target,
                if crate::liveness::exited(self.backend.as_ref(), Some(window)).is_some() {
                    crate::liveness::WINDOW_NOT_FOUND
                } else {
                    UNADDRESSED_BACKGROUND
                },
            ));
        };
        let caps = self.backend.capabilities();
        let toolkit = opened
            .toolkit_routes
            .get(&info.app_key)
            .copied()
            .or_else(|| {
                caps.toolkit_routes
                    .seeded
                    .iter()
                    .find(|r| r.key == info.app_key)
                    .map(|r| r.class)
            });
        let mut facts = self
            .backend
            .window_route_facts(window, &mutation.call.points);
        facts.key_primeable &= opened.key_priming;
        let target = ladder::Window {
            info,
            facts,
            toolkit,
            user_in_sibling: !info.focused
                && user_active_in_target(self.backend.as_ref(), info.identity.pid),
        };
        let control = &mut self.funnel.control;
        control.grant.reconcile(epoch);
        let may_wait = opened.report_mode == ReportMode::Object;
        let authorized = (!target.user_in_sibling || may_wait)
            && matches!(
                control.grant.admit(
                    control.consent.view(),
                    (mutation.method, Some(window)),
                    control.consent.hand()
                ),
                Ok(GrantKind::Human { .. })
            );
        ladder::decide(
            mutation.method,
            mutation.delivery,
            &target,
            &caps,
            authorized,
        )
        .map_err(|refusal| Unrouted::of(Gate::Route, refusal))
    }
}
