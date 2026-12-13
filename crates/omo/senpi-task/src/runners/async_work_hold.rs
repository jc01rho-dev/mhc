//! Holds a completed turn while the child's own async work is pending (omo#10487).
//!
//! A child whose turn ended while a detached eval cell, a background command, a monitor or one of
//! its own children is still running has not produced its final answer: the work's completion wakes it
//! into the turn that does. The held outcome is an interim progress note, so it is never the result. A
//! turn the work's completion starts replaces the hold (that turn's outcome is the result); every other
//! way the hold ends is the typed `async_work_pending` failure naming the work: the work drained and
//! the session stayed idle with no new turn for the whole wake-delivery grace, the session state stays
//! unreadable, or the work stops progressing. The wait is bounded by progress, not by wall clock: any
//! child activity or any change in the pending work restarts it.

use crate::runners::in_process::child_handle::{RunnerFailureKind, RunnerOutcome};

/// A team member publishes this source while it is on duty: it keeps the resident session from being
/// parked, and every member turn is a complete reply, so it is residency, not pending work.
pub const MEMBER_RESIDENCY_WAKE_SOURCE: &str = "senpi-task-member";

const DRAINED_SIGNATURE: &str = "drained";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAsyncWorkSource {
    pub source: String,
    pub active_count: u32,
    pub labels: Vec<String>,
}

/// The child's own async work that outlives its turn, read from the session's lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PendingAsyncWork {
    pub sources: Vec<PendingAsyncWorkSource>,
    pub children: u32,
}

impl PendingAsyncWork {
    /// What changes when the work progresses: the sources, their counts and labels, and the children.
    pub fn signature(&self) -> String {
        let sources: Vec<String> = self
            .sources
            .iter()
            .map(|source| {
                format!(
                    "{}:{}:{}",
                    source.source,
                    source.active_count,
                    source.labels.join(",")
                )
            })
            .collect();
        format!("{}|{}", self.children, sources.join(";"))
    }

    fn describe(&self) -> String {
        let mut parts: Vec<String> = self
            .sources
            .iter()
            .map(|source| {
                let labels = if source.labels.is_empty() {
                    String::new()
                } else {
                    let more = if source.labels.len() > 3 { ", ..." } else { "" };
                    let shown: Vec<&str> =
                        source.labels.iter().take(3).map(String::as_str).collect();
                    format!(" [{}{more}]", shown.join(", "))
                };
                format!("{}: {}{labels}", source.source, source.active_count)
            })
            .collect();
        if self.children > 0 {
            parts.push(format!("child tasks: {}", self.children));
        }
        parts.join("; ")
    }
}

/// The typed ending of a hold that did not resolve into an answer.
pub fn async_work_pending_outcome(work: &PendingAsyncWork, why: &str) -> RunnerOutcome {
    RunnerOutcome::error(
        RunnerFailureKind::AsyncWorkPending,
        format!(
            "The child ended its turn while its own async work was still pending ({}); {why}. Its last reply was a progress note, not its result.",
            work.describe()
        ),
    )
}

