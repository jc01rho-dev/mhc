//! One snapshot per lease. Only successful engine writes advance the expected state. A backend
//! that samples no foreground gives no snapshot: its lease compares and restores nothing.
use std::time::Duration;

use omo_computer_core::backend::foreground::Origin;
use omo_computer_core::backend::{Backend, Refusal, WindowFilter};
use omo_computer_core::error::EngineCode;
use omo_computer_core::params::Point;
use omo_computer_core::report::FocusRestoration as Status;
use omo_computer_safety::gate::verdicts::LeaseRefusal;

use super::state::holder_detail;
use super::Control;
use crate::lease::SlotRefusal;
use crate::mutate::{Refused, TRANSACTION_FAILED};
use crate::reservation::AFTER_REPORT_MS;

const UNSUPPORTED: Refusal = Refusal::bare(EngineCode::SpaceUnsupported);

pub(crate) struct Lease {
    pub epoch: u64,
    /// `None` on a backend that samples no foreground.
    desktop: Option<Tracked>,
    last_report: u64,
    backend_report: Option<u64>,
}

/// The desktop the lease found, and what the engine's own writes should have made of it.
struct Tracked {
    original: Origin,
    expected: Origin,
}

#[cfg(test)]
impl Lease {
    pub(super) fn for_test(original: Origin, expected: Origin) -> Self {
        Self {
            epoch: 0,
            desktop: Some(Tracked { original, expected }),
            last_report: 0,
            backend_report: None,
        }
    }

    pub(super) fn expected(&self) -> &Origin {
        &self.desktop.as_ref().expect("a tracked lease").expected
    }
}

#[derive(Default)]
pub(crate) struct Restoration {
    pub focus: Option<Status>,
    pub space: Option<Status>,
}

impl Control {
    pub(crate) fn begin_lease(
        &mut self,
        backend: &mut dyn Backend,
        epoch: u64,
    ) -> Result<(), Refused> {
        self.slot
            .acquire(&self.token)
            .map_err(|error| match error {
                SlotRefusal::Held(holder) => Refused {
                    detail: Some(Box::new(holder_detail(&holder))),
                    ..LeaseRefusal::InputBusy.refusal().into()
                },
                SlotRefusal::LockUnavailable => TRANSACTION_FAILED.into(),
            })?;
        // Sampled before the presence surface shows, which may itself move the focus.
        let snapshot = backend.foreground().map(|f| f.origin()).transpose();
        let original = match snapshot.and_then(|origin| {
            self.presence.begin(backend).map_err(|r| r.refusal())?;
            Ok(origin)
        }) {
            Ok(origin) => origin,
            Err(error) => {
                self.slot.release(&self.token);
                return Err(error.into());
            }
        };
        self.lease_generation = self.lease_generation.wrapping_add(1);
        self.lease = Some(Lease {
            epoch,
            desktop: original.map(|original| Tracked {
                expected: original.clone(),
                original,
            }),
            last_report: self.now_ms(),
            backend_report: backend.clock().map(|c| c.now_ms()),
        });
        Ok(())
    }

    pub(super) fn finish_lease(
        &mut self,
        backend: &mut dyn Backend,
        why: crate::presence::LeaseEnd,
    ) {
        self.preview.discard_pending();
        if let Some(lease) = self.lease.take() {
            self.restoration = lease.restore(backend);
            self.presence.end(why);
            self.slot.release(&self.token);
        }
        self.lease_hook.lease_ended(backend, why);
    }

    pub(crate) fn pointer_sent(&mut self, point: Point) {
        let lease = self.lease.as_mut();
        if let Some(desktop) = lease.and_then(|lease| lease.desktop.as_mut()) {
            desktop.expected.pointer = Some(point);
        }
    }

    pub(crate) fn renew(&mut self, backend: &dyn Backend) {
        let now = self.now_ms();
        if let Some(lease) = &mut self.lease {
            lease.last_report = now;
            lease.backend_report = backend.clock().map(|c| c.now_ms());
        }
    }

    pub(super) fn idle_remaining(&self, backend: &dyn Backend) -> Option<Duration> {
        let lease = self.lease.as_ref()?;
        let elapsed = self.now_ms().saturating_sub(lease.last_report);
        let backend_elapsed = lease
            .backend_report
            .zip(backend.clock())
            .map_or(0, |(start, clock)| clock.now_ms().saturating_sub(start));
        Some(Duration::from_millis(
            AFTER_REPORT_MS.saturating_sub(elapsed.max(backend_elapsed)),
        ))
    }

