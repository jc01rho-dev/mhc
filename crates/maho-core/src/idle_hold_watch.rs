//! Port of senpi packages/coding-agent/src/core/idle-hold-watch.ts.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::time::Instant;

/// What can keep a session from starting a turn although no run is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleHoldKind {
    PromptStart,
    KeptRun,
    CustomMessage,
    UserMessage,
    ModelChange,
    Compaction,
    Continuation,
    ExtensionBinding,
    Reload,
    TreeNavigation,
}

impl IdleHoldKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PromptStart => "prompt_start",
            Self::KeptRun => "kept_run",
            Self::CustomMessage => "custom_message",
            Self::UserMessage => "user_message",
            Self::ModelChange => "model_change",
            Self::Compaction => "compaction",
            Self::Continuation => "continuation",
            Self::ExtensionBinding => "extension_binding",
            Self::Reload => "reload",
            Self::TreeNavigation => "tree_navigation",
        }
    }
}

/// A hold reported once it is `limit_ms` old while no run is active.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdleHoldReport {
    pub kind: IdleHoldKind,
    /// The step the holder was waiting in, for a holder that names its steps.
    pub stage: Option<String>,
    pub age_ms: u64,
}

/// Named hold on a session: `at` names the step it is waiting in, `end` releases it (idempotent).
pub struct IdleHold {
    watch: Weak<IdleHoldWatch>,
    id: u64,
    ended: bool,
}

impl IdleHold {
    pub fn at(&self, stage: &str) {
        let Some(watch) = self.watch.upgrade() else {
            return;
        };
        let mut state = watch
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(hold) = state.holds.get_mut(&self.id) {
            hold.stage = Some(stage.to_owned());
        }
    }

    pub fn end(mut self) {
        self.release();
    }

    fn release(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        let Some(watch) = self.watch.upgrade() else {
            return;
        };
        let mut state = watch
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = state.holds.remove(&self.id).is_some();
        if removed && state.holds.is_empty() {
            watch.stop_timer(&mut state);
        }
    }
}

impl Drop for IdleHold {
    fn drop(&mut self) {
        self.release();
    }
}

pub type IdleHoldRunActive = Arc<dyn Fn() -> bool + Send + Sync>;
pub type IdleHoldReportSink = Arc<dyn Fn(IdleHoldReport) + Send + Sync>;

struct OpenHold {
    kind: IdleHoldKind,
    since: Instant,
    stage: Option<String>,
    reported: bool,
}

struct IdleHoldWatchState {
    /// Set for good by `stop`: the session is disposed.
    stopped: bool,
    holds: HashMap<u64, OpenHold>,
    next_id: u64,
    timer: Option<(u64, tokio::task::AbortHandle)>,
    next_timer_id: u64,
}

/// Names what still holds a session once no run is active (senpi#9470): such a session queues every
/// input and looks busy, and nothing else says why. Each holder is reported once, when it is
/// `limit_ms` old. A holder kept by a running turn is expected, so the timer runs only while no run
/// is active: a new hold and `run_settled` start it.
pub struct IdleHoldWatch {
    state: Mutex<IdleHoldWatchState>,
    limit_ms: u64,
    run_active: IdleHoldRunActive,
    report: IdleHoldReportSink,
}

impl IdleHoldWatch {
    pub fn new(limit_ms: u64, run_active: IdleHoldRunActive, report: IdleHoldReportSink) -> Self {
        Self {
            state: Mutex::new(IdleHoldWatchState {
                stopped: false,
                holds: HashMap::new(),
                next_id: 1,
                timer: None,
                next_timer_id: 1,
            }),
            limit_ms,
            run_active,
            report,
        }
    }

