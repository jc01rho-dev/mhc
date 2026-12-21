//! The session's cursor feed: registered at open, offered once per approved call, gone at close.

use omo_computer_core::methods::Method;
use omo_computer_core::params::Point;

use super::look::Action;
use super::reports::{CursorReports, Publisher};
use crate::Session;

impl Session {
    /// The local renderer's feed for this open generation, absent before open or after close.
    #[must_use]
    pub fn cursor_reports(&self) -> Option<CursorReports> {
        self.opened.as_ref()?.cursor.as_ref().map(Publisher::reader)
    }

    /// Gives the open generation its colour and feed; a palette that cannot be read leaves the
    /// session without a feed, never refuses the open.
    pub(crate) fn register_cursor(&mut self) {
        if let Some(opened) = &mut self.opened {
            match super::palette::register(self.funnel.control.runtime.as_deref()) {
                Ok(colour) => opened.cursor = Some(Publisher::new(colour)),
                Err(error) => {
                    eprintln!("omo-computer-engine: warn cursor feed unavailable: {error}");
                }
            }
        }
    }

    /// Publish once and return the prior agent position, never the user's pointer.
    pub(crate) fn offer_cursor(&mut self, method: Method, aim: Option<Point>) -> Option<Point> {
        let cursor = self.opened.as_mut()?.cursor.as_mut()?;
        let previous = cursor.point();
        match method {
            Method::Click => cursor.offer(Action::Click, aim),
            Method::TypeText => cursor.offer(Action::Text, None),
            _ => {}
        }
        previous
    }
}
