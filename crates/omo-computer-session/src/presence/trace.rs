//! Only the renderer can report a drawn frame. Neither an intent nor a planned
//! point proves that the cursor appeared on screen.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use omo_computer_core::params::CursorTraceParams;
use omo_computer_core::results::{CursorTrace, CursorTraceFrame};

use super::reports::CursorReports;
use crate::{Refused, Session, NOT_OPEN};

/// The most frames one generation keeps; the oldest is evicted first.
const LIMIT: usize = 2_000;

#[derive(Default)]
pub(crate) struct Drawn(Mutex<History>);

#[derive(Default)]
struct History {
    frames: VecDeque<CursorTraceFrame>,
    dropped: u64,
}

impl CursorReports {
    /// Record a frame after drawing it, on the renderer's monotonic clock.
    /// A retained reader cannot write into a later generation.
    pub fn record_drawn(&self, frame: CursorTraceFrame) {
        let Some(drawn) = self.drawn.upgrade() else {
            return;
        };
        let mut history = drawn.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !frame.x.is_finite()
            || !frame.y.is_finite()
            || history
                .frames
                .back()
                .is_some_and(|last| last.t_ms > frame.t_ms)
        {
            history.dropped = history.dropped.saturating_add(1);
            return;
        }
        if history.frames.len() == LIMIT {
            history.frames.pop_front();
            history.dropped = history.dropped.saturating_add(1);
        }
        history.frames.push_back(frame);
    }
}

impl Session {
    /// `presence.cursorTrace`: `since` is the last timestamp the host saw. Reading never drains
    /// the feed.
    pub(crate) fn cursor_trace(&self, params: CursorTraceParams) -> Result<CursorTrace, Refused> {
        if params.session != self.funnel.control.token.holder().session_id {
            return Err(NOT_OPEN.into());
        }
        let cursor = self
            .opened
            .as_ref()
            .and_then(|open| open.cursor.as_ref())
            .ok_or(NOT_OPEN)?;
        let history = cursor
            .drawn
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(CursorTrace {
            frames: history
                .frames
                .iter()
                .filter(|frame| params.since.is_none_or(|since| frame.t_ms > since))
                .cloned()
                .collect(),
            dropped: history.dropped,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omo_computer_backend_fake::FakeBackend;
    use omo_computer_core::methods::Method;
    use omo_computer_core::results::CursorTraceAction;
    use serde_json::{json, Value};

    fn open(session: &mut Session) -> String {
        let params = serde_json::from_value(json!({})).expect("open params");
        session.open(params).expect("open").resume_token[..16].to_owned()
    }

    fn frame(t_ms: u64) -> CursorTraceFrame {
        CursorTraceFrame {
            t_ms,
            x: 1.5,
            y: -2.0,
            display: "left".to_owned(),
            action: CursorTraceAction::Click,
        }
    }

    fn read(session: &mut Session, params: Value) -> Result<Value, crate::grant::HostCallError> {
        session
            .host_call(Method::PresenceCursorTrace, params)
            .expect("a host method")
    }

    #[test]
    fn host_reads_only_drawn_frames_of_the_named_generation() {
        let backend = FakeBackend::from_json("{}").expect("empty scenario");
        let mut session = Session::new(Box::new(backend));
        let id = open(&mut session);
        let reports = session.cursor_reports().expect("open feed");
        let request = json!({ "session": id });
        let empty = json!({ "frames": [], "dropped": 0 });
        assert_eq!(read(&mut session, request.clone()).expect("read"), empty);
        for t in 0..=2_000 {
            reports.record_drawn(frame(t));
        }
        let all = read(&mut session, request.clone()).expect("read");
        assert_eq!(all["frames"].as_array().expect("frames").len(), LIMIT);
        assert_eq!(all["frames"][0], json!(frame(1)));
        assert_eq!(
            read(&mut session, json!({ "session": id, "since": 1998 })).expect("read"),
            json!({ "frames": [frame(1999), frame(2000)], "dropped": 1 })
        );
        assert!(read(&mut session, json!({ "session": "other" })).is_err());
        assert!(read(&mut session, json!({ "session": id, "since": -1 })).is_err());
        session.close();
        assert!(read(&mut session, request.clone()).is_err());
        let next = open(&mut session);
        reports.record_drawn(frame(2001));
        assert!(read(&mut session, request).is_err());
        assert_eq!(
            read(&mut session, json!({ "session": next })).expect("read"),
            empty
        );
    }

    #[test]
    fn out_of_order_and_non_finite_frames_are_dropped_not_recorded() {
        let backend = FakeBackend::from_json("{}").expect("empty scenario");
        let mut session = Session::new(Box::new(backend));
        let id = open(&mut session);
        let reports = session.cursor_reports().expect("open feed");
        reports.record_drawn(frame(5));
        reports.record_drawn(frame(4));
        reports.record_drawn(CursorTraceFrame {
            x: f64::NAN,
            ..frame(6)
        });
        assert_eq!(
            read(&mut session, json!({ "session": id })).expect("read"),
            json!({ "frames": [frame(5)], "dropped": 2 })
        );
    }
}