    pub fn begin(self: &Arc<Self>, kind: IdleHoldKind) -> IdleHold {
        let id = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let id = state.next_id;
            state.next_id += 1;
            state.holds.insert(
                id,
                OpenHold {
                    kind,
                    since: Instant::now(),
                    stage: None,
                    reported: false,
                },
            );
            id
        };
        self.arm();
        IdleHold {
            watch: Arc::downgrade(self),
            id,
            ended: false,
        }
    }

    /// The run ended: what is still held counts from here. Upstream keeps the older start and relies on the
    /// run's own holders ending before its timer callback can run; here the timer runs on another thread and
    /// would report them first.
    pub fn run_settled(self: &Arc<Self>) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let now = Instant::now();
            for hold in state.holds.values_mut() {
                hold.since = now;
            }
        }
        self.arm();
    }

    pub fn stop(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.stopped = true;
        state.holds.clear();
        self.stop_timer(&mut state);
    }

    fn stop_timer(&self, state: &mut IdleHoldWatchState) {
        if let Some((_, timer)) = state.timer.take() {
            timer.abort();
        }
    }

    fn arm(self: &Arc<Self>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stopped || state.timer.is_some() || (self.run_active)() {
            return;
        }
        let Some(oldest) = state
            .holds
            .values()
            .filter(|hold| !hold.reported)
            .map(|hold| hold.since)
            .min()
        else {
            return;
        };
        let limit = Duration::from_millis(self.limit_ms);
        // An absolute deadline: a delay would count from the task's first poll and report late.
        let deadline = oldest + limit;
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let timer_id = state.next_timer_id;
        state.next_timer_id += 1;
        let weak = Arc::downgrade(self);
        let timer = handle.spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(watch) = weak.upgrade() {
                watch.check(timer_id);
            }
        });
        state.timer = Some((timer_id, timer.abort_handle()));
    }

    fn check(self: &Arc<Self>, timer_id: u64) {
        let reports = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some((current, _)) = state.timer else {
                return;
            };
            if current != timer_id {
                return;
            }
            state.timer = None;
            if (self.run_active)() {
                return;
            }
            let now = Instant::now();
            let limit_ms = self.limit_ms;
            let mut reports = Vec::new();
            for hold in state.holds.values_mut() {
                let elapsed = now.saturating_duration_since(hold.since);
                let age_ms = elapsed.as_millis() as u64;
                if hold.reported || age_ms < limit_ms {
                    continue;
                }
                hold.reported = true;
                reports.push(IdleHoldReport {
                    kind: hold.kind,
                    stage: hold.stage.clone(),
                    age_ms,
                });
            }
            reports
        };
        for report in reports {
            (self.report)(report);
        }
        self.arm();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn watch(
        limit_ms: u64,
        run_active: Arc<AtomicBool>,
        reports: Arc<Mutex<Vec<IdleHoldReport>>>,
    ) -> Arc<IdleHoldWatch> {
        Arc::new(IdleHoldWatch::new(
            limit_ms,
            Arc::new(move || run_active.load(Ordering::SeqCst)),
            Arc::new(move |report| {
                reports
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(report);
            }),
        ))
    }

    async fn yield_until_reports(reports: &Arc<Mutex<Vec<IdleHoldReport>>>, expected: usize) {
        for _ in 0..100 {
            if reports
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len()
                >= expected
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_hold_is_reported_once_at_the_limit_with_its_stage_and_age() {
        let run_active = Arc::new(AtomicBool::new(false));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let watch = watch(60_000, run_active.clone(), reports.clone());
        let hold = watch.begin(IdleHoldKind::PromptStart);
        hold.at("input");
        tokio::time::advance(Duration::from_millis(59_999)).await;
        tokio::task::yield_now().await;
        assert!(reports.lock().expect("reports").is_empty());
        tokio::time::advance(Duration::from_millis(1)).await;
        yield_until_reports(&reports, 1).await;
        assert_eq!(
            *reports.lock().expect("reports"),
            [IdleHoldReport {
                kind: IdleHoldKind::PromptStart,
                stage: Some("input".to_owned()),
                age_ms: 60_000,
            }]
        );
        tokio::time::advance(Duration::from_millis(60_000)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            reports.lock().expect("reports").len(),
            1,
            "a holder is reported once"
        );
        hold.end();
    }

    #[tokio::test(start_paused = true)]
    async fn no_report_while_a_run_is_active_and_run_settled_arms_again() {
        let run_active = Arc::new(AtomicBool::new(true));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let watch = watch(60_000, run_active.clone(), reports.clone());
        let _hold = watch.begin(IdleHoldKind::KeptRun);
        tokio::time::advance(Duration::from_millis(60_000)).await;
        tokio::task::yield_now().await;
        assert!(reports.lock().expect("reports").is_empty());
        run_active.store(false, Ordering::SeqCst);
        watch.run_settled();
        tokio::time::advance(Duration::from_millis(59_999)).await;
        tokio::task::yield_now().await;
        assert!(
            reports.lock().expect("reports").is_empty(),
            "the time under the run does not count"
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        yield_until_reports(&reports, 1).await;
        assert_eq!(
            *reports.lock().expect("reports"),
            [IdleHoldReport {
                kind: IdleHoldKind::KeptRun,
                stage: None,
                age_ms: 60_000,
            }]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ending_the_last_hold_stops_the_timer_and_stop_clears_pending_reports() {
        let run_active = Arc::new(AtomicBool::new(false));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let watch = watch(60_000, run_active, reports.clone());
        let hold = watch.begin(IdleHoldKind::Reload);
        hold.end();
        tokio::time::advance(Duration::from_millis(120_000)).await;
        tokio::task::yield_now().await;
        assert!(reports.lock().expect("reports").is_empty());

        let _held = watch.begin(IdleHoldKind::Continuation);
        watch.stop();
        watch.run_settled();
        let _late = watch.begin(IdleHoldKind::Reload);
        tokio::time::advance(Duration::from_millis(60_000)).await;
        tokio::task::yield_now().await;
        assert!(reports.lock().expect("reports").is_empty());
    }

    #[test]
    fn begin_and_end_outside_a_runtime_do_not_panic() {
        let reports = Arc::new(Mutex::new(Vec::new()));
        let watch = watch(60_000, Arc::new(AtomicBool::new(false)), reports.clone());
        let hold = watch.begin(IdleHoldKind::ModelChange);
        hold.at("before_agent_start");
        hold.end();
        watch.stop();
        assert!(reports.lock().expect("reports").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn every_kind_has_its_wire_name() {
        let kinds = [
            (IdleHoldKind::PromptStart, "prompt_start"),
            (IdleHoldKind::KeptRun, "kept_run"),
            (IdleHoldKind::CustomMessage, "custom_message"),
            (IdleHoldKind::UserMessage, "user_message"),
            (IdleHoldKind::ModelChange, "model_change"),
            (IdleHoldKind::Compaction, "compaction"),
            (IdleHoldKind::Continuation, "continuation"),
            (IdleHoldKind::ExtensionBinding, "extension_binding"),
            (IdleHoldKind::Reload, "reload"),
            (IdleHoldKind::TreeNavigation, "tree_navigation"),
        ];
        let run_active = Arc::new(AtomicBool::new(false));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let watch = watch(60_000, run_active, reports.clone());
        let held: Vec<_> = kinds.iter().map(|(kind, _)| watch.begin(*kind)).collect();
        tokio::time::advance(Duration::from_millis(60_000)).await;
        yield_until_reports(&reports, kinds.len()).await;
        let seen = reports.lock().expect("reports").clone();
        assert_eq!(seen.len(), kinds.len());
        for (kind, name) in kinds {
            assert!(
                seen.iter()
                    .any(|report| report.kind == kind && report.stage.is_none()),
                "{name}"
            );
        }
        drop(held);
    }

    #[tokio::test(start_paused = true)]
    async fn holds_report_oldest_deadlines_and_a_new_hold_after_a_reported_one_rearms() {
        let run_active = Arc::new(AtomicBool::new(false));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let watch = watch(100, run_active, reports.clone());
        let first = watch.begin(IdleHoldKind::Reload);
        tokio::time::advance(Duration::from_millis(50)).await;
        let second = watch.begin(IdleHoldKind::UserMessage);
        tokio::time::advance(Duration::from_millis(50)).await;
        yield_until_reports(&reports, 1).await;
        assert_eq!(
            reports.lock().expect("reports")[0].kind,
            IdleHoldKind::Reload
        );
        tokio::time::advance(Duration::from_millis(50)).await;
        yield_until_reports(&reports, 2).await;
        assert_eq!(
            reports.lock().expect("reports")[1].kind,
            IdleHoldKind::UserMessage
        );
        drop(first);
        drop(second);
    }
}
