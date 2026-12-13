//! `runners/rpc/turn-async-work.ts`: the child's pending async work as the RPC runner sees it (omo#10487).
//!
//! The engine's lifecycle - pushed as `session_lifecycle` records and answered by every `get_state` - is
//! authoritative once observed. Evidence has a window: from the turn's end (`agent_end`) until a new
//! `agent_start` supersedes the answer. Work pending at that end, or seen pending any time after it,
//! makes the answer a held note; a later zero snapshot never clears that, and work that started and
//! drained before the end is not evidence. So it makes no difference whether the work drains just before
//! or just after `agent_idle`.

use serde_json::Value;

use crate::runners::async_work_hold::{
    PendingAsyncWork, PendingWorkEvidence, read_lifecycle_pending_work,
};

#[derive(Debug, Default)]
pub struct TurnAsyncWork {
    /// `None`: the engine never reported a lifecycle; `Some(None)`: it reported nothing pending.
    lifecycle: Option<Option<PendingAsyncWork>>,
    answer_window: bool,
    latched: Option<PendingAsyncWork>,
}

impl TurnAsyncWork {
    /// The current snapshot: what an armed hold re-reads to see the work drain.
    pub fn pending(&self) -> Option<PendingAsyncWork> {
        self.lifecycle.clone().flatten()
    }

    fn note(&mut self) {
        if self.answer_window
            && let Some(work) = self.pending()
        {
            self.latched = Some(work);
        }
    }

    fn take(&mut self, lifecycle: &Value) {
        if let Some(read) = read_lifecycle_pending_work(lifecycle) {
            self.lifecycle = Some(read);
        }
        self.note();
    }

    /// One record of the child's event stream.
    pub fn observe(&mut self, record: &Value) {
        match record.get("type").and_then(Value::as_str) {
            Some("session_lifecycle") => {
                if let Some(lifecycle) = record.get("lifecycle") {
                    self.take(lifecycle);
                }
            }
            Some("agent_start") => {
                self.answer_window = false;
                self.latched = None;
            }
            // Upstream `endsTurn`: an agent_end the engine will retry does not end the turn; one that
            // carries no `willRetry` does.
            Some("agent_end") if record.get("willRetry").and_then(Value::as_bool) != Some(true) => {
                self.answer_window = true;
                self.latched = self.pending();
            }
            _ => self.note(),
        }
    }

    /// The `data` of a `get_state` answer.
    pub fn observe_state(&mut self, state: &Value) {
        if let Some(lifecycle) = state.get("lifecycle") {
            self.take(lifecycle);
        }
    }

    /// The work the current answer was given against (the window above), for every decision that
    /// classifies that answer: holding it at idle, ending it at an exit, a park or a teardown.
    pub fn answer_work(&self) -> Option<PendingAsyncWork> {
        if self.answer_window {
            self.pending().or_else(|| self.latched.clone())
        } else {
            self.pending()
        }
    }

    /// `answer_work` as explicit evidence: `Unrecorded` only when the engine never reported a lifecycle.
    pub fn evidence(&self) -> PendingWorkEvidence {
        match self.answer_work() {
            Some(work) => PendingWorkEvidence::Pending(work),
            None if self.lifecycle.is_none() => PendingWorkEvidence::Unrecorded,
            None => PendingWorkEvidence::NonePending,
        }
    }
}

/// Whether a `get_state` answer describes a session with nothing running.
pub fn session_is_idle(state: &Value) -> bool {
    let flag = |key: &str| state.get(key).and_then(Value::as_bool).unwrap_or(false);
    let retrying = state
        .get("retryAttempt")
        .and_then(Value::as_u64)
        .is_some_and(|attempt| attempt > 0);
    !flag("isStreaming") && !flag("isCompacting") && !flag("isBashRunning") && !retrying
}

#[cfg(test)]
#[path = "turn_async_work_tests.rs"]
mod tests;
