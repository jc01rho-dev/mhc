use crate::monitor_continuation::ArmedTimer;
use crate::wait_progress::GoalWaitKind;
use maho_ext_api::{ExtensionContext, ExtensionFailure, ExtensionFuture, NotificationType};
use std::sync::Arc;
pub type GoalTimerDelivery = Arc<dyn Fn(ArmedTimer) -> ExtensionFuture<'static, ()> + Send + Sync>;
/// Runs after the sources of a restored wait ran out of time to report (senpi dbe3480ea).
pub type GoalReconcileCallback = Arc<dyn Fn() -> ExtensionFuture<'static, ()> + Send + Sync>;
pub type DueGoalDelivery = Arc<
    dyn Fn(crate::monitor_continuation::DueGoalContinuation) -> ExtensionFuture<'static, ()>
        + Send
        + Sync,
>;
#[derive(Default)]
pub struct GoalContinuationTimer {
    worker: Option<tokio::task::JoinHandle<Result<(), ExtensionFailure>>>,
    /// The independent deadline retry, a real callback armed beside the primary wait so losing the primary
    /// callback cannot lose the deadline (senpi#4050).
    deadline: Option<tokio::task::JoinHandle<Result<(), ExtensionFailure>>>,
    /// The early look at a channel that stalled, went silent or went away (senpi dbe3480ea).
    channel: Option<tokio::task::JoinHandle<Result<(), ExtensionFailure>>>,
    /// Ends the time the sources of a restored wait have to report.
    report: Option<tokio::task::JoinHandle<Result<(), ExtensionFailure>>>,
}
impl GoalContinuationTimer {
    pub async fn sync_monitor(
        &mut self,
        monitor: Arc<std::sync::Mutex<crate::monitor_continuation::MonitorAwareGoalContinuation>>,
        now: Arc<dyn Fn() -> f64 + Send + Sync>,
        ctx: ExtensionContext,
        delivery: DueGoalDelivery,
        on_reports_expired: GoalReconcileCallback,
    ) -> Result<(), ExtensionFailure> {
        let (armed, deadline, channel, report) = {
            let monitor = monitor
                .lock()
                .map_err(|error| ExtensionFailure::new(error.to_string()))?;
            (
                monitor.armed_timer,
                monitor.deadline_timer,
                monitor.channel_timer,
                monitor.report_timer,
            )
        };
        if armed.is_none() && channel.is_none() && report.is_none() {
            return self.cancel().await;
        }
        // Both arms run the same callback; only the wait still recorded may be consumed, so a lost primary
        // callback cannot lose the deadline and the two arms can never deliver twice (senpi#4050).
        let fire: GoalTimerDelivery = {
            let monitor = monitor.clone();
            let now = now.clone();
            let ctx = ctx.clone();
            let delivery = delivery.clone();
            Arc::new(move |expected| {
                let monitor = monitor.clone();
                let now = now.clone();
                let ctx = ctx.clone();
                let delivery = delivery.clone();
                Box::pin(async move {
                    let idle = ctx.is_idle();
                    let pending = ctx.has_pending_messages()?;
                    let stop_held = crate::stop_pause::stop_hold_live(&ctx);
                    let due = {
                        let mut monitor = monitor
                            .lock()
                            .map_err(|error| ExtensionFailure::new(error.to_string()))?;
                        // A lanes-mode monitor wait never fires while the user's Stop holds the goal (senpi d5c7a6d8b).
                        if monitor.cancel_lanes_monitor_under_stop(expected.kind, stop_held) {
                            None
                        } else {
                            monitor.take_current_continuation(expected, now(), idle, pending)
                        }
                    };
                    if let Some(due) = due {
                        delivery(due).await?;
                    }
                    Ok(())
                })
            })
        };
        match armed {
            Some(armed) => {
                self.arm_timers(armed, deadline, now(), ctx.clone(), fire)
                    .await?;
            }
            None => {
                // A parked monitor has no primary wait; only its extra arms run.
                if let Some(worker) = self.worker.take() {
                    worker.abort();
                }
                if let Some(worker) = self.deadline.take() {
                    worker.abort();
                }
            }
        }
        let channel_fire: GoalTimerDelivery = {
            let monitor = monitor.clone();
            let now = now.clone();
            let ctx = ctx.clone();
            let delivery = delivery.clone();
            Arc::new(move |expected| {
                let monitor = monitor.clone();
                let now = now.clone();
                let ctx = ctx.clone();
                let delivery = delivery.clone();
                Box::pin(async move {
                    let idle = ctx.is_idle();
                    let pending = ctx.has_pending_messages()?;
                    let stop_held = crate::stop_pause::stop_hold_live(&ctx);
                    let due = {
                        let mut monitor = monitor
                            .lock()
                            .map_err(|error| ExtensionFailure::new(error.to_string()))?;
                        if monitor.cancel_lanes_monitor_under_stop(GoalWaitKind::Monitor, stop_held)
                        {
                            None
                        } else {
                            monitor.take_channel_look(expected, now(), idle, pending)
                        }
                    };
                    if let Some(due) = due {
                        delivery(due).await?;
                    }
                    Ok(())
                })
            })
        };
        if let Some(previous) = self.channel.take() {
            previous.abort();
        }
        self.channel = channel.map(|timer| Self::spawn(timer, now(), ctx.clone(), channel_fire));
        let report_fire: GoalTimerDelivery = {
            let monitor = monitor.clone();
            let now = now.clone();
            Arc::new(move |expected| {
                let monitor = monitor.clone();
                let now = now.clone();
                let on_reports_expired = on_reports_expired.clone();
                Box::pin(async move {
                    let expired = {
                        let mut monitor = monitor
                            .lock()
                            .map_err(|error| ExtensionFailure::new(error.to_string()))?;
                        monitor.expire_channel_reports(expected, now())
                    };
                    if expired {
                        // The reconcile re-arms this timer set, so it must not await its own task.
                        tokio::spawn(async move {
                            let _ = on_reports_expired().await;
                        });
                    }
                    Ok(())
                })
            })
        };
        if let Some(previous) = self.report.take() {
            previous.abort();
        }
        self.report = report.map(|timer| Self::spawn(timer, now(), ctx, report_fire));
        Ok(())
    }
    pub fn running(&self) -> bool {
        // The deadline arm counts: the wait is still covered while either callback is pending.
        let worker_running = self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished());
        let deadline_running = self
            .deadline
            .as_ref()
            .is_some_and(|worker| !worker.is_finished());
        let channel_running = self
            .channel
            .as_ref()
            .is_some_and(|worker| !worker.is_finished());
        let report_running = self
            .report
            .as_ref()
            .is_some_and(|worker| !worker.is_finished());
        worker_running || deadline_running || channel_running || report_running
    }
    pub async fn cancel(&mut self) -> Result<(), ExtensionFailure> {
        let worker = self.worker.take();
        let deadline = self.deadline.take();
        let channel = self.channel.take();
        let report = self.report.take();
        // Every callback is always stopped, so a failure in one can never leave another armed.
        for handle in [&worker, &deadline, &channel, &report]
            .into_iter()
            .flatten()
        {
            handle.abort();
        }
        let worker = Self::stop(worker).await;
        let deadline = Self::stop(deadline).await;
        let channel = Self::stop(channel).await;
        let report = Self::stop(report).await;
        worker?;
        deadline?;
        channel?;
        report
    }
    async fn stop(
        worker: Option<tokio::task::JoinHandle<Result<(), ExtensionFailure>>>,
    ) -> Result<(), ExtensionFailure> {
        let Some(worker) = worker else {
            return Ok(());
        };
        match worker.await {
            Ok(result) => result,
            Err(error) if error.is_cancelled() => Ok(()),
            Err(error) => Err(ExtensionFailure::new(error.to_string())),
        }
    }
    pub async fn arm(
        &mut self,
        timer: ArmedTimer,
        now: f64,
        ctx: ExtensionContext,
        delivery: GoalTimerDelivery,
    ) -> Result<(), ExtensionFailure> {
        self.arm_timers(timer, None, now, ctx, delivery).await
    }
    /// Arms the primary wait and, independently, its deadline retry: losing one callback must not lose the
    /// wait (senpi#4050). Every re-arm replaces and cancels both.
    pub async fn arm_timers(
        &mut self,
        timer: ArmedTimer,
        deadline: Option<ArmedTimer>,
        now: f64,
        ctx: ExtensionContext,
        delivery: GoalTimerDelivery,
    ) -> Result<(), ExtensionFailure> {
        self.cancel().await?;
        self.worker = Some(Self::spawn(timer, now, ctx.clone(), delivery.clone()));
        self.deadline = deadline.map(|deadline| Self::spawn(deadline, now, ctx, delivery));
        Ok(())
    }
    fn spawn(
        timer: ArmedTimer,
        now: f64,
        ctx: ExtensionContext,
        delivery: GoalTimerDelivery,
    ) -> tokio::task::JoinHandle<Result<(), ExtensionFailure>> {
        // Anchor the sleep deadline at arm time rather than at the spawned task's first poll:
        // advancing a paused clock immediately after arming would otherwise shift the deadline by
        // the advance duration.
        let sleep = tokio::time::sleep(std::time::Duration::from_secs_f64(
            (timer.due_at_ms - now).max(0.0) / 1000.0,
        ));
        tokio::spawn(async move {
            sleep.await;
            if let Err(error) = delivery(timer).await {
                if crate::stale_context::is_stale_extension_context_error(&error) || !ctx.has_ui {
                    return Ok(());
                }
                ctx.ui.notify(
                    &format!("Goal continuation delivery failed: {}", error.message),
                    NotificationType::Error,
                );
            }
            Ok(())
        })
    }
}
impl Drop for GoalContinuationTimer {
    fn drop(&mut self) {
        for handle in [&self.worker, &self.deadline, &self.channel, &self.report]
            .into_iter()
            .flatten()
        {
            handle.abort();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn changed_monitor_deadline_invalidates_old_callback() {
        let mut desired = crate::monitor_continuation::MonitorAwareGoalContinuation::default();
        desired.arm_timer(
            crate::wait_progress::GoalWaitKind::Monitor,
            1000.0,
            1000.0,
            false,
            0.0,
        );
        let monitor = Arc::new(std::sync::Mutex::new(desired));
        let mut timer = GoalContinuationTimer::default();
        timer
            .sync_monitor(
                monitor.clone(),
                Arc::new(|| 0.0),
                crate::test_context::context(),
                Arc::new(|_| Box::pin(async { panic!("superseded desired-state callback fired") })),
                Arc::new(|| Box::pin(async { Ok(()) })),
            )
            .await
            .unwrap();
        monitor.lock().unwrap().armed_timer = None;
        timer
            .sync_monitor(
                monitor,
                Arc::new(|| 0.0),
                crate::test_context::context(),
                Arc::new(|_| Box::pin(async { panic!("canceled monitor delivered") })),
                Arc::new(|| Box::pin(async { Ok(()) })),
            )
            .await
            .unwrap();
        assert!(!timer.running());
    }
    #[tokio::test(start_paused = true)]
    async fn deadline_dispatches_once_and_replacement_cancels_old_delivery() {
        let mut timer = GoalContinuationTimer::default();
        let armed = ArmedTimer {
            kind: crate::wait_progress::GoalWaitKind::Monitor,
            due_at_ms: 1000.0,
            total_ms: 1000.0,
            drain_fire: false,
        };
        timer
            .arm(
                armed,
                0.0,
                crate::test_context::context(),
                Arc::new(|_| Box::pin(async { panic!("replaced delivery fired") })),
            )
            .await
            .unwrap();
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        timer
            .arm(
                armed,
                0.0,
                crate::test_context::context(),
                Arc::new(move |due| {
                    let send = send.clone();
                    Box::pin(async move {
                        send.send(due).unwrap();
                        Ok(())
                    })
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), receive.recv())
                .await
                .unwrap()
                .unwrap(),
            armed
        );
        timer.cancel().await.unwrap();
        assert!(!timer.running());
        assert!(receive.recv().await.is_none());
    }
    #[tokio::test(start_paused = true)]
    async fn lost_primary_callback_still_delivers_the_deadline() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let mut desired = crate::monitor_continuation::MonitorAwareGoalContinuation::default();
        desired.sync_goal(Some(&goal));
        desired.set_wake_source_count("task", 1.0, &[], 0.0, 1000.0);
        desired.arm_timer(
            crate::wait_progress::GoalWaitKind::Monitor,
            1000.0,
            1000.0,
            false,
            0.0,
        );
        let monitor = Arc::new(std::sync::Mutex::new(desired));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        let start = tokio::time::Instant::now();
        let mut timer = GoalContinuationTimer::default();
        let delivered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        timer
            .sync_monitor(
                monitor.clone(),
                Arc::new(move || (tokio::time::Instant::now() - start).as_secs_f64() * 1000.0),
                context,
                {
                    let delivered = delivered.clone();
                    Arc::new(move |due| {
                        let send = send.clone();
                        let delivered = delivered.clone();
                        Box::pin(async move {
                            delivered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            send.send(due).unwrap();
                            Ok(())
                        })
                    })
                },
                Arc::new(|| Box::pin(async { Ok(()) })),
            )
            .await
            .unwrap();
        // Lose the primary callback before it runs: the wait stays recorded and only the deadline arm is left.
        timer.worker.as_ref().unwrap().abort();
        let due = tokio::time::timeout(std::time::Duration::from_secs(5), receive.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            due.path,
            crate::continuation::GoalContinuationPath::MonitorDelayed
        );
        assert_eq!(due.goal.id, "g");
        assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 1);
        {
            let monitor = monitor.lock().unwrap();
            // The wait was taken once: no arm is left to hand it out again.
            assert!(monitor.armed_timer.is_none() && monitor.deadline_timer.is_none());
        }
        timer.cancel().await.unwrap();
        assert!(!timer.running());
        assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 1);
        session.dispose().await;
    }
    #[tokio::test]
    async fn cancelled_delivery_drops_its_signal_without_firing() {
        let mut timer = GoalContinuationTimer::default();
        let (send, receive) = tokio::sync::oneshot::channel::<()>();
        let send = Arc::new(std::sync::Mutex::new(Some(send)));
        timer
            .arm(
                ArmedTimer {
                    kind: crate::wait_progress::GoalWaitKind::Monitor,
                    due_at_ms: 10_000.0,
                    total_ms: 10_000.0,
                    drain_fire: false,
                },
                0.0,
                crate::test_context::context(),
                Arc::new(move |_| {
                    let send = send.clone();
                    Box::pin(async move {
                        send.lock().unwrap().take().unwrap().send(()).unwrap();
                        Ok(())
                    })
                }),
            )
            .await
            .unwrap();
        timer.cancel().await.unwrap();
        assert!(receive.await.is_err());
    }
    fn active_goal() -> crate::types::Goal {
        serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap()
    }
    #[tokio::test(start_paused = true)]
    async fn sync_monitor_arms_a_channel_look_beside_the_primary_wait() {
        let goal = active_goal();
        let mut desired = crate::monitor_continuation::MonitorAwareGoalContinuation::default();
        desired.sync_goal(Some(&goal));
        desired.set_wake_source_report(
            "terminal-monitors",
            2.0,
            Some(&serde_json::json!({"source":"terminal-monitors","activeCount":2,"stalled":[{"id":"m1","reason":"paused"}]})),
            0.0,
            30_000.0,
        );
        desired
            .rearm_monitor_backstop(&goal, None, 0.0, None, 30_000.0, None)
            .unwrap();
        assert_eq!(
            desired
                .channel_timer
                .expect("stalled channel look")
                .due_at_ms,
            1_000.0
        );
        let monitor = Arc::new(std::sync::Mutex::new(desired));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        let start = tokio::time::Instant::now();
        let mut timer = GoalContinuationTimer::default();
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        timer
            .sync_monitor(
                monitor.clone(),
                Arc::new(move || (tokio::time::Instant::now() - start).as_secs_f64() * 1000.0),
                context,
                Arc::new(move |due| {
                    let send = send.clone();
                    Box::pin(async move {
                        send.send(due).unwrap();
                        Ok(())
                    })
                }),
                Arc::new(|| Box::pin(async { Ok(()) })),
            )
            .await
            .unwrap();
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        let due = tokio::time::timeout(std::time::Duration::from_secs(5), receive.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            due.path,
            crate::continuation::GoalContinuationPath::MonitorDelayed
        );
        assert!(!due.wait_look, "a channel look is not a timed look");
        assert!(monitor.lock().unwrap().channel_timer.is_none());
        timer.cancel().await.unwrap();
        session.dispose().await;
    }
    #[tokio::test(start_paused = true)]
    async fn sync_monitor_keeps_auxiliary_timers_when_a_lanes_park_has_no_primary_wait() {
        let goal = active_goal();
        let mut desired = crate::monitor_continuation::MonitorAwareGoalContinuation::default();
        desired.sync_goal(Some(&goal));
        desired.set_goal_wake_mode(crate::goal_wake::GoalWakeMode::Lanes, false);
        desired.set_wake_source_report(
            "senpi-task",
            1.0,
            Some(&serde_json::json!({"source":"senpi-task","activeCount":1,"kind":"children"})),
            0.0,
            30_000.0,
        );
        desired.set_wake_source_report(
            "terminal-monitors",
            2.0,
            Some(&serde_json::json!({"source":"terminal-monitors","activeCount":2,"stalled":[{"id":"m1","reason":"paused"}]})),
            0.0,
            30_000.0,
        );
        assert!(
            desired
                .rearm_monitor_backstop(&goal, None, 0.0, None, 30_000.0, None)
                .is_none()
        );
        assert!(desired.armed_timer.is_none());
        assert!(desired.suppressed_monitor_wait);
        assert!(desired.channel_timer.is_some());
        let monitor = Arc::new(std::sync::Mutex::new(desired));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        let start = tokio::time::Instant::now();
        let mut timer = GoalContinuationTimer::default();
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        timer
            .sync_monitor(
                monitor.clone(),
                Arc::new(move || (tokio::time::Instant::now() - start).as_secs_f64() * 1000.0),
                context,
                Arc::new(move |due| {
                    let send = send.clone();
                    Box::pin(async move {
                        send.send(due).unwrap();
                        Ok(())
                    })
                }),
                Arc::new(|| Box::pin(async { Ok(()) })),
            )
            .await
            .unwrap();
        assert!(
            timer.running(),
            "a channel timer without a primary wait still counts as running"
        );
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        let due = tokio::time::timeout(std::time::Duration::from_secs(5), receive.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            due.path,
            crate::continuation::GoalContinuationPath::MonitorDelayed
        );
        timer.cancel().await.unwrap();
        assert!(!timer.running());
        session.dispose().await;
    }
    #[tokio::test(start_paused = true)]
    async fn sync_monitor_runs_the_report_grace_and_reconciles_when_it_expires() {
        let goal = active_goal();
        let parked = crate::parked_wait::ParkedGoalWait {
            timer: Some(crate::parked_wait::ParkedGoalTimer {
                iteration: 1.0,
                delay_ms: 1_000_000.0,
                due_at_ms: 1_000_000.0,
                cache: None,
                quiet: false,
            }),
            wake_sources: crate::wait_progress::ResumptionChannelCounts::from([(
                "senpi-task".to_owned(),
                1.0,
            )]),
            told_notices: Vec::new(),
        };
        let mut desired = crate::monitor_continuation::MonitorAwareGoalContinuation::default();
        desired.sync_goal(Some(&goal));
        let (restored, _) = desired.restore_parked_wait(&goal, &parked, 0.0, None, 30_000.0);
        assert!(restored);
        assert!(desired.report_timer.is_some());
        let monitor = Arc::new(std::sync::Mutex::new(desired));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        let start = tokio::time::Instant::now();
        let mut timer = GoalContinuationTimer::default();
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        timer
            .sync_monitor(
                monitor.clone(),
                Arc::new(move || (tokio::time::Instant::now() - start).as_secs_f64() * 1000.0),
                context,
                Arc::new(|_| Box::pin(async { panic!("the parked wait is not due yet") })),
                Arc::new(move || {
                    let send = send.clone();
                    Box::pin(async move {
                        send.send(()).unwrap();
                        Ok(())
                    })
                }),
            )
            .await
            .unwrap();
        tokio::time::advance(std::time::Duration::from_secs(300)).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), receive.recv())
            .await
            .unwrap()
            .unwrap();
        {
            let state = monitor.lock().unwrap();
            assert!(state.report_timer.is_none());
            assert!(state.armed_timer.is_some_and(|timer| timer.drain_fire));
        }
        timer.cancel().await.unwrap();
        session.dispose().await;
    }
    #[tokio::test(start_paused = true)]
    async fn sync_monitor_drops_a_lanes_monitor_when_a_user_stop_holds() {
        let goal = active_goal();
        let mut desired = crate::monitor_continuation::MonitorAwareGoalContinuation::default();
        desired.sync_goal(Some(&goal));
        desired.set_goal_wake_mode(crate::goal_wake::GoalWakeMode::Lanes, false);
        desired.set_wake_source_report(
            "terminal-monitors",
            1.0,
            Some(&serde_json::json!({"source":"terminal-monitors","activeCount":1,"stalled":[]})),
            0.0,
            30_000.0,
        );
        desired
            .rearm_monitor_backstop(&goal, None, 0.0, Some(1.0), 30_000.0, None)
            .unwrap();
        let monitor = Arc::new(std::sync::Mutex::new(desired));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        session.stop().await;
        assert!(crate::stop_pause::stop_hold_live(&context));
        let start = tokio::time::Instant::now();
        let mut timer = GoalContinuationTimer::default();
        timer
            .sync_monitor(
                monitor.clone(),
                Arc::new(move || (tokio::time::Instant::now() - start).as_secs_f64() * 1000.0),
                context,
                Arc::new(|_| Box::pin(async { panic!("a Stop must hold the lanes monitor") })),
                Arc::new(|| Box::pin(async { Ok(()) })),
            )
            .await
            .unwrap();
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        assert!(monitor.lock().unwrap().armed_timer.is_none());
        timer.cancel().await.unwrap();
        session.dispose().await;
    }
}