    pub(crate) fn visit(
        &mut self,
        backend: &mut dyn Backend,
        target: Option<&str>,
    ) -> Result<(), Refusal> {
        let lease = self.lease.as_mut().ok_or(TRANSACTION_FAILED)?;
        let window = target.filter(|id| !super::is_global_target(Some(id)));
        let Some(desktop) = &mut lease.desktop else {
            return window.map_or(Ok(()), |window| in_front(backend, window));
        };
        let surface = backend.foreground().ok_or(UNSUPPORTED)?;
        if !unmoved(&surface.origin()?, &desktop.expected) {
            return Err(Refusal::bare(EngineCode::UserIntervened));
        }
        let Some(window) = window else {
            return Ok(());
        };
        let visit = surface.enter(window)?;
        let current = surface.origin()?;
        let verified =
            current.front_window.as_deref() == Some(window) && current.key_pid == Some(visit.pid);
        // A partial activation that does not verify never advances the lease's expected state;
        // only a verified activation is recorded as owned.
        if !verified {
            return Err(UNSUPPORTED);
        }
        desktop.expected.front_window = current.front_window.clone();
        desktop.expected.key_pid = current.key_pid;
        if let Some((display, space)) = visit.space {
            if current.spaces.get(&display) != Some(&space) {
                return Err(UNSUPPORTED);
            }
            desktop.expected.spaces.insert(display, space);
        } else if !current.spaces.is_empty() {
            return Err(UNSUPPORTED);
        }
        if !same_pointer(current.pointer, desktop.expected.pointer)
            || current.spaces != desktop.expected.spaces
        {
            return Err(Refusal::bare(EngineCode::UserIntervened));
        }
        Ok(())
    }
}

/// Whether the cursor reads where it was expected. The engine expects the point it asked for,
/// which an OS that places the cursor on whole pixels reads back under one unit away.
fn same_pointer(read: Option<Point>, expected: Option<Point>) -> bool {
    match (read, expected) {
        (Some(read), Some(expected)) => {
            (read.x - expected.x).abs() < 1.0 && (read.y - expected.y).abs() < 1.0
        }
        (read, expected) => read == expected,
    }
}

/// Whether nothing but the engine's own writes changed the desktop.
fn unmoved(read: &Origin, expected: &Origin) -> bool {
    let pointer = read.pointer;
    same_pointer(pointer, expected.pointer)
        && *read
            == Origin {
                pointer,
                ..expected.clone()
            }
}

/// The visit of a backend that cannot activate a window: the window must hold the focus already,
/// or the input would land in whatever does.
fn in_front(backend: &mut dyn Backend, window: &str) -> Result<(), Refusal> {
    let listed = backend.windows(&WindowFilter::default())?.windows;
    if listed.iter().any(|info| info.id == window && info.focused) {
        Ok(())
    } else {
        Err(UNSUPPORTED)
    }
}

impl Lease {
    pub fn restore(self, backend: &mut dyn Backend) -> Restoration {
        let mut result = Restoration::default();
        let Some(Tracked { original, expected }) = self.desktop else {
            return result;
        };
        let Some(surface) = backend.foreground() else {
            return failed(&original);
        };
        let Ok(observed) = surface.origin() else {
            return failed(&original);
        };
        let mut desired = observed.clone();
        let mut focus_moved = false;
        let mut focus_restore = false;
        if observed.front_window == expected.front_window {
            if original.front_window != observed.front_window {
                desired.front_window = original.front_window;
                focus_restore = true;
            }
        } else {
            focus_moved = true;
        }
        if observed.key_pid == expected.key_pid {
            if original.key_pid != observed.key_pid {
                desired.key_pid = original.key_pid;
                focus_restore = true;
            }
        } else {
            focus_moved = true;
        }
        if same_pointer(observed.pointer, expected.pointer) && original.pointer.is_some() {
            desired.pointer = original.pointer;
        }
        let mut space_moved = false;
        for (display, space) in &original.spaces {
            if observed.spaces.get(display) == expected.spaces.get(display) {
                if Some(space) != observed.spaces.get(display) {
                    desired.spaces.insert(display.clone(), space.clone());
                }
            } else {
                space_moved = true;
            }
        }
        let space_restore = desired.spaces != observed.spaces;
        let after = if desired == observed {
            Some(observed.clone())
        } else {
            surface.restore(&observed, &desired).ok()
        };
        if focus_restore {
            result.focus = Some(status(after.as_ref().is_some_and(|a| {
                a.front_window == desired.front_window && a.key_pid == desired.key_pid
            })));
        } else if focus_moved {
            result.focus = Some(Status::UserMovedOn);
        }
        if space_restore {
            result.space = Some(status(
                after.as_ref().is_some_and(|a| a.spaces == desired.spaces),
            ));
        } else if space_moved {
            result.space = Some(Status::UserMovedOn);
        }
        result
    }
}

fn failed(original: &Origin) -> Restoration {
    Restoration {
        focus: Some(Status::Failed),
        space: (!original.spaces.is_empty()).then_some(Status::Failed),
    }
}

fn status(success: bool) -> Status {
    if success {
        Status::Restored
    } else {
        Status::Failed
    }
}
