//! A renderer's view of the latest admitted cursor intent for one open generation.

use std::sync::{Arc, Mutex, PoisonError, Weak};

use omo_computer_core::params::Point;

use super::look::Action;
use super::trace::Drawn;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CursorPlacement {
    /// An admitted point in the desktop coordinate space used by the input route.
    Aim(Point),
    /// Change the badge without starting a glide. `None` means no mark is positioned yet.
    BadgeOnly(Option<Point>),
}

/// An intent, not a delivery receipt. It never carries the contents of an action.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorReport {
    pub colour: &'static str,
    pub badge: Action,
    pub placement: CursorPlacement,
}

type Latest = Arc<Mutex<Option<Arc<CursorReport>>>>;

/// A reader for one generation. Poll on the renderer's clock, not the dispatcher's.
#[derive(Clone)]
pub struct CursorReports {
    latest: Latest,
    pub(super) drawn: Weak<Drawn>,
}

impl CursorReports {
    /// The newest intent, or `None` before the first offer and after the generation ends. The
    /// slot is held only to clone the pointer, so a retained snapshot cannot delay the next offer.
    #[must_use]
    pub fn latest(&self) -> Option<Arc<CursorReport>> {
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn store(&self, report: Option<Arc<CursorReport>>) {
        *self.latest.lock().unwrap_or_else(PoisonError::into_inner) = report;
    }
}

/// The session's side of one generation's feed; dropping it clears what every reader sees.
pub(crate) struct Publisher {
    pub(super) drawn: Arc<Drawn>,
    reader: CursorReports,
    colour: &'static str,
    point: Option<Point>,
}

impl Publisher {
    pub(crate) fn new(colour: &'static str) -> Self {
        let drawn = Arc::new(Drawn::default());
        Self {
            reader: CursorReports {
                latest: Arc::default(),
                drawn: Arc::downgrade(&drawn),
            },
            drawn,
            colour,
            point: None,
        }
    }

    #[must_use]
    pub(crate) fn reader(&self) -> CursorReports {
        self.reader.clone()
    }

    pub(crate) const fn point(&self) -> Option<Point> {
        self.point
    }

    /// Publishes one approved intent: an aimed point starts a glide; no point changes only the
    /// badge at the last aimed point.
    pub(crate) fn offer(&mut self, badge: Action, aim: Option<Point>) {
        let placement = match aim {
            Some(point) => {
                self.point = Some(point);
                CursorPlacement::Aim(point)
            }
            None => CursorPlacement::BadgeOnly(self.point),
        };
        self.reader.store(Some(Arc::new(CursorReport {
            colour: self.colour,
            badge,
            placement,
        })));
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.reader.store(None);
    }
}