/// What a held turn amounts to once the session that owned its work is gone.
pub fn abandoned_async_work_outcome(work: &PendingAsyncWork) -> RunnerOutcome {
    async_work_pending_outcome(work, "the child stopped before that work settled")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldTiming {
    pub interval_ms: u64,
    /// No progress for this long ends the hold.
    pub stale_limit_ms: u64,
    /// senpi drops a finished monitor from its lifecycle at once but delivers its wake only after its
    /// notifier's coalescing window (at most 60 s), so a drained, idle session can still be woken.
    pub wake_grace_ms: u64,
    pub max_unreadable: u32,
}

impl Default for HoldTiming {
    fn default() -> Self {
        Self {
            interval_ms: 1_000,
            stale_limit_ms: 60 * 60_000,
            wake_grace_ms: 60_000,
            max_unreadable: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldStep {
    /// Confirm again after the next interval.
    Wait,
    /// The hold ends with `async_work_pending`; the reason completes its message.
    Fail(String),
}

fn duration_text(ms: u64) -> String {
    if ms >= 60_000 {
        format!("{} min", (ms as f64 / 60_000.0).round() as u64)
    } else {
        format!("{} s", (ms as f64 / 1_000.0).round() as u64)
    }
}

fn checks_for(limit_ms: u64, interval_ms: u64) -> u64 {
    limit_ms.div_ceil(interval_ms.max(1)).max(1)
}

/// The hold's confirmation state machine: every confirmation reads the session's state and the
/// pending work again, and says whether to keep waiting.
pub struct AsyncWorkHold {
    timing: HoldTiming,
    work: PendingAsyncWork,
    signature: String,
    stale_checks: u64,
    progressed: bool,
    unreadable: u32,
    /// Consecutive drained+idle confirmations since the quiet window opened; `None` while closed.
    quiet_checks: Option<u64>,
}

impl AsyncWorkHold {
    pub fn new(timing: HoldTiming, work: PendingAsyncWork) -> Self {
        Self {
            timing,
            signature: work.signature(),
            work,
            stale_checks: 0,
            progressed: false,
            unreadable: 0,
            quiet_checks: None,
        }
    }

    pub fn work(&self) -> &PendingAsyncWork {
        &self.work
    }

    /// The child did something (an event of its session): the no-progress bound restarts.
    pub fn activity(&mut self) {
        self.progressed = true;
        self.quiet_checks = None;
    }

    /// One confirmation: `next` is the work the session reports now (`None`: drained), `idle` its
    /// state (`None`: it could not be read).
    pub fn confirm(&mut self, next: Option<PendingAsyncWork>, idle: Option<bool>) -> HoldStep {
        let quiet_needed = checks_for(self.timing.wake_grace_ms, self.timing.interval_ms);
        if next.is_none() && idle == Some(true) {
            self.unreadable = 0;
            let quiet = self.quiet_checks.map_or(0, |checks| checks + 1);
            self.quiet_checks = Some(quiet);
            return if quiet < quiet_needed {
                HoldStep::Wait
            } else {
                HoldStep::Fail(
                    "it finished, but nothing woke the child to answer it; resume it with task_send"
                        .to_string(),
                )
            };
        }
        self.quiet_checks = None;
        if next.is_some() {
            self.unreadable = 0;
            return self.still_unresolved(next);
        }
        if idle.is_none() {
            self.unreadable += 1;
            return if self.unreadable >= self.timing.max_unreadable {
                HoldStep::Fail("its session state could not be read after that work drained".into())
            } else {
                HoldStep::Wait
            };
        }
        self.unreadable = 0;
        self.still_unresolved(None)
    }

    // One no-progress bound for the whole unresolved hold: while the work is pending, and after it
    // drained while the session stays readable but not idle (queued input that never starts a turn).
    fn still_unresolved(&mut self, next: Option<PendingAsyncWork>) -> HoldStep {
        let drained = next.is_none();
        let signature = next.as_ref().map_or_else(
            || DRAINED_SIGNATURE.to_string(),
            PendingAsyncWork::signature,
        );
        self.stale_checks = if self.progressed || signature != self.signature {
            0
        } else {
            self.stale_checks + 1
        };
        self.progressed = false;
        self.signature = signature;
        if let Some(next) = next {
            self.work = next;
        }
        let max_stale = checks_for(self.timing.stale_limit_ms, self.timing.interval_ms);
        if self.stale_checks < max_stale {
            return HoldStep::Wait;
        }
        let limit = duration_text(self.timing.stale_limit_ms);
        HoldStep::Fail(if drained {
            format!("that work finished, but the child did not answer for {limit}")
        } else {
            format!("none of it progressed for {limit}")
        })
    }
}

#[cfg(test)]
#[path = "async_work_hold_tests.rs"]
mod tests;
